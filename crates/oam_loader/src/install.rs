//! Lockfile-driven package installer.
//!
//! Reads npm's `package-lock.json` v3, downloads tarballs from the resolved
//! URLs, verifies SRI integrity hashes, extracts into `node_modules`, and
//! creates `.bin` shims. The `npm ci` counterpart for oam projects: it makes
//! `node_modules` match the lockfile -- a package whose installed version
//! differs from the lockfile's is re-extracted, a package the lockfile no
//! longer names is removed, and an entry for another platform
//! (`os` / `cpu` / `libc`) is skipped or refused by its own optionality.
//!
//! `--frozen-lockfile` installs exactly this and refuses a missing or stale
//! lockfile (`OAM-PKG0019` / `OAM-PKG0020`). Without it, the caller
//! (`oam install`) RESOLVES AND WRITES the lockfile first when it is missing
//! or its root entry no longer matches `package.json`, then reifies through
//! this module -- resolution lives in `oam_pkg`, not here.
//!
//! Not `npm ci` yet: workspace `link` entries are not created (skipped with
//! a warning), and stale `.bin` shims are not removed by `install` itself
//! (the explicit-removal path, `oam remove`, sweeps them). Bin shims follow
//! npm's layout: every installed package with a `bin` field gets its shims
//! in the `.bin` of its nearest enclosing `node_modules` directory -- the
//! root `node_modules/.bin` for a top-level package, and
//! `node_modules/zeta/node_modules/.bin` for a package nested under `zeta` --
//! with the first package in lockfile-key order winning a name collision.
//!
//! Platform filtering is `os`, `cpu` AND `libc`, all three by npm's
//! `checkPlatform` rule (`platform_list_allows`): a required package that
//! does not match this build is refused, an optional one is skipped, and a
//! package that declares `libc` does not match a host whose libc cannot be
//! determined -- that last case is npm's, and deliberate.
//!
//! A PRE-EXISTING entry the lockfile marks `extraneous` (reachable from no edge
//! of the project; npm writes that flag alone, without `optional` or `dev`) is
//! skipped and pruned, as npm `ci` leaves it out and a later `npm install`
//! prunes it. (A fresh `npm install` that CREATES such an entry does install
//! it -- measured npm 11.21.3 -- so npm's two commands do not agree on it; oam's
//! resolver no longer creates one via an optional peer, which is the only shape
//! it used to write.)
//!
//! A downloaded tarball is kept in the content-addressed cache
//! ([`crate::tarball_cache`], keyed by the integrity the lockfile records and
//! re-hashed against that integrity string on every read), so a second
//! install of the same version across projects downloads nothing. Tarballs are
//! prefetched with bounded concurrency: `Prefetch` keeps a bounded lookahead
//! window of `PREFETCH_CONCURRENCY` downloads outstanding (in flight plus
//! completed-but-unconsumed) that the serial extract loop consumes in plan
//! order, so network round trips overlap while buffered bytes stay bounded by
//! the window.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use oam_diagnostics::{Diagnostic, Origin, Severity};
use serde::Deserialize;

// ── Lockfile structs ────────────────────────────────────────────────────

/// Top-level `package-lock.json` (v3 only).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lockfile {
    lockfile_version: u32,
    #[serde(default)]
    packages: HashMap<String, LockfileEntry>,
}

/// A single entry in the `packages` map.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct LockfileEntry {
    /// The package's real name. npm writes it only when it differs from the
    /// directory name in the key (an alias: `"x": "npm:other@1"`).
    name: Option<String>,
    version: Option<String>,
    resolved: Option<String>,
    integrity: Option<String>,
    /// The `bin` field inside the lockfile entry (npm v3 mirrors it from
    /// the package's own package.json).
    bin: Option<serde_json::Value>,
    /// A workspace / `file:` directory link: `resolved` is then a path
    /// relative to the project, not a URL.
    #[serde(default)]
    link: bool,
    /// Reachable only through optional dependencies: skipped on a platform
    /// it does not support, and its failure does not fail the install.
    #[serde(default)]
    optional: bool,
    /// Present in the lockfile but reachable from no edge of the project:
    /// npm writes this flag alone (suppressing `optional` and the rest) and
    /// neither installs nor keeps such an entry -- `npm install` prunes it
    /// and `npm ci` leaves it out of `node_modules`. oam skips it too, so
    /// `node_modules` matches what npm would produce from the same lockfile.
    #[serde(default)]
    extraneous: bool,
    /// `process.platform` values the package supports (`!x` excludes one).
    os: Option<serde_json::Value>,
    /// `process.arch` values the package supports (`!x` excludes one).
    cpu: Option<serde_json::Value>,
    /// The C library the package is built against (`glibc` / `musl`), for the
    /// same `!x`-excludes rule as `os` and `cpu`.
    libc: Option<serde_json::Value>,
}

/// This build's `process.platform`.
fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        "solaris" | "illumos" => "sunos",
        other => other,
    }
}

/// This build's `process.arch`.
fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "x86" => "ia32",
        "aarch64" => "arm64",
        "powerpc64" => "ppc64",
        "loongarch64" => "loong64",
        other => other,
    }
}

/// npm's `os` / `cpu` list check (npm-install-checks `checkList`): `value`
/// must match none of the `!negated` entries and, when the list has plain
/// entries, at least one of them. A missing list, an empty one and `["any"]`
/// allow everything.
fn platform_list_allows(list: Option<&serde_json::Value>, value: &str) -> bool {
    use serde_json::Value;
    let entries: Vec<&str> = match list {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str()).collect(),
        _ => return true,
    };
    if entries.len() == 1 && entries[0] == "any" {
        return true;
    }
    let mut negated = 0usize;
    let mut matched = false;
    for entry in &entries {
        if let Some(excluded) = entry.strip_prefix('!') {
            negated += 1;
            if excluded == value {
                return false;
            }
        } else if *entry == value {
            matched = true;
        }
    }
    matched || negated == entries.len()
}

/// This build's C library family (npm's `currentEnv.libc`): `"glibc"`,
/// `"musl"`, or `None` when it cannot be determined.
///
/// Linux only -- npm returns `undefined` for every other platform, and the
/// field is a Linux concern. Detection follows npm: read `/usr/bin/ldd` and
/// look for `musl` or `GNU C Library`; failing that, ask the runtime report for
/// a glibc version or a musl loader among its shared objects. oam has neither
/// of node's report machinery nor a `/usr/bin/ldd` it can trust on every
/// distribution, so this uses the filesystem check and falls back to `None`,
/// which `platform_list_allows` then treats exactly as npm treats its own
/// `undefined`: a package that DECLARES `libc` is skipped, one that does not
/// is unaffected.
fn node_libc() -> Option<&'static str> {
    if node_platform() != "linux" {
        return None;
    }
    let content = std::fs::read_to_string("/usr/bin/ldd").ok()?;
    if content.contains("musl") {
        return Some("musl");
    }
    if content.contains("GNU C Library") {
        return Some("glibc");
    }
    None
}

/// A platform list as a short string for a diagnostic: the joined entries, or
/// `-` when the entry carries none (which allows everything).
fn describe_platform_list(list: Option<&serde_json::Value>) -> String {
    use serde_json::Value;
    let entries: Vec<&str> = match list {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str()).collect(),
        _ => return "-".to_owned(),
    };
    if entries.is_empty() {
        "-".to_owned()
    } else {
        entries.join(",")
    }
}

/// Whether a lockfile entry's `os`, `cpu` and `libc` lists admit THIS build:
/// the real `process.platform`, `process.arch` and C library.
fn entry_matches_platform(entry: &LockfileEntry) -> bool {
    entry_matches_platform_for(entry, node_platform(), node_arch(), node_libc())
}

/// [`entry_matches_platform`] against a host described explicitly rather than
/// read from this process, so every arm of the rule is reachable from a test.
///
/// The `libc` arm is npm's exact rule, including the case that reads
/// backwards but is deliberate: a package that DECLARES `libc` does not match
/// a host whose libc could not be determined (`checkPlatform`'s
/// `if (target.libc && !libc) libcOk = false`). That is what keeps a
/// musl-built binary out of a host that might be glibc; being unable to tell
/// is treated as "does not match", not "matches".
///
/// The parameters exist because the `libc: None` arm is unreachable on a
/// Linux host that can read `/usr/bin/ldd` (glibc and musl CI both take the
/// `Some` arm), so a test of the real function can only ever observe the
/// branch its own host selects -- which would leave the rule that refuses a
/// declared-libc package on an unknown host unproven.
fn entry_matches_platform_for(
    entry: &LockfileEntry,
    platform: &str,
    arch: &str,
    libc: Option<&str>,
) -> bool {
    platform_list_allows(entry.os.as_ref(), platform)
        && platform_list_allows(entry.cpu.as_ref(), arch)
        && match libc {
            Some(libc) => platform_list_allows(entry.libc.as_ref(), libc),
            None => entry.libc.is_none(),
        }
}

/// The package directory name a lockfile key installs under, or `None` when
/// the key is not one `oam install` may write to.
///
/// A key is a `/`-separated path relative to the project that ends in
/// `node_modules/<name>` or `node_modules/@scope/<name>` (optionally nested,
/// optionally under a workspace directory). Every segment must be an ordinary
/// name: no empty, `.` or `..` segment, no backslash, drive colon or NUL --
/// so `project_dir.join(key)` cannot leave the project -- and the package
/// name itself may not start with a dot (`.bin`, `.oam`).
fn lockfile_key_package(key: &str) -> Option<&str> {
    if key.contains(['\\', ':', '\0']) {
        return None;
    }
    let segments: Vec<&str> = key.split('/').collect();
    if segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
        return None;
    }
    let anchor = segments.iter().rposition(|s| *s == "node_modules")?;
    let name_len = match &segments[anchor + 1..] {
        [name] if !name.starts_with(['.', '@']) => name.len(),
        [scope, name] if scope.starts_with('@') && scope.len() > 1 && !name.starts_with('.') => {
            scope.len() + 1 + name.len()
        }
        _ => return None,
    };
    Some(&key[key.len() - name_len..])
}

/// The `node_modules` directory a lockfile key installs into: the key
/// truncated after its LAST `node_modules` segment, which is the directory
/// whose `.bin` holds the package's command shims (npm's rule).
///
/// `node_modules/zeta/node_modules/semver` -> `node_modules/zeta/node_modules`;
/// `node_modules/semver` -> `node_modules`;
/// `node_modules/@s/a/node_modules/@t/b` -> `node_modules/@s/a/node_modules`.
/// `None` when the key has no `node_modules` segment, or when nothing follows
/// the last one (a bare trailing `node_modules` is not a package directory).
fn owning_node_modules(key: &str) -> Option<&str> {
    let mut end = 0usize;
    let mut offset = 0usize;
    for segment in key.split('/') {
        offset += segment.len();
        if segment == "node_modules" {
            end = offset;
        }
        offset += 1; // the '/' that follows
    }
    (end > 0 && end < key.len()).then(|| &key[..end])
}

/// Whether the package installed at `manifest_path` is a different version
/// from the one the lockfile names. Anything unknown -- no lockfile version,
/// an unreadable manifest, a manifest without a version -- counts as "same":
/// the package is left alone rather than re-downloaded on a guess.
fn installed_version_differs(manifest_path: &Path, want: Option<&str>) -> bool {
    let Some(want) = want else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(manifest_path) else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    // The lockfile holds the cleaned version; a manifest may still say
    // "v1.2.3" or "=1.2.3".
    let clean = |v: &str| v.trim().trim_start_matches(['v', '=']).to_string();
    match json.get("version").and_then(|v| v.as_str()) {
        Some(have) => clean(have) != clean(want),
        None => false,
    }
}

/// Summary returned on a clean install (every package installed).
#[derive(Debug)]
pub struct InstallSummary {
    pub packages_installed: usize,
    pub elapsed: Duration,
}

/// The two outcomes `install` can return through the success channel; the
/// "didn't even start" set lands in `Err(Vec<Diagnostic>)`.
///
/// `Err(Vec<Diagnostic>)` is reserved for "didn't even start" — the lockfile
/// was missing or unparseable, the lockfileVersion was unsupported, the
/// async runtime / HTTP client could not be initialized, or the install was
/// invoked in non-frozen mode. No packages were attempted in any of those
/// cases, so there is nothing for the caller to recover from.
///
/// `Ok(Partial { .. })` means at least one install pass was attempted: some
/// packages installed (counted in `installed`, including cached ones) and
/// `errors` is non-empty. The caller decides whether to treat a Partial as
/// success (e.g. `oam install` exiting 0 with bin-shim warnings) or failure
/// (default for CI).
///
/// `Ok(Complete(_))` means every package installed cleanly; `errors` is
/// empty in this arm.
///
/// Diagnostic-code mapping (see also the doc on `install`):
///
/// * `Ok(Complete(_))` — no diagnostics of any severity (a single warning
///   makes the outcome `Partial`).
/// * `Ok(Partial { errors, .. })` — `OAM-PKG0004` (per-package fetch /
///   extract failure), `OAM-PKG0005` (bin shim warning), `OAM-PKG0007`
///   (lifecycle scripts skipped: untrusted package, identity mismatch, or
///   `OAM_IGNORE_SCRIPTS`; a warning), `OAM-PKG0008` (precompile failures; a
///   warning) and `OAM-PKG0009` (a lifecycle script failed; an error). The
///   `installed` count and `errors` list together describe what landed.
/// * `Err(_)` — `OAM-PKG0001` (lockfile read or parse failure),
///   `OAM-PKG0002` (unsupported lockfileVersion), `OAM-PKG0003` (async
///   runtime or HTTP client init failure), `OAM-PKG0019` (no lockfile).
///   No packages were attempted.
#[derive(Debug)]
pub enum InstallOutcome {
    /// Every package installed cleanly.
    Complete(InstallSummary),
    /// Some packages installed, some failed (and/or bin-shim warnings).
    /// `installed` is the count of successful installs (incl. cached).
    /// `errors` is non-empty; the caller decides whether to treat as success.
    Partial {
        installed: usize,
        elapsed: Duration,
        errors: Vec<Diagnostic>,
    },
}

// ── Public entry point ──────────────────────────────────────────────────

/// Per-invocation lifecycle-script policy for [`install_with_options`].
///
/// The default (`--allow-scripts` empty, strict off) is what [`install`]
/// uses: the trust list on disk decides, and a skipped script is a warning.
#[derive(Debug, Default, Clone)]
pub struct InstallOptions {
    /// Package names whose lifecycle scripts are allowed for THIS call only,
    /// unioned with the trust list. Nothing is written to disk. Each entry is
    /// one name (`esbuild`, `@scope/pkg`); a comma-separated value
    /// (`a,b`) is split too.
    pub allow_scripts: Vec<String>,
    /// Strict mode (`--strict-scripts`, `OAM_STRICT_SCRIPTS=1`): a skipped
    /// lifecycle script -- an untrusted package, an identity mismatch,
    /// `OAM_IGNORE_SCRIPTS`, or a malformed or unreadable trust file -- is
    /// reported as an `OAM-PKG0007` with `Severity::Error` (so the caller
    /// fails the install) instead of a warning, and the message says strict
    /// mode is on.
    pub strict_scripts: bool,
    /// Whether strict mode also folds in `OAM_STRICT_SCRIPTS` from the
    /// environment. True for the commands the variable gates (`install`,
    /// `add`, `update`); false for `oam remove`'s reify, which writes the
    /// manifest and lockfile before reconciling, so an unrelated skipped
    /// script must not turn a completed removal into a failure.
    pub strict_scripts_from_env: bool,
}

impl InstallOptions {
    /// Split every entry on `,` and trim, dropping empties, so `a,b` and
    /// repeated `--allow-scripts a --allow-scripts b` agree.
    pub fn allow_script_names(&self) -> Vec<String> {
        self.allow_scripts
            .iter()
            .flat_map(|raw| raw.split(','))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
    }
}

/// Install packages from a lockfile.
///
/// `project_dir` is the directory containing `package-lock.json`.
/// `frozen` must be `true` for the MVP (the lockfile is authoritative; no
/// resolution or lockfile mutation).
///
/// **Concurrency**: this function takes a best-effort advisory lock on
/// `node_modules/.oam/install.lock` (std `File::lock`), so two concurrent
/// `oam install` runs on the same project serialize instead of racing
/// `link_bins` / the package-presence idempotency check. The lock is held for
/// the duration of the install and released when the function returns (RAII).
/// If the lock cannot be set up (unusual filesystem), the install proceeds
/// unlocked rather than failing -- and individual package extracts are atomic
/// (unique tempdir + rename) regardless, so the worst unlocked race is a
/// harmless last-writer-wins on bin shims.
///
/// **Manifest cache**: install itself reads every package.json straight from
/// disk. The RESOLVER reads them through a process-global cache
/// (`cached_manifest` in npm.rs) that survives `Resolver::clear_caches()`,
/// and install does not invalidate it: the `default_clear_caches()` call
/// below drops the resolver's stat and tsconfig caches, not that one. The
/// cache also remembers a manifest that was missing or unreadable. So a
/// process that resolves a package, then installs, then resolves again sees
/// the manifest as it was at the first resolve -- including "not found" for
/// a package the install just extracted, or the old version of one it
/// replaced. The `oam` CLI runs one install per process and is unaffected;
/// a long-lived embedder must restart the process to drop the cache.
///
/// Returns one of:
///
/// * `Ok(InstallOutcome::Complete(summary))` — every package installed; the
///   `summary` carries the count and elapsed time.
/// * `Ok(InstallOutcome::Partial { installed, elapsed, errors })` — some
///   packages installed (count includes cached) and some failed, OR a
///   non-fatal bin-shim warning surfaced. The caller decides whether to
///   treat this as success or failure.
/// * `Err(Vec<Diagnostic>)` — the install didn't even start. Covers:
///   lockfile missing, lockfile parse failure, unsupported
///   `lockfileVersion`, async runtime or HTTP client init failure, or
///   non-frozen mode rejected. No packages were attempted.
///
/// Diagnostic-code mapping (this is load-bearing — the outcome variant
/// alone does not tell the caller which subsystem failed):
///
/// * `Ok(Complete(_))` — no diagnostics of any severity (a single warning
///   makes the outcome `Partial`).
/// * `Ok(Partial { errors, .. })` — `OAM-PKG0004` (per-package fetch /
///   extract failure; as a `Severity::Warning` it is a package-level note
///   that does not fail the install: an optional package that could not be
///   installed, a download with no integrity hash to check, tarball symlinks
///   that were not created, workspace links oam does not create),
///   `OAM-PKG0005` (bin shim warning), `OAM-PKG0007` (`Severity::Warning`:
///   a package's lifecycle scripts were skipped -- untrusted, its identity
///   does not match the lockfile, or `OAM_IGNORE_SCRIPTS` is set),
///   `OAM-PKG0008` (`Severity::Warning`: files that failed to precompile)
///   and `OAM-PKG0009` (`Severity::Error`: a lifecycle script exited
///   non-zero or could not be started).
/// * `Err(_)` — `OAM-PKG0001` (lockfile read or parse),
///   `OAM-PKG0002` (unsupported version), `OAM-PKG0003` (runtime or HTTP
///   client init), `OAM-PKG0019` (no lockfile).
pub fn install(
    project_dir: &Path,
    frozen: bool,
    precompile: bool,
) -> Result<InstallOutcome, Vec<Diagnostic>> {
    install_with_options(project_dir, frozen, precompile, &InstallOptions::default())
}

/// [`install`], with the per-invocation lifecycle-script policy (see
/// [`InstallOptions`]): `--allow-scripts` allows named packages for this call
/// without writing a trust file, and `--strict-scripts` turns every skipped
/// lifecycle script (`OAM-PKG0007`) into an error.
#[allow(clippy::result_large_err)]
pub fn install_with_options(
    project_dir: &Path,
    frozen: bool,
    precompile: bool,
    options: &InstallOptions,
) -> Result<InstallOutcome, Vec<Diagnostic>> {
    // `frozen` is the CI contract and nothing more: it says the lockfile must
    // not be *written*. It does not make this function resolve, and it cannot
    // -- the resolver lives in `oam_pkg` and this crate does not depend on it.
    // Bringing a stale lockfile up to date is `oam install`'s job, done before
    // this call (`make_lockfile_current` in `oam_cli`), so both modes reach
    // here with a lockfile that already describes the project.
    //
    // Keeping resolution out of this crate is deliberate: one implementation of
    // it, in one crate, so `oam install` and `oam add` cannot disagree about a
    // version. A mode that needed this function to change the lockfile would
    // have to grow the resolver here, and that is the boundary being held.
    let _ = frozen;
    // The lockfile must exist either way. A caller that got here without one
    // is a bug in the caller, and saying so is better than an ENOENT from
    // three frames down.
    if !project_dir.join("package-lock.json").is_file() {
        return Err(vec![diag(
            "OAM-PKG0019",
            "package-lock.json does not exist; run `oam install` without \
             --frozen-lockfile to create it",
        )]);
    }
    // Install mutates the project layout (it writes node_modules/, and a
    // package it extracts can carry a tsconfig that a project `extends`). A
    // same-process `oam run` after `oam install` must not see the stale
    // "not found" / stale parsed paths. Drop the current thread's default
    // resolver caches so the next resolve re-stats the filesystem and
    // re-reads tsconfig.
    crate::resolver::default_clear_caches();
    let started = Instant::now();

    let lockfile_path = project_dir.join("package-lock.json");
    let lockfile = read_lockfile(&lockfile_path)?;

    if lockfile.lockfile_version != 3 {
        return Err(vec![diag(
            "OAM-PKG0002",
            format!(
                "unsupported lockfileVersion {} (expected 3); regenerate with npm 9+, or `npm install --lockfile-version 3` on npm 7/8",
                lockfile.lockfile_version
            ),
        )]);
    }

    let node_modules = project_dir.join("node_modules");

    // A5: serialize concurrent `oam install` runs on the same project with an
    // advisory lock under node_modules/.oam. Best-effort -- proceed unlocked if
    // it can't be set up. Held for the rest of the function; dropping it
    // releases the lock (RAII), so every early return below also unlocks.
    let install_lock = acquire_install_lock(&node_modules);

    // Collect non-root packages (the "" key is the project root). A lockfile
    // entry marked `extraneous` is reachable from no edge of the project, and
    // npm writes that flag alone -- so an extraneous entry carries neither
    // `optional` nor `dev` and must not be treated as required. npm neither
    // installs it (`npm ci`) nor keeps it (`npm install` prunes it), so it is
    // left out here as well.
    let mut to_install: Vec<(&str, &LockfileEntry)> = lockfile
        .packages
        .iter()
        .filter(|(key, entry)| !key.is_empty() && !entry.extraneous)
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    // Sort for deterministic install order.
    to_install.sort_by_key(|(k, _)| *k);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| {
            vec![diag(
                "OAM-PKG0003",
                format!("failed to create async runtime: {e}"),
            )]
        })?;

    let client = build_http_client().map_err(|e| {
        vec![diag(
            "OAM-PKG0003",
            format!("failed to create HTTP client: {e}"),
        )]
    })?;

    let mut installed = 0usize;
    let mut errors: Vec<Diagnostic> = Vec::new();
    // A4: lifecycle scripts for TRUSTED packages, collected during the extract
    // loop and run in one pass AFTER link_bins, so a script can call tools in
    // node_modules/.bin (which isn't populated until then).
    let mut pending_scripts: Vec<PendingScripts> = Vec::new();
    // Strict mode: the flag, or OAM_STRICT_SCRIPTS in the environment for the
    // commands the variable gates (`install`, `add`, `update`). `oam remove`
    // passes `strict_scripts_from_env: false`: it has already written the
    // removal before it reifies, so failing here would exit non-zero on a
    // removal that happened (docs/cli-reference.md, OAM_STRICT_SCRIPTS).
    let strict_scripts =
        options.strict_scripts || (options.strict_scripts_from_env && strict_scripts_env());
    // The trust list, honoring `OAM_TRUST_FILE` (an absolute path replacing
    // both default files) and strict mode for a malformed file's OAM-PKG0007.
    let mut trust = crate::trust::TrustConfig::load_with(project_dir, strict_scripts);
    // `--allow-scripts=<pkg,...>`: trust these packages for THIS call only.
    // In memory -- no trust file is written.
    for name in options.allow_script_names() {
        trust.add(&name);
    }
    // Per-package "scripts already ran" stamps live here. A marker is written
    // AFTER a package's lifecycle scripts complete successfully, so a warm
    // install can tell "extracted AND scripts ran" (skip) apart from
    // "extracted but scripts never ran" (a crash between extract and the
    // script pass -- run them once now). This is what gives oam npm's
    // run-once semantics across repeated install() calls.
    let scripts_ran_dir = node_modules.join(".oam").join("scripts-ran");
    let cache_root = project_dir
        .join("node_modules")
        .join(".oam")
        .join("precompile");

    // Plan: the lockfile entries this run installs, as (key, directory name,
    // entry). Everything else is decided here, once, so the install loop, the
    // bin pass and the precompile pass all walk the same list.
    let mut plan: Vec<(&str, &str, &LockfileEntry)> = Vec::new();
    let mut unlinked: Vec<&str> = Vec::new();
    for &(key, entry) in &to_install {
        if entry.link {
            // A workspace / `file:` directory link: `resolved` is a project
            // path, never something to download. oam does not create the
            // link; say so unless something (npm) already put it there.
            if lockfile_key_package(key).is_some()
                && std::fs::symlink_metadata(project_dir.join(key)).is_err()
            {
                unlinked.push(key);
            }
            continue;
        }
        if entry.resolved.is_none() {
            // No tarball of its own: the root, a workspace's source
            // directory, or a dependency bundled inside its parent's tarball.
            continue;
        }
        // The key is e.g. "node_modules/foo", "node_modules/@scope/bar" or,
        // nested, "node_modules/react/node_modules/scheduler"; the package's
        // directory name is what follows the LAST "node_modules/". A key of
        // any other shape is never joined to project_dir.
        let Some(pkg_name) = lockfile_key_package(key) else {
            errors.push(diag(
                "OAM-PKG0004",
                format!(
                    "failed to install {key}: the lockfile key is not a node_modules/<name> path inside the project"
                ),
            ));
            continue;
        };
        if !entry_matches_platform(entry) {
            // npm skips an optional package built for another platform and
            // refuses a required one (EBADPLATFORM). The message names what
            // the entry requires and what this build is, so a refusal is
            // actionable rather than a bare "unsupported platform".
            if !entry.optional {
                errors.push(diag(
                    "OAM-PKG0004",
                    format!(
                        "failed to install {key}: the package does not support this platform \
                         (this build is {} {} {}, the package requires os={} cpu={} libc={}) and is not optional",
                        node_platform(),
                        node_arch(),
                        node_libc().unwrap_or("unknown-libc"),
                        describe_platform_list(entry.os.as_ref()),
                        describe_platform_list(entry.cpu.as_ref()),
                        describe_platform_list(entry.libc.as_ref()),
                    ),
                ));
            }
            continue;
        }
        plan.push((key, pkg_name, entry));
    }
    if !unlinked.is_empty() {
        errors.push(Diagnostic::new(
            "OAM-PKG0004",
            Severity::Warning,
            Origin::Install,
            format!(
                "{} workspace/link package(s) not linked into node_modules (oam install does not create links yet; `npm install` does): {}",
                unlinked.len(),
                unlinked.join(", ")
            ),
        ));
    }

    // Bounded-concurrent tarball prefetch: without it the loop below fetches
    // one tarball at a time (a `block_on` per cache miss), so a fresh install
    // of a large tree pays one network round trip after another. `Prefetch`
    // keeps a bounded lookahead window of [`PREFETCH_CONCURRENCY`] downloads
    // outstanding (in flight plus completed-but-unconsumed) through the one
    // shared client; the serial loop asks for each plan index in order
    // (`take`) and extracts the bytes it gets back, in lockfile order and with
    // the same diagnostics. Peak memory is bounded by the window rather than
    // the sum of the whole tree's tarballs. Cache hits are left to the serial
    // path (a local read is cheap), only network misses are prefetched. Any
    // prefetch failure is carried to its entry and reported there, so error
    // order and wording do not change.
    let cache_dir = crate::tarball_cache::active_dir();
    let mut prefetch = Prefetch::new(&client, cache_dir.as_deref(), &plan, project_dir);

    for (plan_index, &(key, pkg_name, entry)) in plan.iter().enumerate() {
        let Some(resolved) = entry.resolved.as_deref() else {
            continue;
        };
        // The extraction target is project_dir joined with the (validated) key.
        let dest = project_dir.join(key);
        // The name lifecycle-script trust is checked against: the lockfile's
        // `name` when the package is installed under an alias, else the
        // directory name.
        let declared_name = entry.name.as_deref().unwrap_or(pkg_name);

        // Skip already-installed packages (idempotency for partial installs).
        // WARM path: the package was extracted by a prior install run. npm runs
        // pre/install/postinstall exactly ONCE, at extract time -- not on every
        // resolve -- so we do NOT re-run scripts here just because the package
        // is present. We DO run them if the stamp marker is absent, which means
        // a prior run extracted the package but died before the script pass
        // (so the scripts genuinely never ran). The marker is written only
        // after a successful run, below.
        //
        // "Installed" means the version the lockfile names: a package left
        // over from before a lockfile bump is STALE and is re-extracted.
        let manifest_path = dest.join("package.json");
        let present = manifest_path.is_file();
        let stale = present && installed_version_differs(&manifest_path, entry.version.as_deref());
        if present && !stale {
            installed += 1;
            if !script_marker_path(&scripts_ran_dir, key).is_file()
                && let Some(ps) = check_lifecycle_scripts(
                    &dest,
                    key,
                    declared_name,
                    Some(resolved),
                    &scripts_ran_dir,
                    &trust,
                    entry.optional,
                    strict_scripts,
                    &mut errors,
                )
            {
                pending_scripts.push(ps);
            }
            continue;
        }

        // Only http(s) tarballs are fetched. Anything else (`file:`, `git+`,
        // a bare path) is refused here rather than handed to the HTTP client
        // and retried.
        if !(resolved.starts_with("https://") || resolved.starts_with("http://")) {
            errors.push(diag(
                "OAM-PKG0004",
                format!(
                    "failed to install {key}: unsupported `resolved` value '{resolved}' (only http(s) tarball URLs are installed)"
                ),
            ));
            continue;
        }

        let mut notes: Vec<String> = Vec::new();
        let outcome = match prefetch.take(&rt, plan_index) {
            Some(Ok(data)) => extract_tarball_with(&data, &dest, stale, &mut notes),
            Some(Err(e)) => Err(e),
            None => fetch_and_extract(
                &rt,
                &client,
                resolved,
                entry.integrity.as_deref(),
                &dest,
                stale,
                &mut notes,
            ),
        };
        match outcome {
            Ok(()) => {
                installed += 1;
                if entry.integrity.is_none() {
                    errors.push(Diagnostic::new(
                        "OAM-PKG0004",
                        Severity::Warning,
                        Origin::Install,
                        format!(
                            "{key}: the lockfile entry has no integrity hash, so the download from {resolved} was not verified"
                        ),
                    ));
                }
                if !notes.is_empty() {
                    errors.push(Diagnostic::new(
                        "OAM-PKG0004",
                        Severity::Warning,
                        Origin::Install,
                        format!(
                            "{key}: {} symlink(s) in the tarball were not created: {}",
                            notes.len(),
                            summarize_notes(&notes)
                        ),
                    ));
                }
                if stale {
                    // A new version replaced the old one: its scripts have
                    // not run, whatever the old version's stamp says.
                    let _ = std::fs::remove_file(script_marker_path(&scripts_ran_dir, key));
                }
                // FRESH path: the package was just extracted this call, so its
                // scripts have never run -- enqueue them unconditionally.
                if let Some(ps) = check_lifecycle_scripts(
                    &dest,
                    key,
                    declared_name,
                    Some(resolved),
                    &scripts_ran_dir,
                    &trust,
                    entry.optional,
                    strict_scripts,
                    &mut errors,
                ) {
                    pending_scripts.push(ps);
                }
            }
            Err(e) if entry.optional => {
                // npm carries on without an optional dependency that fails.
                errors.push(Diagnostic::new(
                    "OAM-PKG0004",
                    Severity::Warning,
                    Origin::Install,
                    format!("optional package {key} was not installed: {e}"),
                ));
            }
            Err(e) => {
                errors.push(diag("OAM-PKG0004", format!("failed to install {key}: {e}")));
            }
        }
    }

    // Prune: a package directory the lockfile does not name is left over
    // from an earlier dependency set, and resolution would still find it.
    // Leftover extract tempdirs are swept only under the install lock.
    let known_keys: HashSet<&str> = to_install.iter().map(|(key, _)| *key).collect();
    prune_unlisted(
        &node_modules,
        "node_modules",
        &known_keys,
        install_lock.is_some(),
    );

    // Bin linking pass (runs even if some packages failed — link what we can).
    // Bin failures are non-fatal: a missing .bin shim doesn't invalidate the
    // install of the package itself, so the diagnostic lands on the Partial
    // path instead of poisoning an otherwise-clean install with Err.
    let linkable: Vec<(&str, &LockfileEntry)> =
        plan.iter().map(|&(key, _, entry)| (key, entry)).collect();
    link_bins(&node_modules, &linkable, &mut errors);

    // A4: now that the tree and .bin shims are in place, run the lifecycle
    // scripts collected from trusted packages.
    run_lifecycle_scripts(&pending_scripts, strict_scripts, &mut errors);

    // --precompile walks EVERY package in the lockfile, not just the ones
    // extracted by THIS call: a warm tree (a prior `oam install` without the
    // flag, or an npm-installed node_modules) is populated and refreshed too.
    // It runs after the lifecycle-script pass so the tree is final, and the
    // per-file freshness header (transpile fingerprint + source hash) keeps
    // the warm cost to one read + one hash + one open per source file.
    if precompile {
        // `plan`, not the raw lockfile: link entries, entries for another
        // platform and keys that are not package paths are out, as in the
        // install loop above.
        for &(key, _, _) in &plan {
            let dest = project_dir.join(key);
            if !dest.join("package.json").is_file() {
                // Failed to install this run -- already diagnosed above.
                continue;
            }
            // Cache key = the lockfile key relative to the project's
            // node_modules ("react/node_modules/scheduler" for a nested
            // package), so nested packages get distinct cache slots and the
            // run-time reader -- anchored on the innermost node_modules
            // ancestor holding a `.oam/precompile` directory, i.e. this
            // project's -- derives the same path.
            let cache_key = key.strip_prefix("node_modules/").unwrap_or(key);
            let (_, precompile_errors) =
                crate::precompile::precompile_package(&dest, cache_key, &cache_root);
            push_precompile_warning(cache_key, &precompile_errors, &mut errors);
        }
    }

    let elapsed = started.elapsed();

    // Two-pass decision: gather every error first, then classify. That way
    // the empty-errors branch is a single line and the partial branch carries
    // everything we accumulated without re-walking.
    if errors.is_empty() {
        Ok(InstallOutcome::Complete(InstallSummary {
            packages_installed: installed,
            elapsed,
        }))
    } else {
        Ok(InstallOutcome::Partial {
            installed,
            elapsed,
            errors,
        })
    }
}

/// Fold a package's per-file precompile failures into ONE `OAM-PKG0008`
/// warning naming the count and the first few failing files. Precompile is
/// an optimization -- an uncompiled file falls back to runtime transpile --
/// so failures never fail the install, and one bad file does not hide how
/// many others failed with it.
fn push_precompile_warning(
    pkg_key: &str,
    failures: &[crate::precompile::PrecompileError],
    errors: &mut Vec<Diagnostic>,
) {
    if failures.is_empty() {
        return;
    }
    const SHOWN: usize = 3;
    let mut detail = failures
        .iter()
        .take(SHOWN)
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("; ");
    if failures.len() > SHOWN {
        detail.push_str(&format!(" (+{} more)", failures.len() - SHOWN));
    }
    errors.push(Diagnostic::new(
        "OAM-PKG0008",
        Severity::Warning,
        Origin::Install,
        format!(
            "precompile {pkg_key}: {} file(s) failed: {detail}",
            failures.len()
        ),
    ));
}

/// The first few per-entry notes of one package, joined for a single
/// diagnostic line.
fn summarize_notes(notes: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut detail = notes
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("; ");
    if notes.len() > SHOWN {
        detail.push_str(&format!(" (+{} more)", notes.len() - SHOWN));
    }
    detail
}

/// Remove the packages in `dir` (a node_modules directory whose lockfile key
/// is `dir_key`) that the lockfile does not name, then do the same inside
/// every package it does name.
///
/// Only package-shaped entries go: a directory holding a `package.json`, or a
/// link. Dot-entries (`.bin`, `.oam`, tool caches) and anything else that is
/// not a package are left alone -- except, with `sweep_tmp`, the
/// `.<name>.oam-tmp-<pid>-<n>` extract tempdirs an interrupted install left
/// behind (only the process that creates one ever removes it otherwise).
/// The caller passes `sweep_tmp` only while it holds the install lock: no
/// other install is then extracting, so no live tempdir exists. Best-effort:
/// a removal that fails is left for the next install.
fn prune_unlisted(dir: &Path, dir_key: &str, known: &HashSet<&str>, sweep_tmp: bool) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for item in read.flatten() {
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') {
            if sweep_tmp {
                sweep_extract_tempdir(&item.path(), &name);
            }
            continue;
        }
        let path = item.path();
        if !name.starts_with('@') {
            prune_candidate(&path, &format!("{dir_key}/{name}"), known, sweep_tmp);
            continue;
        }
        // A scope directory: its children are the packages. A scope that is
        // itself a link is not walked.
        let is_real_dir = std::fs::symlink_metadata(&path)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        if !is_real_dir {
            continue;
        }
        let Ok(scoped) = std::fs::read_dir(&path) else {
            continue;
        };
        for sub in scoped.flatten() {
            let Ok(sub_name) = sub.file_name().into_string() else {
                continue;
            };
            if sub_name.starts_with('.') {
                if sweep_tmp {
                    sweep_extract_tempdir(&sub.path(), &sub_name);
                }
                continue;
            }
            let sub_key = format!("{dir_key}/{name}/{sub_name}");
            prune_candidate(&sub.path(), &sub_key, known, sweep_tmp);
        }
    }
}

/// Remove `path` when `name` is an extract tempdir name, as
/// `extract_tarball_with` builds it (`.<base>.oam-tmp-<pid>-<n>`), and it is
/// a real directory (a link of that name is left alone).
fn sweep_extract_tempdir(path: &Path, name: &str) {
    if !name.contains(".oam-tmp-") {
        return;
    }
    let is_real_dir = std::fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false);
    if is_real_dir {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// One entry of a node_modules directory for [`prune_unlisted`]: keep and
/// descend when the lockfile names `key`, remove when it is an unlisted
/// package. A link is removed as a link -- its target is never touched.
///
/// A directory the lockfile does NOT name is kept as a container (its own
/// package files removed, its nested packages pruned) when `known` still
/// names an entry underneath it -- a nested key
/// `node_modules/gone/node_modules/child` whose parent `node_modules/gone` is
/// extraneous or absent. Removing the parent wholesale would delete a package
/// this very run just installed and counted.
fn prune_candidate(path: &Path, key: &str, known: &HashSet<&str>, sweep_tmp: bool) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    let is_link = meta.file_type().is_symlink();
    if known.contains(key) {
        if !is_link && meta.is_dir() {
            let nested_key = format!("{key}/node_modules");
            prune_unlisted(&path.join("node_modules"), &nested_key, known, sweep_tmp);
        }
        return;
    }
    if is_link {
        let _ = std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path));
        return;
    }
    if !meta.is_dir() {
        return;
    }
    let nested_prefix = format!("{key}/node_modules/");
    if known.iter().any(|k| k.starts_with(&nested_prefix)) {
        // Something live lives beneath this unlisted parent: remove what is
        // left of the unlisted package itself (its manifest and its files)
        // but keep the directory as the container for its nested entries.
        if path.join("package.json").is_file() {
            let Ok(read) = std::fs::read_dir(path) else {
                return;
            };
            for item in read.flatten() {
                let name = item.file_name();
                if name == "node_modules" {
                    continue;
                }
                let child = item.path();
                let Ok(meta) = std::fs::symlink_metadata(&child) else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    let _ = std::fs::remove_file(&child);
                } else {
                    let _ = std::fs::remove_dir_all(&child);
                }
            }
        }
        let nested_key = format!("{key}/node_modules");
        prune_unlisted(&path.join("node_modules"), &nested_key, known, sweep_tmp);
        return;
    }
    if path.join("package.json").is_file() {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// Acquire the cross-process install lock (A5). Returns the held lock file
/// (drop releases it) or `None` if the lock could not be set up -- in which
/// case the caller proceeds unlocked. `File::lock` blocks until any concurrent
/// holder releases, which is exactly the desired serialize behavior; only a
/// setup *error* (dir/file creation, lock syscall failure) yields `None`.
fn acquire_install_lock(node_modules: &Path) -> Option<std::fs::File> {
    let oam_dir = node_modules.join(".oam");
    std::fs::create_dir_all(&oam_dir).ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(oam_dir.join("install.lock"))
        .ok()?;
    file.lock().ok()?;
    Some(file)
}

// ── Lockfile I/O ────────────────────────────────────────────────────────

fn read_lockfile(path: &Path) -> Result<Lockfile, Vec<Diagnostic>> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        vec![diag(
            "OAM-PKG0001",
            format!(
                "cannot read {}: {e} (run `oam install` to generate one)",
                path.display()
            ),
        )]
    })?;
    let lockfile: Lockfile = serde_json::from_str(&raw).map_err(|e| {
        vec![diag(
            "OAM-PKG0001",
            format!("failed to parse {}: {e}", path.display()),
        )]
    })?;
    Ok(lockfile)
}

// ── HTTP client ─────────────────────────────────────────────────────────

/// The HTTPS client `oam install` fetches with, and `oam self-update` too
/// (crates/oam_cli/src/self_update.rs): one TLS setup, one user agent.
pub fn build_http_client() -> Result<reqwest::Client, reqwest::Error> {
    http_client_builder().build()
}

/// The installer's client, before `build()` (a test adds `no_proxy()`, so a
/// proxy in the environment cannot stand between it and its loopback server;
/// `oam self-update`'s e2e tests build their client the same way).
pub fn http_client_builder() -> reqwest::ClientBuilder {
    // reqwest with rustls-no-provider needs an explicit provider install.
    // The ring provider is already compiled (workspace dep via rustls).
    let _ = rustls::crypto::ring::default_provider().install_default();

    // An idle (per-read) timeout, not a whole-request one: a large tarball
    // on a slow but live link keeps going, while a connection that stops
    // delivering bytes for 120 s still fails. A caller that needs a total
    // deadline sets one per request (self_update.rs does).
    reqwest::ClientBuilder::new()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(120))
        .user_agent(concat!("oam/", env!("CARGO_PKG_VERSION")))
}

// ── Fetch + extract ─────────────────────────────────────────────────────

/// How many tarball downloads the bounded-lookahead prefetch (`Prefetch`)
/// keeps outstanding at once -- in flight plus completed-but-unconsumed.
/// Small enough not to open a socket storm against a single registry and to
/// bound peak memory to this many tarballs, large enough that a tree of
/// dozens of packages is limited by the slowest round trip rather than the
/// sum of all of them.
const PREFETCH_CONCURRENCY: usize = 8;

/// Bounded-lookahead tarball prefetch consumed by the serial install loop in
/// plan order.
///
/// An entry that is already installed (a warm tree), unsupported (non-http(s)
/// `resolved`), or whose tarball is already in the cache is left to the serial
/// path -- a local read is cheap, only network misses are worth overlapping.
/// The candidates are queued in plan order; [`Prefetch::take`] spawns downloads
/// from the queue until [`PREFETCH_CONCURRENCY`] are outstanding, then awaits
/// until the requested index is ready. So peak memory is bounded by the window,
/// not the sum of the whole tree's tarballs.
///
/// Every failure is carried as `Err`, not returned as a function error: the
/// serial loop reports it for that entry, with the same diagnostic and the
/// same optional-package rule it always applied. Nothing here fails the
/// install on its own. A download task that panics or is cancelled (a
/// `JoinError`) leaves its index unknown, so [`Prefetch::take`] returns `None`
/// for it and the serial loop falls back to fetching it itself.
struct Prefetch {
    client: reqwest::Client,
    cache: Option<PathBuf>,
    /// Wanted plan indices not yet spawned, in plan order (front = next to
    /// spawn).
    queue: VecDeque<(usize, String, Option<String>)>,
    /// In-flight downloads, keyed by tokio task id so a `JoinError` (which
    /// carries its id) can be attributed back to a plan index.
    joins: tokio::task::JoinSet<(usize, Result<Vec<u8>, String>)>,
    task_ids: HashMap<tokio::task::Id, usize>,
    /// Results awaited out of order, keyed by plan index, waiting for the
    /// serial loop to reach them. The outstanding window is
    /// `joins.len() + ready.len() <= PREFETCH_CONCURRENCY`.
    ready: HashMap<usize, Result<Vec<u8>, String>>,
    /// Plan indices whose task panicked, was cancelled, or was aborted: never
    /// wanted again, so the serial loop falls back to fetching them.
    failed_joins: HashSet<usize>,
}

impl Prefetch {
    /// Selects the candidates from `plan` (the same synchronous checks the
    /// serial loop makes: present-and-not-stale skip, http(s) only, and
    /// `tarball_cache::has_in` skip) and returns a prefetch that has spawned
    /// nothing yet. A cheap synchronous check, before any task is spawned.
    fn new(
        client: &reqwest::Client,
        cache: Option<&Path>,
        plan: &[(&str, &str, &LockfileEntry)],
        project_dir: &Path,
    ) -> Self {
        let mut queue: VecDeque<(usize, String, Option<String>)> = VecDeque::new();
        for (index, &(key, _, entry)) in plan.iter().enumerate() {
            let Some(resolved) = entry.resolved.as_deref() else {
                continue;
            };
            if !(resolved.starts_with("https://") || resolved.starts_with("http://")) {
                continue;
            }
            let dest = project_dir.join(key);
            let manifest_path = dest.join("package.json");
            let present = manifest_path.is_file();
            let stale =
                present && installed_version_differs(&manifest_path, entry.version.as_deref());
            if present && !stale {
                continue;
            }
            if let (Some(sri), Some(dir)) = (entry.integrity.as_deref(), cache)
                && crate::tarball_cache::has_in(dir, sri)
            {
                continue;
            }
            queue.push_back((index, resolved.to_string(), entry.integrity.clone()));
        }
        Self {
            client: client.clone(),
            cache: cache.map(Path::to_path_buf),
            queue,
            joins: tokio::task::JoinSet::new(),
            task_ids: HashMap::new(),
            ready: HashMap::new(),
            failed_joins: HashSet::new(),
        }
    }

    /// Spawns queued downloads until the outstanding window
    /// (`in flight + completed-but-unconsumed`) reaches
    /// [`PREFETCH_CONCURRENCY`]. Each spawned task drives its own download on
    /// the install runtime; the window is bounded so buffered bytes never
    /// exceed it.
    fn fill(&mut self) {
        while self.joins.len() + self.ready.len() < PREFETCH_CONCURRENCY {
            let Some((index, url, integrity)) = self.queue.pop_front() else {
                break;
            };
            let client = self.client.clone();
            let cache = self.cache.clone();
            let abort = self.joins.spawn(async move {
                let result =
                    prefetch_one(&client, cache.as_deref(), &url, integrity.as_deref()).await;
                (index, result)
            });
            self.task_ids.insert(abort.id(), index);
        }
    }

    /// Drives the window for the requested `plan_index` and returns its
    /// prefetched result when the plan wanted it: `Some(Ok(bytes))` or
    /// `Some(Err(message))`. Returns `None` when the index was never wanted
    /// (skip/cache hit/non-http(s)) or its task panicked or was cancelled, so
    /// the serial loop falls back to `fetch_and_extract` exactly as before.
    ///
    /// The install runtime is `current_thread`: spawned tasks only progress
    /// while `block_on` polls them. Spawn order == plan order == consumption
    /// order, and the window is filled with the earliest queued indices, so
    /// the requested index is always either already ready, already in flight,
    /// or the head of the spawnable window: either way awaiting join results
    /// makes progress because the current-thread scheduler runs the spawned
    /// tasks while `block_on` waits for them. No deadlock.
    fn take(
        &mut self,
        rt: &tokio::runtime::Runtime,
        plan_index: usize,
    ) -> Option<Result<Vec<u8>, String>> {
        // The serial loop asks in plan order; drop any queued index below the
        // requested one that the loop never asked for (it cannot be wanted
        // any more) so it cannot occupy the window.
        while self.queue.front().is_some_and(|(i, _, _)| *i < plan_index) {
            self.queue.pop_front();
        }
        if self.failed_joins.remove(&plan_index) {
            return None;
        }
        // Nothing prefetched at all (a warm tree, or every candidate a cache
        // hit): skip entering the runtime for each plan index the loop asks
        // about.
        if self.queue.is_empty() && self.joins.is_empty() && self.ready.is_empty() {
            return None;
        }
        // Everything that spawns runs INSIDE `block_on`: `fill` calls
        // `JoinSet::spawn` (`tokio::spawn`), which panics outside a runtime
        // context. A ready hit still refills the window for the next index.
        rt.block_on(async {
            if let Some(result) = self.ready.remove(&plan_index) {
                self.fill();
                return Some(result);
            }
            self.fill();
            loop {
                // Checked each iteration because a `JoinError` may have
                // marked the requested index failed while other results are
                // still coming in.
                if self.failed_joins.remove(&plan_index) {
                    return None;
                }
                if let Some(result) = self.ready.remove(&plan_index) {
                    return Some(result);
                }
                match self.joins.join_next_with_id().await {
                    Some(Ok((id, (index, result)))) => {
                        self.task_ids.remove(&id);
                        if index == plan_index {
                            return Some(result);
                        }
                        self.ready.insert(index, result);
                        self.fill();
                    }
                    Some(Err(join_err)) => {
                        // Task panicked or was cancelled (JoinError): mark its
                        // plan index failed so take() returns None for it
                        // instead of hanging or awaiting a task that is gone.
                        let id = join_err.id();
                        if let Some(index) = self.task_ids.remove(&id) {
                            self.failed_joins.insert(index);
                        }
                        self.fill();
                    }
                    None => {
                        // Nothing in flight and the requested index is neither
                        // ready nor failed: it was never wanted (not queued:
                        // skipped/cache hit/non-http(s)).
                        return None;
                    }
                }
            }
        })
    }
}

/// One prefetched tarball: the same cache-or-download-then-verify order
/// [`tarball_bytes_with`] uses, async over the shared client (no nested
/// `block_on`: this runs on the install runtime's own reactor).
///
/// The bytes are hashed ONCE per path: a cache hit was verified by
/// [`crate::tarball_cache::get_in`] and is returned as-is; a download is
/// verified here and stored through `put_verified` (which does not re-hash).
async fn prefetch_one(
    client: &reqwest::Client,
    cache: Option<&Path>,
    url: &str,
    integrity: Option<&str>,
) -> Result<Vec<u8>, String> {
    prefetch_one_with(verify_integrity, client, cache, url, integrity).await
}

/// [`prefetch_one`] with the integrity check as a parameter, so a test can
/// count the hashes it makes.
async fn prefetch_one_with(
    verify: impl Fn(&[u8], &str) -> Result<(), String>,
    client: &reqwest::Client,
    cache: Option<&Path>,
    url: &str,
    integrity: Option<&str>,
) -> Result<Vec<u8>, String> {
    if let (Some(sri), Some(dir)) = (integrity, cache)
        && let Some(hit) = crate::tarball_cache::get_in(dir, sri, &verify)
    {
        // `get_in` already hashed these bytes against `sri`.
        return Ok(hit);
    }
    let data = download_async_with_retry(client, url, 3).await?;
    if let Some(sri) = integrity {
        verify(&data, sri)?;
        if let Some(dir) = cache {
            crate::tarball_cache::put_verified(dir, sri, &data);
        }
    }
    Ok(data)
}

/// [`download_with_retry`] as a future, for the prefetch tasks (which already
/// run inside the runtime and must not call `Runtime::block_on`).
async fn download_async_with_retry(
    client: &reqwest::Client,
    url: &str,
    retries: usize,
) -> Result<Vec<u8>, String> {
    let mut last_err = String::new();
    for attempt in 0..=retries {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let resp = match client.get(url).send().await {
            Ok(resp) => resp,
            Err(e) => {
                last_err = format!("request to {url}: {e}");
                continue;
            }
        };
        let status = resp.status();
        if !status.is_success() {
            let msg = format!("HTTP {status} for {url}");
            if !status_is_transient(status) {
                return Err(msg);
            }
            last_err = msg;
            continue;
        }
        match resp.bytes().await {
            Ok(bytes) => return Ok(bytes.to_vec()),
            Err(e) => {
                last_err = format!("reading body from {url}: {e}");
                continue;
            }
        }
    }
    Err(last_err)
}

fn fetch_and_extract(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    url: &str,
    integrity: Option<&str>,
    dest: &Path,
    replace: bool,
    notes: &mut Vec<String>,
) -> Result<(), String> {
    let data = tarball_bytes(rt, client, url, integrity)?;
    extract_tarball_with(&data, dest, replace, notes)
}

/// The tarball bytes for one lockfile entry, from the cache when it holds
/// them and from `url` otherwise -- fetching and extracting are separable so
/// each half can be driven on its own.
///
/// The cache is resolved ONCE here (`tarball_cache::active_dir`), because it
/// is a property of the process: whether it is switched off, and where it
/// lives. The directory it yields is then passed explicitly to the read and
/// the store, which is what lets a test drive those two against a directory it
/// chose -- this crate forbids `unsafe` (`#![forbid(unsafe_code)]` in lib.rs,
/// so an in-process `set_var` is out of reach) and the real `install()` would
/// otherwise read the developer's own cache.
///
/// Preconditions, both the caller's: `url` is an http(s) URL (install checks
/// that before getting here), and the returned bytes are what the integrity
/// names when one was given -- a cache hit is verified in
/// [`crate::tarball_cache::get_in`], and a download is verified once here
/// before it is returned, stored, or handed on to be extracted. Each path
/// hashes the bytes exactly once.
fn tarball_bytes(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    url: &str,
    integrity: Option<&str>,
) -> Result<Vec<u8>, String> {
    tarball_bytes_with(
        crate::tarball_cache::active_dir().as_deref(),
        rt,
        client,
        url,
        integrity,
    )
}

/// [`tarball_bytes`] against an explicit cache directory (`None` = no cache).
fn tarball_bytes_with(
    cache: Option<&Path>,
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    url: &str,
    integrity: Option<&str>,
) -> Result<Vec<u8>, String> {
    tarball_bytes_with_verify(verify_integrity, cache, rt, client, url, integrity)
}

/// [`tarball_bytes_with`] with the integrity check as a parameter, so a test
/// can count the hashes it makes. The verify closure is called ONCE on every
/// path that has an integrity: by `get_in` on a cache hit, here on a download.
fn tarball_bytes_with_verify(
    verify: impl Fn(&[u8], &str) -> Result<(), String>,
    cache: Option<&Path>,
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    url: &str,
    integrity: Option<&str>,
) -> Result<Vec<u8>, String> {
    // Cache first, keyed by the integrity -- which IS the tarball's content
    // address, so a hit is provably the bytes the lockfile names (the read
    // re-hashes against the integrity string; see tarball_cache). Only an
    // entry WITH an integrity can be cached: without one there is nothing to
    // key it by, and an unkeyed cache would serve whatever happened to be
    // there -- which is also why an entry with no integrity never reads the
    // cache at all.
    if let (Some(sri), Some(dir)) = (integrity, cache)
        && let Some(hit) = crate::tarball_cache::get_in(dir, sri, &verify)
    {
        // `get_in` already hashed these bytes against `sri`; a second hash
        // here would buy nothing.
        return Ok(hit);
    }
    // Retry up to 3 times: registry CDNs see transient 5xx and TLS resets on
    // CI runners; npm itself defaults to 5. One retry (the original) gave up
    // too easily for flaky-network environments without adding meaningful
    // resilience over zero retries. A 4xx other than 408/429 is final and is
    // not retried (see `status_is_transient`).
    let data = download_with_retry(rt, client, url, 3)?;
    // An entry without an integrity hash is extracted unverified; the caller
    // reports that as a warning. With one, verify ONCE here, before the bytes
    // are stored or returned; `put_verified` then stores them without
    // re-hashing, so a registry that served something else neither lands in
    // the cache nor reaches extraction.
    if let Some(sri) = integrity {
        verify(&data, sri)?;
        if let Some(dir) = cache {
            crate::tarball_cache::put_verified(dir, sri, &data);
        }
    }
    Ok(data)
}

fn download_with_retry(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    url: &str,
    retries: usize,
) -> Result<Vec<u8>, String> {
    let mut last_err = String::new();
    for attempt in 0..=retries {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
        // The error carries whether another attempt can help.
        match rt.block_on(async {
            let resp = match client.get(url).send().await {
                Ok(resp) => resp,
                Err(e) => return Err((format!("request to {url}: {e}"), true)),
            };
            let status = resp.status();
            if !status.is_success() {
                return Err((
                    format!("HTTP {status} for {url}"),
                    status_is_transient(status),
                ));
            }
            match resp.bytes().await {
                Ok(bytes) => Ok(bytes.to_vec()),
                Err(e) => Err((format!("reading body from {url}: {e}"), true)),
            }
        }) {
            Ok(bytes) => return Ok(bytes),
            Err((e, transient)) => {
                if !transient {
                    return Err(e);
                }
                last_err = e;
            }
        }
    }
    Err(last_err)
}

/// Whether an unsuccessful HTTP status is worth retrying. A 4xx answer is
/// the registry's final word on that URL (404 missing, 401/403 refused) --
/// except 408 Request Timeout and 429 Too Many Requests, which ask the
/// client to come back. Everything else (5xx, an unexpected 3xx) is retried.
fn status_is_transient(status: reqwest::StatusCode) -> bool {
    !status.is_client_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

// ── SRI integrity verification ──────────────────────────────────────────

/// Check `data` against an SRI string: one or more whitespace-separated
/// `<algo>-<base64>[?options]` hashes. As npm (ssri) does, only the strongest
/// algorithm present is checked, and any one hash of that algorithm matching
/// passes; hashes of an algorithm oam does not know are ignored when a known
/// one is present.
pub(crate) fn verify_integrity(data: &[u8], integrity: &str) -> Result<(), String> {
    // Strongest first.
    const KNOWN: [&str; 4] = ["sha512", "sha384", "sha256", "sha1"];

    let mut hashes: Vec<(&str, &str)> = Vec::new();
    for token in integrity.split_whitespace() {
        let (algo, rest) = token
            .split_once('-')
            .ok_or_else(|| format!("invalid SRI format: {integrity}"))?;
        let hash_b64 = rest.split('?').next().unwrap_or(rest);
        hashes.push((algo, hash_b64));
    }
    let Some((first_algo, _)) = hashes.first() else {
        return Err(format!("invalid SRI format: {integrity}"));
    };
    let Some(algo) = KNOWN
        .iter()
        .find(|known| hashes.iter().any(|(a, _)| a == *known))
    else {
        return Err(format!("unsupported hash algorithm: {first_algo}"));
    };

    let computed: Vec<u8> = match *algo {
        "sha512" => {
            use sha2::{Digest, Sha512};
            Sha512::digest(data).to_vec()
        }
        "sha384" => {
            use sha2::{Digest, Sha384};
            Sha384::digest(data).to_vec()
        }
        "sha256" => {
            use sha2::{Digest, Sha256};
            Sha256::digest(data).to_vec()
        }
        _ => {
            use sha1::Digest;
            sha1::Sha1::digest(data).to_vec()
        }
    };

    let mut undecodable: Option<String> = None;
    for (_, hash_b64) in hashes.iter().filter(|(a, _)| a == algo) {
        match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, hash_b64) {
            Ok(expected) if expected == computed => return Ok(()),
            Ok(_) => {}
            Err(e) => undecodable = Some(format!("invalid base64 in integrity: {e}")),
        }
    }
    Err(undecodable.unwrap_or_else(|| format!("{algo} integrity mismatch")))
}

// ── Tarball extraction ──────────────────────────────────────────────────

#[cfg(test)]
fn extract_tarball(data: &[u8], dest: &Path) -> Result<(), String> {
    extract_tarball_with(data, dest, false, &mut Vec::new())
}

/// Extract a package tarball to `dest`.
///
/// `replace` is for a `dest` that holds a STALE install (another version):
/// the complete package already there is then replaced instead of being
/// taken for a peer's finished copy. `notes` collects one line per tarball
/// entry that was deliberately not created (see `create_symlink_entry`).
fn extract_tarball_with(
    data: &[u8],
    dest: &Path,
    replace: bool,
    notes: &mut Vec<String>,
) -> Result<(), String> {
    // Atomic extract: extract into a sibling tempdir first, then rename to
    // `dest`. If anything fails mid-extract (ENOSPC, tar truncation, path
    // traversal, etc.) we remove the tempdir and `dest` stays untouched, so
    // the next install run will retry from scratch instead of seeing a
    // half-written package whose package.json exists (the idempotency
    // shortcut in install() trusts package.json presence).
    let parent = dest
        .parent()
        .ok_or_else(|| format!("extract destination has no parent dir: {}", dest.display()))?;
    let base = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("extract destination has no file name: {}", dest.display()))?;
    // Per-process unique tempdir suffix. We can't randomize across processes
    // without a syscall, but combining pid + a monotonic counter is enough to
    // avoid collisions WITHIN this process. A racing sibling process picks a
    // different pid, so its tempdir is distinct too.
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp_id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.oam-tmp-{}-{}",
        base,
        std::process::id(),
        tmp_id
    ));
    // A leftover tempdir from a prior crashed run with the same pid+counter
    // would be unusual but possible; clean it first so create_dir_all below
    // works on a fresh tree.
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)
        .map_err(|e| format!("create extract tempdir {}: {e}", tmp.display()))?;

    let result = extract_into(data, &tmp, notes);
    match result {
        Ok(()) => {
            // A peer that FULLY installed dest (package.json present) between
            // the caller's idempotency check and now wins; drop our tempdir
            // and accept the peer's copy -- both are SRI-verified upstream,
            // so functionally equivalent. We key on package.json presence,
            // NOT bare existence: dest may exist as a stale/partial dir from
            // a prior crashed extract (dir created, package.json never
            // written), which must be replaced, not accepted. Under `replace`
            // the complete package at dest is the stale version this extract
            // is here to replace, so it is never accepted either.
            if !replace && dest.join("package.json").is_file() {
                let _ = std::fs::remove_dir_all(&tmp);
                return Ok(());
            }
            // Clear any stale/partial dest: rename() will not overwrite a
            // non-empty directory, so a leftover from a crashed run would
            // make the rename fail.
            if dest.exists() {
                let _ = std::fs::remove_dir_all(dest);
            }
            match std::fs::rename(&tmp, dest) {
                Ok(()) => Ok(()),
                Err(e) => {
                    // Lost a rename race (a peer populated dest after our
                    // clear) or a transient FS error. If dest now has a
                    // package.json, accept the peer's copy; else surface it.
                    let _ = std::fs::remove_dir_all(&tmp);
                    if !replace && dest.join("package.json").is_file() {
                        Ok(())
                    } else {
                        Err(format!(
                            "rename {} -> {}: {e}",
                            tmp.display(),
                            dest.display()
                        ))
                    }
                }
            }
        }
        Err(e) => {
            // Pre-extract failure: dest still pristine. Tempdir cleanup is
            // best-effort -- if it fails the tempdir name is unique enough
            // that it won't poison a later install, and the next locked
            // install's prune pass sweeps it (`sweep_extract_tempdir`).
            let _ = std::fs::remove_dir_all(&tmp);
            Err(e)
        }
    }
}

/// Whether any existing component of `rel`, walked from `dest`, is a symlink.
/// A write to `dest/rel` would then land wherever the link points, which the
/// lexical checks on `rel` say nothing about.
fn crosses_symlink(dest: &Path, rel: &Path) -> bool {
    let mut cur = dest.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        let is_link = std::fs::symlink_metadata(&cur)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_link {
            return true;
        }
    }
    false
}

fn extract_into(data: &[u8], dest: &Path, notes: &mut Vec<String>) -> Result<(), String> {
    let gz = flate2::read::GzDecoder::new(data);
    let mut archive = tar::Archive::new(gz);

    // Clean the dest once: `Path::join` followed by lexical `starts_with`
    // would falsely reject a non-canonical `dest` (e.g. `/tmp/./x` joined
    // with a normal file). Cleaning both sides puts the comparison on a
    // canonical basis.
    let dest_clean = path_clean(dest);
    // `dest` starts empty, so the only symlinks under it are the ones this
    // tarball's own entries created; until one exists there is nothing for
    // a later entry to be written through.
    let mut symlinks_created = false;

    for entry in archive.entries().map_err(|e| format!("tar entries: {e}"))? {
        let mut entry = entry.map_err(|e| format!("tar entry: {e}"))?;
        let path = entry.path().map_err(|e| format!("tar entry path: {e}"))?;

        // An entry path is a chain of ordinary names. `..`, a root or a
        // drive prefix is refused outright rather than normalized: a path
        // that needs normalizing is not one `npm pack` writes.
        let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
        let mut ordinary = true;
        for comp in path.components() {
            match comp {
                std::path::Component::Normal(name) => parts.push(name),
                std::path::Component::CurDir => {}
                _ => ordinary = false,
            }
        }
        if !ordinary {
            return Err(format!(
                "tarball path traversal: {} escapes {}",
                path.display(),
                dest.display()
            ));
        }

        // npm tarballs wrap everything under one root directory -- `package/`
        // by convention, but npm strips the first component whatever it is
        // called, and so does this. The root itself, and a stray entry beside
        // it, have nothing left and are skipped.
        if parts.len() < 2 {
            continue;
        }
        let rel: PathBuf = parts[1..].iter().collect();

        let target = dest.join(&rel);
        let target_clean = path_clean(&target);

        // Lexical containment, kept as a backstop for what the component
        // check cannot see (on Windows a name like `C:x` re-parses as a
        // drive-relative path once joined).
        if !target_clean.starts_with(&dest_clean) {
            return Err(format!(
                "tarball path traversal: {} escapes {}",
                rel.display(),
                dest.display()
            ));
        }

        // Real containment: nothing is created THROUGH a symlink. For a file
        // or directory that covers the final component too (writing to an
        // existing link follows it); a symlink entry replaces whatever link
        // is at its own path, so only its parents are checked.
        let kind = entry.header().entry_type();
        if symlinks_created {
            let through = if kind == tar::EntryType::Symlink {
                rel.parent()
            } else {
                Some(rel.as_path())
            };
            if through.is_some_and(|p| crosses_symlink(dest, p)) {
                return Err(format!(
                    "tarball path traversal: {} is reached through a symlink",
                    rel.display()
                ));
            }
        }

        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }

        // Handle directories and files.
        if kind.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| format!("create dir {}: {e}", target.display()))?;
        } else if kind.is_file() || kind == tar::EntryType::Regular {
            let mut contents = Vec::new();
            entry
                .read_to_end(&mut contents)
                .map_err(|e| format!("read tar entry {}: {e}", rel.display()))?;
            std::fs::write(&target, &contents)
                .map_err(|e| format!("write {}: {e}", target.display()))?;

            // Preserve execute permissions on Unix.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(mode) = entry.header().mode() {
                    let _ = std::fs::set_permissions(
                        &target,
                        std::fs::Permissions::from_mode(tarball_file_mode(mode)),
                    );
                }
            }
        } else if kind == tar::EntryType::Symlink {
            let link_name = match entry.link_name() {
                Ok(Some(name)) => name.into_owned(),
                _ => continue, // unreadable / empty link target: skip
            };
            match create_symlink_entry(&link_name, &target, &dest_clean, &rel)? {
                None => symlinks_created = true,
                Some(note) => notes.push(note),
            }
        }
        // Other entry types (hardlinks, char/block devices, FIFOs) are not
        // produced by `npm pack` and are skipped.
    }
    Ok(())
}

/// The permission bits an extracted file gets from its tar header `mode`.
/// The nine permission bits are npm's default extract mode (file mode 0o666
/// OR'd in, umask 0o022 taken out): only the execute bits carry over, group
/// and other write are dropped, and the file is always readable by everyone
/// and writable by its owner. Setuid, setgid and sticky are dropped too, as
/// the tar crate's own unpack does when it is not told to preserve
/// permissions. So a header of 0o4755 yields 0o755 and one of 0o000 yields
/// 0o644.
#[cfg(any(unix, test))]
fn tarball_file_mode(header_mode: u32) -> u32 {
    (header_mode & 0o755) | 0o644
}

/// Create a symlink entry from an npm tarball, with a target-traversal guard.
///
/// `target` is the link's (already dest-validated) location; `link_name` is the
/// stored target path. The target is resolved relative to the link's own
/// directory and must stay within `dest_clean`: a within-package link (the
/// common case) is created; one that escapes the package -- whether a malicious
/// `../../etc/passwd` or an unsupported cross-package/workspace link -- is
/// skipped with a note rather than created or aborted.
///
/// The containment check is lexical, so the stored target must be one a
/// lexical check can speak for: any `..` comes first (`../lib/x`, never
/// `a/../x`), and it is not absolute. The leading `..` then only climb the
/// link's own parents, which `extract_into` has verified are real
/// directories; a `..` AFTER a name could climb out of whatever link that
/// name turns out to be.
///
/// Unix creates the symlink. On non-Unix it is skipped with a note: Windows
/// symlinks need a privilege normal accounts lack and require knowing file-vs-
/// dir up front, and npm itself shims bins separately rather than relying on
/// tarball symlinks there.
///
/// Returns `Ok(None)` when the link was created and `Ok(Some(note))` when it
/// was skipped. The note goes to the caller's diagnostics -- nothing here
/// prints (see `warnings.rs`: the loader never writes to stderr itself).
fn create_symlink_entry(
    link_name: &Path,
    target: &Path,
    dest_clean: &Path,
    rel: &Path,
) -> Result<Option<String>, String> {
    let mut seen_name = false;
    let mut plain = true;
    for comp in link_name.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => plain &= !seen_name,
            std::path::Component::Normal(_) => seen_name = true,
            _ => plain = false,
        }
    }
    let link_parent = target.parent().unwrap_or(target);
    let resolved = path_clean(&link_parent.join(link_name));
    if !plain || !resolved.starts_with(dest_clean) {
        return Ok(Some(format!(
            "{} -> {} (target outside the package)",
            rel.display(),
            link_name.display()
        )));
    }

    #[cfg(unix)]
    let skipped: Option<String> = {
        // Replace any stale entry so a re-extract is idempotent.
        let _ = std::fs::remove_file(target);
        std::os::unix::fs::symlink(link_name, target).map_err(|e| {
            format!(
                "symlink {} -> {}: {e}",
                target.display(),
                link_name.display()
            )
        })?;
        None
    };
    #[cfg(not(unix))]
    let skipped: Option<String> = Some(format!(
        "{} -> {} (symlinks need a privilege on this platform)",
        rel.display(),
        link_name.display()
    ));
    Ok(skipped)
}

// ── Bin linking ─────────────────────────────────────────────────────────

/// Removes `.bin` shims that no longer belong to any package the lockfile
/// names, from the root `node_modules/.bin` and each nested
/// `<pkg>/node_modules/.bin`, and returns the command names removed. A shim
/// in one `.bin` is claimed only by packages whose nearest enclosing
/// `node_modules` is that one (see [`owning_node_modules`]).
///
/// `link_bins` only ever *creates* shims, so a package removed from the
/// lockfile leaves its command behind -- a dangling shim pointing at a
/// deleted file, which is worse than no shim because the shell finds it and
/// then fails. `oam install` cannot fix this in general: a shim may belong to
/// a package npm installed and the lockfile still names, and deleting a shim
/// oam did not create would break a working tree. So this runs only on the
/// explicit removal path, where the caller knows the lockfile is the whole
/// truth.
///
/// A shim is removed only when BOTH hold:
///
/// * no lockfile entry still declares that command name in its `bin` (so a
///   package that merely changed version keeps its shim), and
/// * it is **broken or oam-shaped**: on unix a symlink whose target no
///   longer exists, on Windows a `.cmd` file oam writes. A live symlink oam
///   did not create -- npm's `.bin` layout on unix, or a hand-made link -- is
///   left alone, because a removal that prunes something working is worse
///   than a stale shim.
///
/// Removal is best-effort: one that fails is left for the next run.
///
/// `pub(crate)`: it takes [`LockfileEntry`], which is not part of this
/// module's public surface. [`prune_stale_bins`] is the public entry point.
pub(crate) fn prune_stale_bin_shims(
    node_modules: &Path,
    packages: &[(&str, &LockfileEntry)],
) -> Vec<String> {
    let project_root = node_modules.parent().unwrap_or(node_modules);

    // Every command name the lockfile still declares -- from the lockfile's
    // own `bin` field (falling back to the installed package.json, as
    // link_bins does, so a shim is never dropped for a package that is still
    // there) -- grouped under the `.bin` directory that owns it (the `.bin`
    // of the package's nearest enclosing node_modules, as in `link_bins`).
    let mut wanted: BTreeMap<PathBuf, HashSet<String>> = BTreeMap::new();
    for (key, entry) in packages {
        if lockfile_key_package(key).is_none() {
            continue;
        }
        let Some(owner) = owning_node_modules(key) else {
            continue;
        };
        let pkg_dir = project_root.join(key);
        let bin_field = match entry.bin.clone() {
            Some(bin) => bin,
            None => {
                let Ok(raw) = std::fs::read_to_string(pkg_dir.join("package.json")) else {
                    continue;
                };
                let Ok(pj) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    continue;
                };
                let Some(bin) = pj.get("bin").cloned() else {
                    continue;
                };
                bin
            }
        };
        let bin_dir = project_root.join(owner).join(".bin");
        let names = wanted.entry(bin_dir).or_default();
        let pkg_name: &str = entry.name.as_deref().unwrap_or(*key);
        match &bin_field {
            serde_json::Value::String(_) => {
                if let Some(name) = safe_bin_name(pkg_name) {
                    names.insert(name.to_string());
                }
            }
            serde_json::Value::Object(map) => {
                for name in map.keys() {
                    if let Some(name) = safe_bin_name(name) {
                        names.insert(name.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    // The walk above descends only the `node_modules` structure, so a
    // workspace-prefixed key (`packages/a/node_modules/x`, which `link_bins`
    // DOES write a shim for) names a `.bin` outside it. Add every `.bin`
    // directory the lockfile's wanted map names when the walk did not already
    // return it -- a BTreeSet so each directory is swept exactly once and the
    // order stays deterministic.
    let mut bin_dirs: BTreeSet<PathBuf> = nested_bin_dirs(node_modules).into_iter().collect();
    for bin_dir in wanted.keys() {
        if bin_dir.is_dir() {
            bin_dirs.insert(bin_dir.clone());
        }
    }

    let mut removed = Vec::new();
    for bin_dir in bin_dirs {
        let Ok(read) = std::fs::read_dir(&bin_dir) else {
            continue;
        };
        // The commands THIS `.bin` dir's packages still declare; a `.bin`
        // with no lockfile package behind it has an empty set, so only its
        // broken or oam-shaped shims are swept.
        let empty: HashSet<String> = HashSet::new();
        let wanted_here = wanted.get(&bin_dir).unwrap_or(&empty);
        for item in read.flatten() {
            let Ok(file_name) = item.file_name().into_string() else {
                continue;
            };
            // A shim is `<name>` on unix and `<name>.cmd` on Windows. npm's
            // `.ps1` / `.sh` companions and any dot-entry are not ours to
            // remove.
            let (name, from_cmd) = match file_name.strip_suffix(".cmd") {
                Some(stem) => (stem, true),
                None => (file_name.as_str(), false),
            };
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            // `wanted_here` holds command names as the packages spell them,
            // so a package whose bin is itself named `foo.cmd` is matched by
            // the full file name rather than the stripped stem.
            if wanted_here.contains(name) || wanted_here.contains(&file_name) {
                continue;
            }
            let path = item.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            // A directory of that name is not a shim.
            if meta.is_dir() && !meta.file_type().is_symlink() {
                continue;
            }
            // The second condition: only something broken or oam-shaped goes.
            let removable = if meta.file_type().is_symlink() {
                // Unix (and a symlinked shim anywhere): the package a shim
                // points at is gone exactly when the link is broken, so that
                // is the discriminator. `metadata` follows the link, so an
                // error here is the missing target. A LIVE link is left alone
                // -- it may be npm's, or a hand-made one, and pruning something
                // that works is worse than leaving a stale shim.
                std::fs::metadata(&path).is_err()
            } else {
                // A regular file is only ours on Windows, where oam writes .cmd.
                cfg!(windows) && from_cmd
            };
            if !removable {
                continue;
            }
            let removed_ok = if meta.file_type().is_symlink() {
                std::fs::remove_file(&path).is_ok() || std::fs::remove_dir(&path).is_ok()
            } else {
                std::fs::remove_file(&path).is_ok()
            };
            if removed_ok {
                removed.push(name.to_string());
            }
        }
    }
    removed.sort();
    removed
}

/// Every `.bin` directory oam may have written shims into under
/// `node_modules`: the root `node_modules/.bin` and
/// `<pkg>/node_modules/.bin` at every nesting level, found by walking the
/// tree on disk (so a nested `.bin` whose owning package has left the
/// lockfile is still swept).
///
/// The walk descends ONLY the `node_modules` structure: from a
/// `node_modules` directory it visits package directories (a plain name, or
/// a `@scope/name` pair), and from a package directory it looks ONLY at its
/// `node_modules` child. A package's own source tree (`lib/`, `dist/`,
/// `test/fixtures/...`) can hold anything -- a `node_modules/.bin` under a
/// fixture is NOT one oam wrote -- and walking it would be an unbounded
/// readdir over every installed package. Dot-entries (`.bin`, `.oam`, ...),
/// symlinked directories (workspace links, which may point anywhere or
/// loop) and unreadable directories are skipped. Sorted, so the walk order
/// -- and the order of the returned removed names -- is deterministic.
fn nested_bin_dirs(node_modules: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if node_modules.join(".bin").is_dir() {
        out.push(node_modules.join(".bin"));
    }
    // A `node_modules` directory to scan: each non-dot, non-link child dir is a
    // package (a `@scope` dir is descended one level into its members).
    let mut stack: Vec<PathBuf> = vec![node_modules.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for item in read.flatten() {
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            // `DirEntry::file_type` does not follow symlinks: a linked package
            // directory is skipped rather than walked.
            if !item.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let path = item.path();
            if name.starts_with('@') {
                // A scope directory: its children are the packages. Descend
                // once (never infinite: the children are treated as packages).
                if let Ok(members) = std::fs::read_dir(&path) {
                    for member in members.flatten() {
                        let mname = member.file_name().into_string().unwrap_or_default();
                        if mname.is_empty() || mname.starts_with('.') {
                            continue;
                        }
                        if !member.file_type().is_ok_and(|t| t.is_dir()) {
                            continue;
                        }
                        visit_package_dir(&member.path(), &mut out, &mut stack);
                    }
                }
            } else {
                visit_package_dir(&path, &mut out, &mut stack);
            }
        }
    }
    out.sort();
    out
}

/// For one package directory found under a `node_modules`: record its own
/// `node_modules/.bin` if that exists, and queue its `node_modules` (when it
/// is a directory) to be scanned for further nesting. Nothing else inside the
/// package (its source tree) is ever read.
fn visit_package_dir(pkg_dir: &Path, out: &mut Vec<PathBuf>, stack: &mut Vec<PathBuf>) {
    let nested = pkg_dir.join("node_modules");
    if !nested.is_dir() || nested.is_symlink() {
        return;
    }
    let nested_bin = nested.join(".bin");
    if nested_bin.is_dir() {
        out.push(nested_bin);
    }
    stack.push(nested);
}

/// Removes the `.bin` shims a lockfile no longer justifies -- from the root
/// `node_modules/.bin` and every nested `<pkg>/node_modules/.bin` -- for the
/// explicit-removal path (`oam remove`).
///
/// Reads `project_dir/package-lock.json` itself, so a caller does not need
/// this module's private lockfile types. Returns the command names removed;
/// an unreadable or unparseable lockfile removes nothing (the caller has
/// already validated it, and a lockfile that cannot be read names no
/// packages, which must not be taken as licence to delete every shim).
///
/// See `prune_stale_bin_shims` (private) for why this is not part of
/// `oam install`.
pub fn prune_stale_bins(project_dir: &Path) -> Vec<String> {
    let lockfile_path = project_dir.join("package-lock.json");
    let Ok(lockfile) = read_lockfile(&lockfile_path) else {
        return Vec::new();
    };
    // An `extraneous` entry is skipped by `install_with_options` and its
    // directory pruned, so a `bin` it declares is not a wanted command --
    // counting it would keep a dangling `.bin` shim alive past the package.
    let packages: Vec<(&str, &LockfileEntry)> = lockfile
        .packages
        .iter()
        .filter(|(key, entry)| !key.is_empty() && !entry.extraneous)
        .map(|(key, entry)| (key.as_str(), entry))
        .collect();
    prune_stale_bin_shims(&project_dir.join("node_modules"), &packages)
}

/// Scan installed packages for `bin` entries and create shims in the `.bin`
/// of each package's nearest enclosing `node_modules` directory.
///
/// Every package with a `bin` field gets shims there, as npm does: a
/// top-level package into `node_modules/.bin`, a package nested under `zeta`
/// into `node_modules/zeta/node_modules/.bin`, a scoped package
/// `node_modules/@s/a` into `node_modules/.bin`, and
/// `node_modules/@s/a/node_modules/@t/b` into
/// `node_modules/@s/a/node_modules/.bin`. Within one `.bin` directory the
/// first package in lockfile-key order wins a name collision; a later
/// package declaring the same command does NOT replace the existing shim.
///
/// `errors` is appended to (never returned as `Err`) so the caller can
/// classify once. The create-dir and canonicalize-failure paths surface
/// `OAM-PKG0005` warnings, and so does each shim that could not be written
/// or whose `bin` entry is not usable -- as diagnostics, never as prose on
/// stderr, so `oam install --json` stays JSONL. Each `.bin` directory is
/// handled on its own: a failure on one (create or canonicalize) warns and
/// skips only that directory's shims, never the others.
pub(crate) fn link_bins(
    node_modules: &Path,
    packages: &[(&str, &LockfileEntry)],
    errors: &mut Vec<Diagnostic>,
) {
    let project_root = node_modules.parent().unwrap_or(node_modules);

    // Sort by lockfile key so "first wins" on a command-name collision is a
    // fixed order, whatever order the caller listed the packages in.
    let mut sorted: Vec<(&str, &LockfileEntry)> = packages.to_vec();
    sorted.sort_by_key(|(key, _)| *key);

    // bin_dir -> (command name -> target inside its package); keys are the
    // command names, and a repeated name keeps the first target seen in
    // lockfile-key order (insertion, then `or_insert` never overwrites).
    let mut groups: BTreeMap<PathBuf, BTreeMap<String, PathBuf>> = BTreeMap::new();

    for (key, entry) in &sorted {
        // Only a key that names a package inside node_modules (a key of any
        // other shape is never joined to the project directory).
        if lockfile_key_package(key).is_none() {
            continue;
        }
        let Some(owner) = owning_node_modules(key) else {
            continue;
        };
        let pkg_dir = project_root.join(key);

        let bin_field = if let Some(ref bin) = entry.bin {
            bin.clone()
        } else {
            // Try reading from the installed package.json.
            let pj_path = pkg_dir.join("package.json");
            let Ok(raw) = std::fs::read_to_string(&pj_path) else {
                continue;
            };
            let Ok(pj) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let Some(bin) = pj.get("bin").cloned() else {
                continue;
            };
            bin
        };

        // The default bin name for a string `bin`: the package's own name
        // without its scope (the lockfile `name` under an alias, else the
        // last segment of the key).
        let pkg_name: &str = entry.name.as_deref().unwrap_or(*key);

        let mut declared: Vec<(&str, &str)> = Vec::new();
        match &bin_field {
            serde_json::Value::String(s) => declared.push((pkg_name, s.as_str())),
            serde_json::Value::Object(map) => {
                for (name, path) in map {
                    if let Some(s) = path.as_str() {
                        declared.push((name.as_str(), s));
                    }
                }
            }
            _ => {}
        }
        let bin_dir = project_root.join(owner).join(".bin");
        for (name, target) in declared {
            // A command name is one file name inside .bin and its target one
            // file inside the package, whatever the manifest spells.
            match (safe_bin_name(name), safe_bin_target(&pkg_dir, target)) {
                (Some(name), Some(target)) => {
                    groups
                        .entry(bin_dir.clone())
                        .or_default()
                        .entry(name.to_string())
                        .or_insert(target);
                }
                _ => errors.push(Diagnostic::new(
                    "OAM-PKG0005",
                    Severity::Warning,
                    Origin::Install,
                    format!(
                        "{key}: bin entry '{name}' -> '{target}' is not usable; no shim created"
                    ),
                )),
            }
        }
    }

    for (bin_dir, bins) in &groups {
        if let Err(e) = std::fs::create_dir_all(bin_dir) {
            errors.push(Diagnostic::new(
                "OAM-PKG0005",
                Severity::Warning,
                Origin::Install,
                format!(
                    "could not create {}: {e} (bin shims there will not be created)",
                    bin_dir.display()
                ),
            ));
            continue;
        }

        // Canonicalize the .bin dir once: every shim would otherwise re-stat
        // it via pathdiff, costing 2N syscalls for N bins. If canonicalize
        // fails (e.g. the dir was created above but a perms/symlink race left
        // it unresolvable), we CANNOT safely call pathdiff with an
        // uncanonicalized base — it would produce a wrong relative path that
        // points the shim at garbage. Surface a Severity::Warning and skip
        // THIS directory's shims; the other `.bin` directories are still
        // linked. install_command in the CLI filters by severity, so a
        // Warning-only diagnostic set still exits 0. (Note: install()
        // classifies ANY non-empty errors list as Partial, but the CLI's
        // severity filter means a warning-only Partial still succeeds
        // end-to-end.)
        let bin_dir_canonical = match std::fs::canonicalize(bin_dir) {
            Ok(p) => p,
            Err(e) => {
                errors.push(Diagnostic::new(
                    "OAM-PKG0005",
                    Severity::Warning,
                    Origin::Install,
                    format!(
                        "could not canonicalize {}: {e} (bin shims there will not be created)",
                        bin_dir.display()
                    ),
                ));
                continue;
            }
        };

        for (name, target) in bins {
            if let Err(e) = create_bin_shim(bin_dir, &bin_dir_canonical, name, target) {
                // Non-fatal: warn and continue.
                errors.push(Diagnostic::new(
                    "OAM-PKG0005",
                    Severity::Warning,
                    Origin::Install,
                    format!("bin shim for {name} in {}: {e}", bin_dir.display()),
                ));
            }
        }
    }
}

/// The file name a `bin` key links as: its last path segment, as npm
/// normalizes it (`../../x` and `@scope/x` both name the command `x`). `None`
/// when nothing usable is left.
fn safe_bin_name(name: &str) -> Option<&str> {
    let base = name.rsplit(['/', '\\', ':']).next().unwrap_or(name);
    if matches!(base, "" | "." | "..") {
        None
    } else {
        Some(base)
    }
}

/// A `bin` target as a file inside `pkg_dir`. The value is read as a path
/// relative to the package root: `.` segments drop, `..` climbs no higher
/// than the root (npm's normalization), and a segment carrying a drive colon
/// is refused. `None` when the target names no file.
fn safe_bin_target(pkg_dir: &Path, target: &str) -> Option<PathBuf> {
    let mut parts: Vec<&str> = Vec::new();
    for segment in target.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s if s.contains(':') => return None,
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut out = pkg_dir.to_path_buf();
    out.extend(parts);
    Some(out)
}

fn create_bin_shim(
    bin_dir: &Path,
    bin_dir_canonical: &Path,
    name: &str,
    target: &Path,
) -> Result<(), String> {
    // Compute relative path from .bin to the target.
    let rel = pathdiff(target, bin_dir_canonical);

    #[cfg(windows)]
    {
        // Windows: create a .cmd shim. It starts the script with `node`
        // from PATH (documented in docs/node-divergences.md section 11);
        // which interpreter a shim should name is an open product choice.
        let cmd_path = bin_dir.join(format!("{name}.cmd"));
        let rel_str = rel.to_string_lossy().replace('/', "\\");
        let content = format!(
            "@ECHO off\r\n\
             GOTO start\r\n\
             :find_dp0\r\n\
             SET dp0=%~dp0\r\n\
             EXIT /b\r\n\
             :start\r\n\
             SETLOCAL\r\n\
             CALL :find_dp0\r\n\
             node \"%dp0%\\{rel_str}\" %*\r\n"
        );
        std::fs::write(&cmd_path, content)
            .map_err(|e| format!("write {}: {e}", cmd_path.display()))?;
    }

    #[cfg(not(windows))]
    {
        let link = bin_dir.join(name);
        // Remove stale link/file before creating a new one.
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&rel, &link)
            .map_err(|e| format!("symlink {} -> {}: {e}", link.display(), rel.display()))?;

        // Mark executable.
        use std::os::unix::fs::PermissionsExt;
        if target.is_file() {
            let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755));
        }
    }

    Ok(())
}

/// Simple relative-path computation from `base` to `target`.
///
/// `base_canonical` MUST be the result of `std::fs::canonicalize` (or an
/// equivalent absolute path); it is not re-canonicalized here so callers
/// can share one canonicalization across many calls. Mixing a canonicalized
/// `target` with an uncanonicalized `base` produces a wrong relative path —
/// callers that cannot guarantee canonicalization of the base must fail
/// loudly rather than silently generating garbage shim paths. See
/// `link_bins` for the canonicalize-failure handling.
///
/// `target` need not exist yet (a bin a postinstall generates is linked
/// before the script runs): the deepest ancestor of it that does exist is
/// canonicalized and the rest of the path appended, so both sides of the
/// comparison carry the same canonical prefix (`\\?\C:\...` on Windows,
/// resolved symlinks such as `/tmp` -> `/private/tmp` on macOS).
fn pathdiff(target: &Path, base_canonical: &Path) -> std::path::PathBuf {
    let t = canonicalize_existing_prefix(target);
    let b = base_canonical;

    let mut t_parts: Vec<_> = t.components().collect();
    let mut b_parts: Vec<_> = b.components().collect();

    // Drop common prefix.
    while !t_parts.is_empty() && !b_parts.is_empty() && t_parts[0] == b_parts[0] {
        t_parts.remove(0);
        b_parts.remove(0);
    }

    let mut result = std::path::PathBuf::new();
    for _ in &b_parts {
        result.push("..");
    }
    for part in &t_parts {
        result.push(part);
    }
    result
}

/// `path` canonicalized through its deepest existing ancestor, with the
/// components below that ancestor appended as written. Falls back to
/// `std::path::absolute` (then the raw path) only when no ancestor
/// canonicalizes at all.
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(mut canonical) = std::fs::canonicalize(cur) {
            canonical.extend(tail.iter().rev());
            return canonical;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name);
                cur = parent;
            }
            _ => break,
        }
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

// ── Helpers ─────────────────────────────────────────────────────────────

/// Lifecycle scripts recorded for a trusted package, to run after the tree and
/// bin shims are in place. `scripts` is `(phase, command)` pairs in npm
/// execution order: preinstall, install, postinstall.
struct PendingScripts {
    pkg_dir: PathBuf,
    pkg_name: String,
    scripts: Vec<(&'static str, String)>,
    /// `node_modules/.oam/scripts-ran/<sanitized-lockfile-key>` -- written
    /// AFTER every phase for this package succeeds, so a later warm install
    /// skips re-running (npm run-once semantics).
    marker_path: PathBuf,
    /// Reachable only through optional dependencies: a failed phase is a
    /// WARNING, not an error, and does not fail the command -- npm runs an
    /// optional dependency's scripts best-effort exactly as it installs its
    /// tarball best-effort. Without this the two halves disagree: a failed
    /// optional FETCH is tolerated (above) while a failed optional SCRIPT was
    /// not, so `fsevents`-style packages failed their own install on a
    /// platform the script does not support.
    is_optional: bool,
}

/// Path of the per-package "scripts already ran" stamp under
/// `node_modules/.oam/scripts-ran/`. The package's lockfile key keys the
/// marker, relative to the project's node_modules as the precompile cache
/// key is: `node_modules/esbuild` stamps `esbuild`, and a nested copy
/// `node_modules/vite/node_modules/esbuild` stamps
/// `vite+node_modules+esbuild`, so two copies of one package never share a
/// stamp. Every `/` becomes `+` so the marker is a single flat file (no
/// nested dirs, no `@scope`-dir-vs-file collision); npm refuses `+` in a
/// package name (it is not URL-safe), so the flattened names stay distinct.
fn script_marker_path(scripts_ran_dir: &Path, key: &str) -> PathBuf {
    let rel = key.strip_prefix("node_modules/").unwrap_or(key);
    scripts_ran_dir.join(rel.replace('/', "+"))
}

/// After a package is extracted, inspect its `package.json` for lifecycle
/// scripts. Returns `Some(PendingScripts)` ONLY when the package is in the
/// trust list and has at least one lifecycle script (the caller runs them in a
/// later pass). An untrusted package with scripts emits an `OAM-PKG0007`
/// warning and returns `None` -- scripts run only after explicit
/// `oam trust add <pkg>`. No scripts, or unreadable package.json, returns
/// `None` quietly.
///
/// Trust names a PACKAGE, not a directory. `key` is the lockfile key the
/// package is installed under (it keys the run-once marker); `declared_name`
/// is the package the lockfile says is there -- its `name` under an alias,
/// else the directory name -- and is what the trust list is asked about.
/// Scripts are only ever enqueued when the identities agree: the extracted
/// manifest's own `name` is `declared_name`, and a registry `resolved` URL
/// carries that same name. Otherwise an `OAM-PKG0007` warning says so and the
/// scripts are skipped whatever the trust list holds.
#[allow(clippy::too_many_arguments)]
fn check_lifecycle_scripts(
    dest: &Path,
    key: &str,
    declared_name: &str,
    resolved: Option<&str>,
    scripts_ran_dir: &Path,
    trust: &crate::trust::TrustConfig,
    is_optional: bool,
    strict_scripts: bool,
    errors: &mut Vec<Diagnostic>,
) -> Option<PendingScripts> {
    let content = std::fs::read_to_string(dest.join("package.json")).ok()?;
    let json = serde_json::from_str::<serde_json::Value>(&content).ok()?;
    let scripts = json.get("scripts").and_then(|s| s.as_object())?;

    // npm execution order: preinstall -> install -> postinstall.
    const PHASES: [&str; 3] = ["preinstall", "install", "postinstall"];
    let present: Vec<(&'static str, String)> = PHASES
        .iter()
        .filter_map(|phase| {
            scripts
                .get(*phase)
                .and_then(|v| v.as_str())
                .map(|cmd| (*phase, cmd.to_string()))
        })
        .collect();

    if present.is_empty() {
        return None;
    }

    let version = json.get("version").and_then(|v| v.as_str()).unwrap_or("?");
    let script_list = present
        .iter()
        .map(|(p, _)| *p)
        .collect::<Vec<_>>()
        .join(", ");

    let manifest_name = json.get("name").and_then(|v| v.as_str());
    let url_agrees = match resolved {
        Some(url) => resolved_url_names(url, declared_name),
        None => true,
    };
    if manifest_name != Some(declared_name) || !url_agrees {
        errors.push(Diagnostic::new(
            "OAM-PKG0007",
            pkg0007_severity(strict_scripts),
            Origin::Install,
            format!(
                "{declared_name}@{version} has lifecycle script(s) ({script_list}) -- skipped: the package in {} names itself '{}' and does not match the name and registry path the lockfile gives it, so no trust entry applies{}",
                dest.display(),
                manifest_name.unwrap_or("?"),
                pkg0007_strict_note(strict_scripts)
            ),
        ));
        return None;
    }

    if !trust.is_trusted(declared_name) {
        errors.push(Diagnostic::new(
            "OAM-PKG0007",
            pkg0007_severity(strict_scripts),
            Origin::Install,
            format!(
                "{declared_name}@{version} has lifecycle script(s) ({script_list}) -- skipped; run 'oam trust add {declared_name}' to allow, or allow it for one install with --allow-scripts={declared_name}{}",
                pkg0007_strict_note(strict_scripts)
            ),
        ));
        return None;
    }

    Some(PendingScripts {
        pkg_dir: dest.to_path_buf(),
        pkg_name: declared_name.to_string(),
        scripts: present,
        marker_path: script_marker_path(scripts_ran_dir, key),
        is_optional,
    })
}

/// Whether a `resolved` URL is consistent with the package being `name`. A
/// registry tarball URL is `<registry>/<name>/-/<file>.tgz` (the scope
/// separator sometimes percent-encoded), so when the `/-/` marker is present
/// the path before it must end in `/<name>`. A URL without the marker (a
/// plain tarball host) carries no name to compare and is accepted.
fn resolved_url_names(url: &str, name: &str) -> bool {
    let Some((before, _)) = url.split_once("/-/") else {
        return true;
    };
    let before = before.to_ascii_lowercase().replace("%2f", "/");
    before.ends_with(&format!("/{}", name.to_ascii_lowercase()))
}

/// Run the lifecycle scripts collected from trusted packages, after the full
/// tree and bin shims exist. Each script runs via the platform shell with
/// cwd = the package dir and the `node_modules/.bin` directories from that
/// directory up to the filesystem root prepended to PATH (nearest first, as
/// npm does; see [`script_bin_dirs`]). A failed
/// script is surfaced as an `OAM-PKG0009` error (the install becomes Partial)
/// and skips that package's remaining phases (a failed `preinstall` means no
/// `install` or `postinstall`, as in npm); execution continues with the next
/// package so one bad script doesn't strand the rest. `OAM_IGNORE_SCRIPTS`
/// (1/true/on/yes) is a global kill-switch that skips ALL execution
/// regardless of trust -- like `npm --ignore-scripts`, for CI / hardened
/// environments.
fn run_lifecycle_scripts(
    pending: &[PendingScripts],
    strict_scripts: bool,
    errors: &mut Vec<Diagnostic>,
) {
    if pending.is_empty() {
        return;
    }
    if scripts_globally_ignored() {
        for pkg in pending {
            errors.push(Diagnostic::new(
                "OAM-PKG0007",
                pkg0007_severity(strict_scripts),
                Origin::Install,
                format!(
                    "{}: lifecycle scripts skipped (OAM_IGNORE_SCRIPTS set){}",
                    pkg.pkg_name,
                    pkg0007_strict_note(strict_scripts)
                ),
            ));
        }
        return;
    }

    for pkg in pending {
        // npm's PATH rule: the `node_modules/.bin` of the script's own
        // directory, then of each ancestor up to the filesystem root, nearest
        // first -- so a nested package finds its nested deps' bins BEFORE
        // the root ones of the same name.
        let bin_dirs = script_bin_dirs(&pkg.pkg_dir);
        let mut all_ok = true;
        for (phase, cmd) in &pkg.scripts {
            if let Err(e) = run_one_script(cmd, phase, &pkg.pkg_dir, &bin_dirs) {
                all_ok = false;
                // An optional dependency's script is best-effort, like its
                // tarball fetch: npm installs it if it can and carries on if
                // it cannot, so a failure is a WARNING and the command still
                // succeeds. A required package's failure is an ERROR.
                errors.push(Diagnostic::new(
                    "OAM-PKG0009",
                    if pkg.is_optional {
                        Severity::Warning
                    } else {
                        Severity::Error
                    },
                    Origin::Install,
                    format!(
                        "{}: {phase} script failed: {e}{}",
                        pkg.pkg_name,
                        if pkg.is_optional {
                            " (the package is optional, so the install continues)"
                        } else {
                            ""
                        }
                    ),
                ));
                // As npm does, a failed phase ends this package's lifecycle:
                // a later phase would run against a half-prepared package.
                break;
            }
        }
        // Stamp the run-once marker only when EVERY phase succeeded. A failed
        // phase leaves no marker, so the next install re-attempts the scripts
        // (matching the partial-install retry semantics elsewhere in install()).
        // Marker-write failure is non-fatal: worst case a future warm install
        // re-runs an idempotent script -- better than poisoning the install.
        if all_ok {
            if let Some(parent) = pkg.marker_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&pkg.marker_path, b"");
        }
    }
}

/// The severity of a "lifecycle scripts were skipped" diagnostic
/// (`OAM-PKG0007`): a warning normally, an error under `--strict-scripts` /
/// `OAM_STRICT_SCRIPTS=1` so the caller fails the install.
fn pkg0007_severity(strict_scripts: bool) -> Severity {
    if strict_scripts {
        Severity::Error
    } else {
        Severity::Warning
    }
}

/// What a strict-mode skip appends to its message, so the diagnostic itself
/// says why it is an error; empty when strict mode is off.
fn pkg0007_strict_note(strict_scripts: bool) -> &'static str {
    if strict_scripts {
        crate::trust::STRICT_SCRIPTS_NOTE
    } else {
        ""
    }
}

/// Whether `OAM_IGNORE_SCRIPTS` requests skipping all lifecycle execution.
fn scripts_globally_ignored() -> bool {
    matches!(
        std::env::var("OAM_IGNORE_SCRIPTS").as_deref(),
        Ok("1") | Ok("true") | Ok("on") | Ok("yes")
    )
}

/// Whether `OAM_STRICT_SCRIPTS` requests strict mode: every skipped lifecycle
/// script (`OAM-PKG0007`) is an error instead of a warning. Same values as
/// `OAM_IGNORE_SCRIPTS`.
fn strict_scripts_env() -> bool {
    matches!(
        std::env::var("OAM_STRICT_SCRIPTS").as_deref(),
        Ok("1") | Ok("true") | Ok("on") | Ok("yes")
    )
}

/// The `node_modules/.bin` directories on a lifecycle script's PATH, npm's
/// rule (`run-script/lib/set-path.js`): `<dir>/node_modules/.bin` for
/// `pkg_dir` and every ancestor up to the filesystem root, nearest first.
/// Only directories that exist are included, and a directory is listed once
/// (the first, nearest occurrence wins). The walk does not stop at the
/// project root -- npm keeps going above it, so an outer
/// `node_modules/.bin` lands on a script's PATH there too.
fn script_bin_dirs(pkg_dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut cur = Some(pkg_dir);
    while let Some(dir) = cur {
        let bin = dir.join("node_modules").join(".bin");
        if bin.is_dir() && !dirs.contains(&bin) {
            dirs.push(bin);
        }
        cur = dir.parent();
    }
    dirs
}

/// Run a single lifecycle script via the platform shell (`sh -c` /
/// `cmd /d /s /c`), with `bin_dirs` (the package's own `node_modules/.bin`
/// chain, nearest first) prepended to PATH and `npm_lifecycle_event` set.
fn run_one_script(
    cmd: &str,
    phase: &str,
    pkg_dir: &Path,
    bin_dirs: &[PathBuf],
) -> Result<(), String> {
    // Prepend the node_modules/.bin directories to PATH so scripts can call
    // installed bins, nearest first.
    let mut paths: Vec<PathBuf> = bin_dirs.to_vec();
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let new_path = std::env::join_paths(paths).map_err(|e| format!("PATH join: {e}"))?;

    // Windows: the script goes to cmd.exe VERBATIM, wrapped in one pair of
    // quotes that `/s` strips -- what npm and node's `shell: true` do. A
    // plain `.arg(cmd)` would apply the C-runtime quoting rules (an inner `"`
    // becomes `\"`), which cmd.exe does not undo, so a script such as
    // `node -e "require('./x')"` reached its program mangled.
    #[cfg(windows)]
    let (sh, mut command) = {
        use std::os::windows::process::CommandExt;
        let mut command = std::process::Command::new("cmd");
        command.raw_arg("/d /s /c").raw_arg(format!("\"{cmd}\""));
        ("cmd", command)
    };
    #[cfg(not(windows))]
    let (sh, mut command) = {
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(cmd);
        ("sh", command)
    };

    let status = command
        .current_dir(pkg_dir)
        .env("PATH", new_path)
        .env("npm_lifecycle_event", phase)
        .status()
        .map_err(|e| format!("spawn {sh}: {e}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(format!("exit code {:?}", status.code()))
    }
}

fn diag(code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(code, Severity::Error, Origin::Install, message)
}

/// Normalize a path by collapsing `.` and `..` segments lexically.
///
/// Used by `extract_tarball` to defend against `..`-based path-traversal
/// in tarball entries. The tar crate's `set_path` already rejects `..` in
/// paths the BUILD side constructs, but a tarball arriving over the wire
/// is parsed via raw bytes (see `extract_tarball_rejects_path_traversal`)
/// so a malicious or buggy archive can still carry `..` segments. We
/// can't trust `Path::join` + lexical `starts_with` to catch them, so we
/// clean the target before the prefix check.
fn path_clean(p: &Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lockfile_v3_basic() {
        let json = r#"{
            "name": "my-project",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "my-project",
                    "version": "1.0.0",
                    "dependencies": {
                        "is-odd": "^3.0.1"
                    }
                },
                "node_modules/is-number": {
                    "version": "6.0.0",
                    "resolved": "https://registry.npmjs.org/is-number/-/is-number-6.0.0.tgz",
                    "integrity": "sha512-Wu1VFo7tl8SNiW2ByqDneXDwJEALjUfOWVslXtKlmXtIikSmEGKRaxDZbiGiBa1v+6A/sLqnJfbQ7Od0dVqGA=="
                },
                "node_modules/is-odd": {
                    "version": "3.0.1",
                    "resolved": "https://registry.npmjs.org/is-odd/-/is-odd-3.0.1.tgz",
                    "integrity": "sha512-CQpnWPrb2wBsXiNHj/HjMhOpD0RGmr5DzTkj0gMzBKB3yLfiliSMiGnCBEKslFqiPQbOlyQQRkSJUS7bV0Nw==",
                    "dependencies": {
                        "is-number": "^6.0.0"
                    }
                }
            }
        }"#;
        let lockfile: Lockfile = serde_json::from_str(json).unwrap();
        assert_eq!(lockfile.lockfile_version, 3);
        assert_eq!(lockfile.packages.len(), 3);
        assert!(lockfile.packages.contains_key(""));
        assert!(lockfile.packages.contains_key("node_modules/is-odd"));

        let is_odd = &lockfile.packages["node_modules/is-odd"];
        assert_eq!(is_odd.version.as_deref(), Some("3.0.1"));
        assert!(is_odd.resolved.as_ref().unwrap().contains("is-odd"));
        assert!(is_odd.integrity.as_ref().unwrap().starts_with("sha512-"));
    }

    #[test]
    fn verify_integrity_sha512() {
        // "hello" hashed with sha512, base64-encoded.
        use sha2::{Digest, Sha512};
        let data = b"hello";
        let hash = Sha512::digest(data);
        let b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash.as_slice());
        let sri = format!("sha512-{b64}");
        assert!(verify_integrity(data, &sri).is_ok());

        // Tampered data should fail.
        assert!(verify_integrity(b"world", &sri).is_err());
    }

    #[test]
    fn verify_integrity_sha1() {
        use sha1::Digest;
        let data = b"hello";
        let hash = sha1::Sha1::digest(data);
        let b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash.as_slice());
        let sri = format!("sha1-{b64}");
        assert!(verify_integrity(data, &sri).is_ok());
        assert!(verify_integrity(b"world", &sri).is_err());
    }

    #[test]
    fn verify_integrity_invalid_format() {
        assert!(verify_integrity(b"data", "noseparator").is_err());
        assert!(verify_integrity(b"data", "md5-abc").is_err());
    }

    // A missing lockfile is OAM-PKG0019 since #525 (see
    // `install_frozen_without_a_lockfile_is_refused`); OAM-PKG0001 is now
    // only reachable through a lockfile that exists but cannot be parsed.
    #[test]
    fn install_unparseable_lockfile_returns_pkg0001() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-install-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("package-lock.json"), "{ not json").unwrap();
        let result = install(&tmp, true, false);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert_eq!(errors[0].code, "OAM-PKG0001");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn install_empty_deps_succeeds() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-install-test-empty-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let lockfile = r#"{
            "name": "empty-project",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "empty-project",
                    "version": "1.0.0"
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        let result = install(&tmp, true, false);
        match result {
            Ok(InstallOutcome::Complete(summary)) => {
                assert_eq!(summary.packages_installed, 0);
            }
            other => panic!("expected Ok(Complete(_)) with 0 packages; got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // This test makes a real HTTPS call to registry.npmjs.org to exercise
    // the Partial outcome with a package that 404s. It is marked #[ignore]
    // so the default `cargo test` run stays offline and deterministic; run
    // it explicitly with `cargo test -p oam_loader -- --ignored` when
    // network access is available.
    #[test]
    #[ignore = "requires network; run with `cargo test -p oam_loader -- --ignored`"]
    fn install_partial_returns_partial_outcome() {
        // One entry whose `resolved` URL 404s, so the install pass ran but
        // produced zero successful packages. The function must surface this
        // as Ok(Partial { installed: 0, .. }) rather than collapsing it
        // into Err.
        let tmp = std::env::temp_dir().join(format!(
            "oam-install-test-partial-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let lockfile = r#"{
            "name": "partial-project",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "partial-project",
                    "version": "1.0.0"
                },
                "node_modules/does-not-exist": {
                    "version": "1.0.0",
                    "resolved": "https://registry.npmjs.org/does-not-exist/-/does-not-exist-1.0.0.tgz",
                    "integrity": "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        let result = install(&tmp, true, false);
        match result {
            Ok(InstallOutcome::Partial {
                installed, errors, ..
            }) => {
                assert_eq!(installed, 0);
                assert_eq!(errors[0].code, "OAM-PKG0004");
            }
            other => panic!("expected Ok(Partial {{ installed: 0, .. }}); got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // The installer's GET, against a one-connection loopback server: since
    // #173 it sends no `accept-encoding` (reqwest adds the header only with
    // its "gzip" / "deflate" features, which are gone), and a response that
    // carries `content-encoding: gzip` anyway is handed over STILL ENCODED --
    // verify_integrity then fails with a hash mismatch instead of the body
    // being silently decoded. The registries oam resolves against serve
    // tarballs identity-encoded whatever the offer (registry.npmjs.org,
    // registry.yarnpkg.com, npmmirror's CDN -- measured for #173), so this
    // pins the loud-failure path for a mirror or proxy that encodes
    // unasked, not the common path.
    #[test]
    fn tarball_download_sends_no_accept_encoding_and_passes_an_encoded_body_through() {
        use std::io::{Read, Write};

        let payload = b"the bytes the registry published".to_vec();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&payload).unwrap();
        let encoded = gz.finish().unwrap();
        let expect = encoded.clone();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if conn.read(&mut byte).unwrap() == 0 {
                    break;
                }
                head.push(byte[0]);
            }
            write!(
                conn,
                "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\n\
                 content-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                encoded.len()
            )
            .unwrap();
            conn.write_all(&encoded).unwrap();
            String::from_utf8_lossy(&head).to_ascii_lowercase()
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let url = format!("http://127.0.0.1:{port}/pkg/-/pkg-1.0.0.tgz");
        let got = download_with_retry(&rt, &client, &url, 0).unwrap();
        let head = server.join().unwrap();
        assert!(!head.contains("accept-encoding"), "{head}");
        assert_eq!(got, expect);
    }

    #[test]
    fn lockfile_version_2_rejected() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-install-test-v2-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let lockfile = r#"{
            "name": "old-project",
            "version": "1.0.0",
            "lockfileVersion": 2,
            "packages": {}
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        let result = install(&tmp, true, false);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert_eq!(errors[0].code, "OAM-PKG0002");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn extract_tarball_strips_package_prefix() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        // Build a minimal gzipped tarball with a package/ prefix.
        let mut builder = tar::Builder::new(Vec::new());
        let content = b"{\"name\":\"test\",\"version\":\"1.0.0\"}";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_path("package/package.json").unwrap();
        header.set_cksum();
        builder.append(&header, &content[..]).unwrap();
        let tar_data = builder.into_inner().unwrap();

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_data).unwrap();
        let gz_data = gz.finish().unwrap();

        let tmp = std::env::temp_dir().join(format!(
            "oam-extract-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        extract_tarball(&gz_data, &tmp).unwrap();

        // The package.json should be at tmp/package.json, NOT tmp/package/package.json.
        assert!(tmp.join("package.json").is_file());
        let read_back = std::fs::read_to_string(tmp.join("package.json")).unwrap();
        assert!(read_back.contains("\"name\":\"test\""));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // #18: path-traversal entries must be rejected with an error that names
    // the failure mode, so a malicious or buggy tarball cannot write files
    // outside the destination directory.
    //
    // NOTE on coverage: this test exercises the ABSOLUTE-path case, where
    // `Path::join` replaces the base so the prefix check fails outright.
    // The `..` case is covered separately by
    // `extract_tarball_rejects_dotdot_path_traversal` (`extract_into` refuses
    // any entry path with a `..`, root or prefix component), and an entry
    // reached through a symlink the tarball itself created by
    // `extract_tarball_refuses_an_entry_reached_through_a_symlink`.
    #[test]
    fn extract_tarball_rejects_path_traversal() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        // The `tar` crate's `Header::set_path` rejects `..` and absolute
        // paths, so we build the tar header by hand. Layout: 512-byte header
        // (path in the first 100 bytes, null-terminated), then the entry
        // data, then 512-byte-aligned zero blocks to end-of-archive.
        //
        // We use an absolute path (`/etc/passwd`) which the `tar` crate
        // would refuse via `set_path`; the hand-rolled header stores it
        // raw, and `Path::join` with an absolute path replaces the base,
        // so `target.starts_with(dest)` is false -- the safety check
        // trips.
        let path = b"/etc/passwd\0";
        let mut header = [0u8; 512];
        header[..path.len()].copy_from_slice(path);
        // Mode (octal, ASCII) at offset 100, length 8, null-terminated.
        let mode = b"0000644\0";
        header[100..108].copy_from_slice(mode);
        // Size (octal, ASCII) at offset 124, length 12, null-terminated.
        let size = b"00000000004\0";
        header[124..136].copy_from_slice(size);
        // Magic "ustar\0" (POSIX) at offset 257, length 8.
        header[257..265].copy_from_slice(b"ustar\x0000");
        // Version "00" at offset 265, length 2.
        header[265..267].copy_from_slice(b"00");
        // Type flag at offset 156: '0' = regular file.
        header[156] = b'0';
        // Compute the header checksum (sum of all bytes treating the chksum
        // field itself as eight spaces).
        let chksum_field = &mut header[148..156];
        for b in chksum_field.iter_mut() {
            *b = b' ';
        }
        let sum: u32 = header.iter().map(|b| *b as u32).sum();
        let chksum = format!("{:06o}\0 ", sum);
        header[148..156].copy_from_slice(chksum.as_bytes());

        let content = b"root";
        // Pad content to 512 bytes.
        let mut data = [0u8; 512];
        data[..content.len()].copy_from_slice(content);

        // Two 512-byte zero blocks mark end-of-archive.
        let mut tar_bytes = Vec::new();
        tar_bytes.extend_from_slice(&header);
        tar_bytes.extend_from_slice(&data);
        tar_bytes.extend_from_slice(&[0u8; 1024]);

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_bytes).unwrap();
        let gz_data = gz.finish().unwrap();

        let tmp = std::env::temp_dir().join(format!(
            "oam-extract-traversal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let result = extract_tarball(&gz_data, &tmp);
        assert!(result.is_err(), "expected path-traversal rejection");
        let err = result.unwrap_err();
        assert!(
            err.contains("path traversal") || err.contains("escapes"),
            "error should mention path traversal or escapes; got: {err}"
        );

        // The escape file must NOT exist at the absolute path or inside dest.
        assert!(!tmp.join("etc/passwd").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // Closes the `..`-segment gap that the lexical `starts_with` check
    // missed: an entry `package/../../escape.txt` joined to a non-root
    // `dest` lexically starts with `dest` but resolves outside it.
    // `extract_into` refuses any entry path with a `..` component before it
    // joins anything, and the error is a hard failure, not a skipped entry.
    #[test]
    fn extract_tarball_rejects_dotdot_path_traversal() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        // Hand-build the tar header as a raw 512-byte buffer (the same
        // pattern the existing path-traversal test uses). Path bytes
        // are the leading-NUL-terminated string stored at offset 0.
        let path_bytes = b"package/../../escape.txt\0";
        let mut header = [0u8; 512];
        let plen = path_bytes.len().min(100);
        header[..plen].copy_from_slice(&path_bytes[..plen]);
        // Size field at offset 124, octal ASCII, NUL-terminated.
        let size = format!("{:011o}\0", 5);
        header[124..136].copy_from_slice(size.as_bytes());
        // Magic "ustar\0" at offset 257, length 8.
        header[257..265].copy_from_slice(b"ustar\x0000");
        // Version "00" at offset 265, length 2.
        header[265..267].copy_from_slice(b"00");
        // Type flag at offset 156: '0' = regular file.
        header[156] = b'0';
        // Compute the header checksum (sum of all bytes treating the chksum
        // field itself as eight spaces).
        let chksum_field = &mut header[148..156];
        for b in chksum_field.iter_mut() {
            *b = b' ';
        }
        let sum: u32 = header.iter().map(|b| *b as u32).sum();
        let chksum = format!("{:06o}\0 ", sum);
        header[148..156].copy_from_slice(chksum.as_bytes());

        let content = b"hello";
        let mut data = [0u8; 512];
        data[..content.len()].copy_from_slice(content);

        let mut tar_bytes = Vec::new();
        tar_bytes.extend_from_slice(&header);
        tar_bytes.extend_from_slice(&data);
        tar_bytes.extend_from_slice(&[0u8; 1024]);

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_bytes).unwrap();
        let gz_data = gz.finish().unwrap();

        // Non-root dest matters: if dest is `/`, `..` segments stay
        // inside it. The dest sits two levels inside this test's own
        // directory, so the place the entry would land if it escaped
        // (`package/` stripped, then `../..` from dest) is a path this test
        // owns and can check without touching anything outside it.
        let root = fresh_dir("extract-dotdot");
        let tmp = root.join("a").join("b");
        std::fs::create_dir_all(&tmp).unwrap();

        let result = extract_tarball(&gz_data, &tmp);
        assert!(result.is_err(), "expected .. traversal rejection");
        let err = result.unwrap_err();
        assert!(
            err.contains("path traversal") || err.contains("escapes"),
            "error should mention path traversal or escapes; got: {err}"
        );

        // Nothing was written outside dest: not where `../..` from dest
        // lands (`root/escape.txt`), not one level up, and not inside it.
        for p in [
            root.join("escape.txt"),
            root.join("a").join("escape.txt"),
            tmp.join("escape.txt"),
        ] {
            assert!(!p.exists(), "escape file written to {}", p.display());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // A3: a within-package symlink entry is created on Unix (no longer dropped)
    // and skipped on platforms where symlinks need a privilege (Windows).
    #[test]
    fn extract_tarball_creates_within_package_symlink() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut builder = tar::Builder::new(Vec::new());

        let content = b"ok";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_path("package/real.txt").unwrap();
        header.set_cksum();
        builder.append(&header, &content[..]).unwrap();

        let mut link_header = tar::Header::new_gnu();
        link_header.set_entry_type(tar::EntryType::Symlink);
        link_header.set_size(0);
        link_header.set_path("package/link.txt").unwrap();
        link_header.set_link_name("real.txt").unwrap();
        link_header.set_cksum();
        builder.append(&link_header, std::io::empty()).unwrap();

        let tar_data = builder.into_inner().unwrap();

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_data).unwrap();
        let gz_data = gz.finish().unwrap();

        let tmp = std::env::temp_dir().join(format!(
            "oam-extract-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let result = extract_tarball(&gz_data, &tmp);
        assert!(
            result.is_ok(),
            "symlink extract should succeed; got {result:?}"
        );
        assert!(tmp.join("real.txt").is_file());

        #[cfg(unix)]
        {
            let link = tmp.join("link.txt");
            assert!(
                std::fs::symlink_metadata(&link)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false),
                "link.txt should be a symlink on unix"
            );
            // The link resolves to real.txt's contents.
            assert_eq!(std::fs::read_to_string(&link).unwrap(), "ok");
        }
        #[cfg(not(unix))]
        {
            // Skipped on platforms without unprivileged symlinks.
            assert!(!tmp.join("link.txt").exists());
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A4: a TRUSTED package with a lifecycle script yields PendingScripts (to
    // run later) and emits no warning; an UNTRUSTED one warns + returns None.
    #[test]
    fn check_lifecycle_scripts_trusted_vs_untrusted() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-a4-check-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pkg = tmp.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"p","version":"1.0.0","scripts":{"postinstall":"echo hi","build":"tsc"}}"#,
        )
        .unwrap();

        let scripts_ran_dir = tmp.join("node_modules").join(".oam").join("scripts-ran");

        // Untrusted: warns, returns None.
        let empty = crate::trust::TrustConfig::default();
        let mut errors = Vec::new();
        assert!(
            check_lifecycle_scripts(
                &pkg,
                "p",
                "p",
                None,
                &scripts_ran_dir,
                &empty,
                false,
                false,
                &mut errors
            )
            .is_none()
        );
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, "OAM-PKG0007");

        // Trusted: returns the lifecycle scripts only (not "build"), no warning.
        let mut trusted = crate::trust::TrustConfig::default();
        trusted.add("p");
        let mut errors2 = Vec::new();
        let pending = check_lifecycle_scripts(
            &pkg,
            "p",
            "p",
            None,
            &scripts_ran_dir,
            &trusted,
            false,
            false,
            &mut errors2,
        )
        .expect("trusted pkg with scripts yields pending");
        assert!(errors2.is_empty(), "trusted: no warning; got {errors2:?}");
        assert_eq!(
            pending.scripts.len(),
            1,
            "only lifecycle scripts, not build"
        );
        assert_eq!(pending.scripts[0].0, "postinstall");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A4: run_lifecycle_scripts actually executes a trusted package's script
    // (here a postinstall that writes a marker file in the package dir).
    #[test]
    fn run_lifecycle_scripts_executes_trusted() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-a4-run-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let nm = tmp.join("node_modules");
        let pkg_dir = nm.join("trusted-pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();

        // `echo ... > marker.txt` works under both `sh -c` and `cmd /C`.
        let scripts_ran_dir = nm.join(".oam").join("scripts-ran");
        let stamp = script_marker_path(&scripts_ran_dir, "trusted-pkg");
        let pending = vec![PendingScripts {
            pkg_dir: pkg_dir.clone(),
            pkg_name: "trusted-pkg".to_string(),
            scripts: vec![("postinstall", "echo done > marker.txt".to_string())],
            marker_path: stamp.clone(),
            is_optional: false,
        }];
        let mut errors = Vec::new();
        run_lifecycle_scripts(&pending, false, &mut errors);

        assert!(errors.is_empty(), "script should succeed; got {errors:?}");
        assert!(
            pkg_dir.join("marker.txt").is_file(),
            "postinstall should have created the marker"
        );
        // The run-once stamp must be written after a successful run, so a later
        // warm install skips re-running the script.
        assert!(
            stamp.is_file(),
            "scripts-ran stamp should exist after a successful run"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A3 guard: a symlink whose target escapes the package is skipped (not
    // created, not a hard error) -- covers both malicious `../../etc/passwd`
    // links and unsupported cross-package links.
    #[test]
    fn extract_tarball_skips_escaping_symlink_target() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut builder = tar::Builder::new(Vec::new());

        // A regular file so the archive is non-empty.
        let content = b"ok";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_path("package/real.txt").unwrap();
        header.set_cksum();
        builder.append(&header, &content[..]).unwrap();

        // A symlink pointing well outside the package.
        let mut link_header = tar::Header::new_gnu();
        link_header.set_entry_type(tar::EntryType::Symlink);
        link_header.set_size(0);
        link_header.set_path("package/escape").unwrap();
        link_header.set_link_name("../../../../etc/passwd").unwrap();
        link_header.set_cksum();
        builder.append(&link_header, std::io::empty()).unwrap();

        let tar_data = builder.into_inner().unwrap();
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_data).unwrap();
        let gz_data = gz.finish().unwrap();

        let tmp = std::env::temp_dir().join(format!(
            "oam-extract-symlink-escape-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Escaping target is skipped, not an error; extraction still succeeds.
        let result = extract_tarball(&gz_data, &tmp);
        assert!(
            result.is_ok(),
            "escaping symlink should be skipped; got {result:?}"
        );
        assert!(tmp.join("real.txt").is_file());
        assert!(
            std::fs::symlink_metadata(tmp.join("escape")).is_err(),
            "escaping symlink must not be created"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // #21: link_bins should create shims for every entry in an object-form
    // `bin` field (TypeScript-style). Driving link_bins directly avoids the
    // fetch/extract network path and lets the test stay offline.
    #[test]
    fn link_bins_object_form_creates_shims() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-linkbins-object-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Fake "installed" package: node_modules/typescript/ with the bin
        // scripts the shim should point at.
        let pkg_dir = tmp.join("node_modules/typescript");
        std::fs::create_dir_all(pkg_dir.join("bin")).unwrap();
        std::fs::write(pkg_dir.join("bin/tsc"), "#!/bin/sh\necho tsc\n").unwrap();
        std::fs::write(pkg_dir.join("bin/tsserver"), "#!/bin/sh\necho tsserver\n").unwrap();

        // Lockfile entry carries the bin object directly (npm v3 mirrors it).
        let entry = LockfileEntry {
            version: Some("5.4.5".into()),
            resolved: Some("https://example.invalid/typescript-5.4.5.tgz".into()),
            integrity: None,
            bin: Some(serde_json::json!({
                "tsc": "./bin/tsc",
                "tsserver": "./bin/tsserver"
            })),
            ..Default::default()
        };
        let packages: Vec<(&str, &LockfileEntry)> = vec![(
            "node_modules/typescript",
            // SAFETY: `entry` is local; nothing in the test outlives it.
            &entry,
        )];

        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&tmp.join("node_modules"), &packages, &mut errors);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");

        let bin_dir = tmp.join("node_modules/.bin");
        #[cfg(windows)]
        {
            assert!(bin_dir.join("tsc.cmd").is_file());
            assert!(bin_dir.join("tsserver.cmd").is_file());
        }
        #[cfg(not(windows))]
        {
            assert!(
                std::fs::symlink_metadata(bin_dir.join("tsc"))
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false),
                "tsc should be a symlink"
            );
            assert!(
                std::fs::symlink_metadata(bin_dir.join("tsserver"))
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false),
                "tsserver should be a symlink"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // #22: a legacy array-form `bin` field must be silently dropped (the
    // `_ => {}` arm in link_bins). No shim files should be created.
    #[test]
    fn link_bins_array_form_silently_dropped() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-linkbins-array-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // The package itself is irrelevant for the array path (link_bins
        // short-circuits on `_ => {}`), but a pkg.json with a string bin
        // would push entries even if `entry.bin` is the array — entry.bin
        // is read first. So we use the entry.bin = array path.
        let pkg_dir = tmp.join("node_modules/legacy-pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"legacy-pkg","version":"1.0.0","bin":["cmd1","cmd2"]}"#,
        )
        .unwrap();

        let entry = LockfileEntry {
            version: Some("1.0.0".into()),
            resolved: Some("https://example.invalid/legacy-pkg-1.0.0.tgz".into()),
            integrity: None,
            bin: Some(serde_json::json!(["cmd1", "cmd2"])),
            ..Default::default()
        };
        let packages: Vec<(&str, &LockfileEntry)> = vec![("node_modules/legacy-pkg", &entry)];

        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&tmp.join("node_modules"), &packages, &mut errors);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");

        // The .bin directory should not even have been created (bins was
        // empty after the array arm), and no shim files exist.
        let bin_dir = tmp.join("node_modules/.bin");
        assert!(!bin_dir.exists(), ".bin dir should not have been created");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A non-frozen install with NO lockfile fails with a message that names
    // the flag, so a caller that skipped `make_lockfile_current` sees why
    // rather than an ENOENT from deep inside the reify path.
    //
    // This used to assert OAM-PKG0006 ("only --frozen-lockfile mode is
    // supported"), which was the pre-resolver contract: `install` refused
    // non-frozen outright. Now that `oam install` resolves in `oam_cli` before
    // calling here, both modes reify, and the only thing left for this
    // function to refuse is a missing lockfile.
    #[test]
    fn install_non_frozen_without_a_lockfile_names_the_flag() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-install-test-nonfrozen-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        // No package-lock.json: the missing-lockfile check fires first.
        let result = install(&tmp, false, false);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert_eq!(errors[0].code, "OAM-PKG0019");
        assert!(
            errors[0].message.contains("frozen-lockfile"),
            "message should mention frozen-lockfile; got: {}",
            errors[0].message
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // Frozen mode with no lockfile is refused the same way, and for the same
    // reason: there is nothing to reify. The difference a frozen run makes is
    // that it must not *create* one, which is `oam_cli`'s check (it reports
    // OAM-PKG0019 before ever calling here).
    #[test]
    fn install_frozen_without_a_lockfile_is_refused() {
        let tmp = std::env::temp_dir().join(format!(
            "oam-install-test-frozen-nolock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let result = install(&tmp, true, false);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert_eq!(errors[0].code, "OAM-PKG0019");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A fresh, empty directory under the system temp dir.
    fn fresh_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oam-install-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A gzipped tarball of regular files, paths taken as written.
    fn tarball_of(files: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write;

        let mut builder = tar::Builder::new(Vec::new());
        for (path, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_path(path).unwrap();
            header.set_cksum();
            builder.append(&header, content.as_bytes()).unwrap();
        }
        let tar_data = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar_data).unwrap();
        gz.finish().unwrap()
    }

    /// The `sha512-<base64>` SRI string naming `data`, as a registry publishes
    /// one: what a lockfile's `integrity` must hold for these bytes.
    fn sri_of(data: &[u8]) -> String {
        use sha2::{Digest, Sha512};
        let engine = &base64::engine::general_purpose::STANDARD;
        format!(
            "sha512-{}",
            base64::Engine::encode(engine, Sha512::digest(data))
        )
    }

    // A lockfile key is only ever a package path inside the project.
    #[test]
    fn lockfile_key_package_accepts_only_package_paths() {
        assert_eq!(lockfile_key_package("node_modules/foo"), Some("foo"));
        assert_eq!(
            lockfile_key_package("node_modules/@scope/bar"),
            Some("@scope/bar")
        );
        assert_eq!(
            lockfile_key_package("node_modules/react/node_modules/scheduler"),
            Some("scheduler")
        );
        assert_eq!(
            lockfile_key_package("packages/app/node_modules/@scope/bar"),
            Some("@scope/bar")
        );
        for refused in [
            "",
            "foo",
            "packages/app",
            "../node_modules/foo",
            "node_modules/../../foo",
            "node_modules/foo/../../../bar",
            "/node_modules/foo",
            "node_modules//foo",
            "node_modules/foo/",
            "node_modules/.bin",
            "node_modules/@scope",
            "node_modules/@/foo",
            "node_modules/@scope/.hidden",
            "node_modules/foo/bar",
            "node_modules\\foo",
            "C:/node_modules/foo",
            // The last "node_modules" segment anchors; nothing follows it.
            "node_modules/node_modules",
        ] {
            assert_eq!(lockfile_key_package(refused), None, "{refused:?}");
        }
    }

    // npm-install-checks' list rule, for the `os` and `cpu` fields.
    #[test]
    fn platform_list_allows_follows_npm() {
        use serde_json::json;

        assert!(platform_list_allows(None, "linux"));
        assert!(platform_list_allows(Some(&json!([])), "linux"));
        assert!(platform_list_allows(Some(&json!(["any"])), "linux"));
        assert!(platform_list_allows(Some(&json!("linux")), "linux"));
        assert!(platform_list_allows(
            Some(&json!(["darwin", "linux"])),
            "linux"
        ));
        assert!(!platform_list_allows(Some(&json!(["darwin"])), "linux"));
        assert!(platform_list_allows(Some(&json!(["!win32"])), "linux"));
        assert!(!platform_list_allows(Some(&json!(["!win32"])), "win32"));
        assert!(!platform_list_allows(
            Some(&json!(["linux", "!linux"])),
            "linux"
        ));
    }

    /// `libc` is filtered on, by npm's `checkPlatform` rule for it -- and the
    /// case that reads backwards is deliberate: an entry that DECLARES `libc`
    /// does not match a host whose libc is UNKNOWN
    /// (`if (target.libc && !libc) libcOk = false`). Engineered here rather
    /// than left to the host, because on a glibc machine the interesting
    /// branch is unreachable.
    #[test]
    fn entry_matches_platform_filters_libc_like_npm() {
        use serde_json::json;

        // A host whose libc is known: the declared list decides.
        let known = |entry: &LockfileEntry| match node_libc() {
            Some(libc) => platform_list_allows(entry.libc.as_ref(), libc),
            None => entry.libc.is_none(),
        };

        // No libc declared, ever admitted -- on any host, known or not.
        let none = LockfileEntry::default();
        assert!(known(&none));
        assert!(
            entry_matches_platform(&none),
            "an entry that declares no libc is admitted on every host"
        );

        // An `!`-excluding entry: `["!musl"]` admits a glibc host and refuses
        // a musl one. Checked against whatever this host actually is.
        let excluding = LockfileEntry {
            libc: Some(json!(["!musl"])),
            ..LockfileEntry::default()
        };
        if let Some(libc) = node_libc() {
            assert_eq!(
                known(&excluding),
                libc != "musl",
                "`!musl` admits exactly the non-musl host"
            );
        } else {
            // Unknown host: an `!`-only list has nothing to exclude, so the
            // list rule itself allows it -- but `entry_matches_platform`
            // refuses because the field is DECLARED and the host is unknown.
            assert!(!entry_matches_platform(&excluding));
        }

        // A plainly declared libc: an exact match is required.
        let glibc_only = LockfileEntry {
            libc: Some(json!(["glibc"])),
            ..LockfileEntry::default()
        };
        match node_libc() {
            Some(libc) => assert_eq!(known(&glibc_only), libc == "glibc"),
            None => assert!(
                !entry_matches_platform(&glibc_only),
                "a declared libc against an unknown host is a non-match"
            ),
        }
    }

    /// A `!libc` entry is one npm writes for "anything but musl": the rule is
    /// the same `!x` exclusion as `os` and `cpu`, not a separate one.
    #[test]
    fn a_negated_libc_follows_the_same_exclusion_rule() {
        use serde_json::json;
        // Exercised through the shared list rule, which is where the `!`
        // handling lives for all three fields.
        assert!(platform_list_allows(Some(&json!(["!musl"])), "glibc"));
        assert!(!platform_list_allows(Some(&json!(["!musl"])), "musl"));
        assert!(platform_list_allows(
            Some(&json!(["musl", "!glibc"])),
            "musl"
        ));
        assert!(!platform_list_allows(
            Some(&json!(["musl", "!glibc"])),
            "glibc"
        ));
    }

    /// The `libc` arm against a host named by the test, so every branch of it
    /// is exercised on every machine.
    ///
    /// The case that matters is unreachable from `entry_matches_platform`
    /// alone: on any Linux leg whose libc `node_libc` can determine (glibc AND
    /// musl CI included) the `None` arm never runs, so the rule that refuses a
    /// declared-libc package on a host that cannot say what it is would go
    /// unproven -- and it is the arm a lockfile actually reaches for
    /// `libc`-declaring platform packages.
    #[test]
    fn libc_declared_against_an_unknown_host_is_a_non_match() {
        use serde_json::json;

        let declaring = |libc: serde_json::Value| LockfileEntry {
            libc: Some(libc),
            ..LockfileEntry::default()
        };

        // Unknown host (`libc = None`, npm's `undefined`): a declared list is
        // a non-match because the comparison cannot be made, and an entry that
        // declares nothing is admitted whatever the field would have said.
        assert!(
            !entry_matches_platform_for(&declaring(json!(["glibc"])), "linux", "x64", None),
            "a declared libc does not match a host whose libc is unknown"
        );
        assert!(
            entry_matches_platform_for(&LockfileEntry::default(), "linux", "x64", None),
            "an entry that declares no libc is admitted on an unknown host"
        );

        // A known host: the declared list decides.
        assert!(
            !entry_matches_platform_for(&declaring(json!(["!musl"])), "linux", "x64", Some("musl")),
            "`!musl` refuses the musl host it excludes"
        );
        assert!(
            !entry_matches_platform_for(&declaring(json!(["glibc"])), "linux", "x64", Some("musl")),
            "a glibc-only package does not match a musl host"
        );
        assert!(
            entry_matches_platform_for(&declaring(json!(["glibc"])), "linux", "x64", Some("glibc")),
            "and it does match the glibc host it names"
        );

        // The parameters really are consulted, rather than the host being read
        // behind them: an entry for another platform is refused by the same
        // call that admitted it above.
        let other_platform = LockfileEntry {
            os: Some(json!(["darwin"])),
            ..LockfileEntry::default()
        };
        assert!(!entry_matches_platform_for(
            &other_platform,
            "linux",
            "x64",
            Some("glibc")
        ));
        assert!(entry_matches_platform_for(
            &other_platform,
            "darwin",
            "x64",
            Some("glibc")
        ));
        let other_cpu = LockfileEntry {
            cpu: Some(json!(["arm64"])),
            ..LockfileEntry::default()
        };
        assert!(!entry_matches_platform_for(
            &other_cpu,
            "linux",
            "x64",
            Some("glibc")
        ));
        assert!(entry_matches_platform_for(
            &other_cpu,
            "linux",
            "arm64",
            Some("glibc")
        ));

        // End to end and host-independent: the real function consults the
        // host, so this only pins what it does with it -- the anonymous entry
        // is admitted everywhere, and the check agrees with the same rule
        // evaluated against the host of this run.
        let none = LockfileEntry::default();
        assert!(entry_matches_platform(&none));
        assert_eq!(
            entry_matches_platform(&declaring(json!(["glibc"]))),
            match node_libc() {
                Some(libc) => libc == "glibc",
                None => false,
            }
        );
    }

    /// The cache is consulted before the network: a tarball already stored
    /// under its integrity is installed with NO server to fetch it from.
    ///
    /// This is the seam `install()` uses: `fetch_and_extract` is
    /// `tarball_bytes` (which resolves the cache directory once, from the
    /// process environment) then `extract_tarball_with`, and
    /// `tarball_bytes_with` is that same lookup and store with the directory
    /// passed in. Driving the explicit-directory form is what makes the claim
    /// testable in-process: the real `install()` cannot be pointed at a
    /// directory of a test's choosing, because `OAM_CACHE_DIR` is read once
    /// per process and this crate forbids `unsafe`, so a test cannot set it.
    /// The wiring underneath -- a lockfile going through `install()`, the
    /// cache directory coming from the environment, the server's fetch count
    /// -- is covered by tests/tarball_cache_live_registry.rs, which re-execs the
    /// test binary for exactly that reason.
    ///
    /// The dead URL is the point: a port with no listener refuses the
    /// connection, so an attempted fetch fails loudly instead of quietly
    /// succeeding against a live server that would hide the cache.
    #[test]
    fn a_cached_tarball_is_installed_without_fetching_it() {
        let tmp = fresh_dir("cache-hit");
        let cache = tmp.join("cache").join("tarballs");
        std::fs::create_dir_all(&cache).unwrap();
        // The bytes the registry would serve, and the integrity naming them.
        let data = tarball_of(&[
            (
                "package/package.json",
                r#"{"name":"cached","version":"1.0.0"}"#,
            ),
            ("package/index.js", "exports.cached = true;\n"),
        ]);
        let integrity = sri_of(&data);
        crate::tarball_cache::put_in(&cache, &integrity, &data, verify_integrity);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();

        // A port with no listener: nothing is bound, so a refusal would be
        // the connection's, not a 404 from a server that answered.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let dead = format!("http://127.0.0.1:{port}/cached/-/cached-1.0.0.tgz");

        // Without a cache directory this URL cannot install. That is the
        // control: it shows the hit below is the cache and not a server that
        // answered on a URL that turned out to work.
        assert!(
            tarball_bytes_with(None, &rt, &client, &dead, Some(&integrity)).is_err(),
            "the dead URL must be unusable, or the next assertion proves nothing"
        );

        // With the entry in the cache, the same URL is never contacted.
        let got = tarball_bytes_with(Some(&cache), &rt, &client, &dead, Some(&integrity))
            .expect("a cached tarball needs no server");
        assert_eq!(got, data, "the cache served the stored bytes");
        let dest = tmp.join("node_modules").join("cached");
        extract_tarball_with(&got, &dest, false, &mut Vec::new()).unwrap();
        assert!(dest.join("index.js").is_file());

        // An integrity the cache does not hold is a MISS even though the
        // bytes for that package are right there: the key is the integrity
        // string the lockfile records, never the tarball's contents.
        let other = format!("sha512-{}", "A".repeat(86));
        assert!(
            tarball_bytes_with(Some(&cache), &rt, &client, &dead, Some(&other)).is_err(),
            "another integrity falls through to the fetch"
        );
        // And an entry with NO integrity never reads the cache at all: there
        // is nothing to key the lookup by, so the bytes the cache holds for
        // this package must not be served.
        assert!(
            tarball_bytes_with(Some(&cache), &rt, &client, &dead, None).is_err(),
            "a lockfile without an integrity cannot be served from the cache"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The diagnostic names what the entry requires and what this build is, so
    /// a refusal is actionable.
    #[test]
    fn the_platform_refusal_names_both_sides() {
        use serde_json::json;
        assert_eq!(describe_platform_list(None), "-");
        assert_eq!(describe_platform_list(Some(&json!(["linux"]))), "linux");
        assert_eq!(
            describe_platform_list(Some(&json!(["darwin", "linux"]))),
            "darwin,linux"
        );
        assert_eq!(describe_platform_list(Some(&json!([]))), "-");
    }

    // Link entries, entries for another platform and non-URL `resolved`
    // values are settled from the lockfile alone: nothing is fetched (the
    // hosts below do not resolve; a fetch attempt would add a "was not
    // installed" diagnostic to the two this test expects).
    #[test]
    fn install_settles_link_platform_and_non_url_entries_without_fetching() {
        let tmp = fresh_dir("no-fetch");
        let lockfile = r#"{
            "name": "ws-root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "ws-root", "version": "1.0.0", "workspaces": ["packages/*"]},
                "node_modules/ws-pkg": {"resolved": "packages/ws-pkg", "link": true},
                "packages/ws-pkg": {"name": "ws-pkg", "version": "1.0.0"},
                "node_modules/other-platform": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/other-platform/-/other-platform-1.0.0.tgz",
                    "optional": true,
                    "os": ["no-such-os"]
                },
                "node_modules/other-cpu": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/other-cpu/-/other-cpu-1.0.0.tgz",
                    "optional": true,
                    "cpu": ["no-such-cpu"]
                },
                "node_modules/from-file": {
                    "version": "1.0.0",
                    "resolved": "file:vendor/from-file-1.0.0.tgz"
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();

        let (installed, errors) = match install(&tmp, true, false) {
            Ok(InstallOutcome::Partial {
                installed, errors, ..
            }) => (installed, errors),
            other => panic!("expected a Partial outcome; got {other:?}"),
        };
        assert_eq!(installed, 0);

        let warnings: Vec<&Diagnostic> = errors
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .collect();
        let hard: Vec<&Diagnostic> = errors
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(warnings.len(), 1, "{errors:?}");
        assert!(
            warnings[0].message.contains("node_modules/ws-pkg")
                && warnings[0].message.contains("not linked"),
            "{}",
            warnings[0].message
        );
        assert_eq!(hard.len(), 1, "{errors:?}");
        assert_eq!(hard[0].code, "OAM-PKG0004");
        assert!(
            hard[0].message.contains("node_modules/from-file")
                && hard[0].message.contains("unsupported `resolved`"),
            "{}",
            hard[0].message
        );
        assert!(!tmp.join("node_modules/other-platform").exists());
        assert!(!tmp.join("node_modules/other-cpu").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // An `extraneous` lockfile entry is reachable from no edge of the
    // project, and npm writes that flag alone (no `optional`, no `dev`). npm
    // neither installs it (`npm ci` leaves it out) nor keeps it (`npm install`
    // prunes it). oam must skip it instead of treating it as a required
    // package -- otherwise a platform-mismatched entry under an
    // optional-peer subtree fails the whole install with OAM-PKG0004.
    #[test]
    fn install_skips_extraneous_lockfile_entries() {
        let tmp = fresh_dir("extraneous");
        let lockfile = r#"{
            "name": "extraneous-proj",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "extraneous-proj", "version": "1.0.0"},
                "node_modules/gone": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/gone/-/gone-1.0.0.tgz",
                    "extraneous": true
                },
                "node_modules/gone-platform": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/gone-platform/-/gone-platform-1.0.0.tgz",
                    "extraneous": true,
                    "os": ["no-such-os"]
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();

        // An extraneous leftover on disk is pruned, as `npm install` prunes it.
        let stale = tmp.join("node_modules/gone");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(
            stale.join("package.json"),
            r#"{"name":"gone","version":"1.0.0"}"#,
        )
        .unwrap();

        let (installed, errors) = match install(&tmp, true, false) {
            Ok(InstallOutcome::Complete(summary)) => (summary.packages_installed, Vec::new()),
            Ok(InstallOutcome::Partial {
                installed, errors, ..
            }) => (installed, errors),
            Err(diagnostics) => panic!("expected a clean or partial outcome; got {diagnostics:?}"),
        };
        assert_eq!(installed, 0, "extraneous entries are not installed");
        assert!(
            errors.iter().all(|d| d.severity != Severity::Error),
            "an extraneous platform mismatch must not be an error: {errors:?}"
        );
        assert!(
            !tmp.join("node_modules/gone-platform").exists(),
            "an extraneous platform package is never fetched"
        );
        assert!(
            !tmp.join("node_modules/gone").exists(),
            "a stale extraneous directory is pruned"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // `prune_stale_bins` (the `oam remove` sweep) must not count an extraneous
    // entry's `bin` as a wanted command: `install_with_options` skipped the
    // entry and pruned its directory, so a shim kept for it dangles.
    #[cfg(unix)]
    #[test]
    fn prune_stale_bins_ignores_extraneous_lockfile_entries() {
        let tmp = fresh_dir("stale-bins-extraneous");
        let nm = tmp.join("node_modules");
        let bin = nm.join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        // `ghost`'s directory is gone (its entry is extraneous and was pruned),
        // so the shim is a dangling link.
        std::os::unix::fs::symlink("../ghost/cli.js", bin.join("ghost")).unwrap();
        let lockfile = r#"{
            "name": "extraneous-bins",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "extraneous-bins", "version": "1.0.0"},
                "node_modules/ghost": {
                    "version": "1.0.0",
                    "bin": { "ghost": "cli.js" },
                    "extraneous": true
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        let removed = prune_stale_bins(&tmp);
        assert_eq!(
            removed,
            ["ghost"],
            "an extraneous entry does not keep its bin shim alive"
        );
        assert!(std::fs::symlink_metadata(bin.join("ghost")).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // An unlisted (extraneous) parent directory is kept as a container when
    // the lockfile still names a nested package beneath it: its own package
    // files go, the listed nested package stays, unlisted siblings are
    // pruned. Removing the parent wholesale would delete a package the same
    // run just installed and counted.
    #[test]
    fn prune_keeps_an_unlisted_parent_of_a_listed_nested_package() {
        let tmp = fresh_dir("prune-nested-parent");
        let nm = tmp.join("node_modules");
        let package = |rel: &str| {
            let dir = nm.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("package.json"),
                r#"{"name":"x","version":"1.0.0"}"#,
            )
            .unwrap();
        };
        // Files of the unlisted package itself, beside its nested packages.
        std::fs::create_dir_all(nm.join("gone/lib")).unwrap();
        std::fs::write(nm.join("gone/index.js"), "module.exports = 1;\n").unwrap();
        package("gone");
        package("gone/node_modules/child");
        package("gone/node_modules/stale");
        let known: HashSet<&str> = ["node_modules/gone/node_modules/child"]
            .into_iter()
            .collect();
        prune_unlisted(&nm, "node_modules", &known, false);
        assert!(
            nm.join("gone/node_modules/child/package.json").is_file(),
            "the listed nested package survives its unlisted parent"
        );
        assert!(
            !nm.join("gone/node_modules/stale").exists(),
            "an unlisted sibling under it is still pruned"
        );
        assert!(
            !nm.join("gone/package.json").exists(),
            "the unlisted parent's own manifest is removed (it stays a container only)"
        );
        assert!(
            !nm.join("gone/index.js").exists() && !nm.join("gone/lib").exists(),
            "and its own files are removed too"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // The same shape through the FULL installer: an extraneous parent with a
    // listed nested package, both already present on disk (the warm path, so
    // no tarball is fetched). The run must count the nested package, keep its
    // files, leave the parent without its own manifest, and not error.
    #[test]
    fn install_keeps_a_listed_nested_package_under_an_extraneous_parent() {
        let tmp = fresh_dir("extraneous-parent-nested");
        let lockfile = r#"{
            "name": "extraneous-parent",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "extraneous-parent", "version": "1.0.0"},
                "node_modules/gone": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/gone/-/gone-1.0.0.tgz",
                    "extraneous": true
                },
                "node_modules/gone/node_modules/child": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/child/-/child-1.0.0.tgz"
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        let nm = tmp.join("node_modules");
        let manifest = |rel: &str, json: &str| {
            let dir = nm.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), json).unwrap();
        };
        manifest("gone", r#"{"name":"gone","version":"1.0.0"}"#);
        std::fs::write(nm.join("gone/index.js"), "module.exports = 1;\n").unwrap();
        manifest(
            "gone/node_modules/child",
            r#"{"name":"child","version":"1.0.0"}"#,
        );
        std::fs::write(
            nm.join("gone/node_modules/child/index.js"),
            "module.exports = 2;\n",
        )
        .unwrap();

        let (installed, errors) = match install(&tmp, true, false) {
            Ok(InstallOutcome::Complete(summary)) => (summary.packages_installed, Vec::new()),
            Ok(InstallOutcome::Partial {
                installed, errors, ..
            }) => (installed, errors),
            Err(diagnostics) => panic!("expected a clean or partial outcome; got {diagnostics:?}"),
        };
        assert_eq!(installed, 1, "only the listed nested package counts");
        assert!(
            errors.is_empty(),
            "the extraneous parent is not an error: {errors:?}"
        );
        assert!(
            nm.join("gone/node_modules/child/index.js").is_file(),
            "the listed nested package survives its extraneous parent"
        );
        assert!(
            !nm.join("gone/package.json").exists() && !nm.join("gone/index.js").exists(),
            "the extraneous parent's own files are gone"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A NESTED extraneous entry under an installed parent (the shape npm
    // wrote in the measured lockfile: node_modules/b/node_modules/ms marked
    // extraneous beside a required b): only the parent installs, and a stale
    // nested copy on disk is pruned.
    #[test]
    fn install_prunes_a_nested_extraneous_entry_under_an_installed_parent() {
        let tmp = fresh_dir("extraneous-nested");
        let lockfile = r#"{
            "name": "extraneous-nested",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "extraneous-nested", "version": "1.0.0"},
                "node_modules/b": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/b/-/b-1.0.0.tgz"
                },
                "node_modules/b/node_modules/ms": {
                    "version": "2.0.0",
                    "resolved": "https://registry.example.invalid/ms/-/ms-2.0.0.tgz",
                    "extraneous": true
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        let nm = tmp.join("node_modules");
        // Both already extracted at the lockfile's versions: the warm path.
        for (rel, json) in [
            ("b", r#"{"name":"b","version":"1.0.0"}"#),
            ("b/node_modules/ms", r#"{"name":"ms","version":"2.0.0"}"#),
        ] {
            let dir = nm.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), json).unwrap();
        }

        let (installed, errors) = match install(&tmp, true, false) {
            Ok(InstallOutcome::Complete(summary)) => (summary.packages_installed, Vec::new()),
            Ok(InstallOutcome::Partial {
                installed, errors, ..
            }) => (installed, errors),
            Err(diagnostics) => panic!("expected a clean or partial outcome; got {diagnostics:?}"),
        };
        assert_eq!(installed, 1, "only the non-extraneous parent counts");
        assert!(
            errors.is_empty(),
            "a nested extraneous entry is not an error: {errors:?}"
        );
        assert!(nm.join("b/package.json").is_file(), "the parent stays");
        assert!(
            !nm.join("b/node_modules/ms").exists(),
            "the nested extraneous copy is pruned"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // The Windows half of `prune_stale_bins`: a `.cmd` shim for a command
    // only an extraneous lockfile entry declares is stale and removed; a
    // non-extraneous entry's `.cmd` shim is kept. (The unix test cannot cover
    // this branch: there the shim is a symlink and its discriminator is a
    // broken target.)
    #[cfg(windows)]
    #[test]
    fn prune_stale_bins_removes_an_extraneous_entries_cmd_shim_on_windows() {
        let tmp = fresh_dir("stale-bins-extraneous-win");
        let nm = tmp.join("node_modules");
        let bin = nm.join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("ghost.cmd"), "@ECHO off\r\n").unwrap();
        std::fs::write(bin.join("keeper.cmd"), "@ECHO off\r\n").unwrap();
        let lockfile = r#"{
            "name": "extraneous-bins-win",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "extraneous-bins-win", "version": "1.0.0"},
                "node_modules/ghost": {
                    "version": "1.0.0",
                    "bin": { "ghost": "cli.js" },
                    "extraneous": true
                },
                "node_modules/keeper": {
                    "version": "1.0.0",
                    "bin": { "keeper": "cli.js" }
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        let removed = prune_stale_bins(&tmp);
        assert_eq!(
            removed,
            ["ghost"],
            "only the extraneous entry's .cmd shim is stale"
        );
        assert!(!bin.join("ghost.cmd").exists());
        assert!(
            bin.join("keeper.cmd").exists(),
            "a live entry's .cmd shim is kept"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // The Windows nested half of the sweep: a `.cmd` shim under
    // `node_modules/zeta/node_modules/.bin` that no nested lockfile package
    // declares is removed, while one a nested package still declares survives.
    #[cfg(windows)]
    #[test]
    fn prune_stale_bins_removes_an_undeclared_nested_cmd_shim_on_windows() {
        let tmp = fresh_dir("stale-bins-nested-win");
        let nm = tmp.join("node_modules");
        let nested_bin = nm.join("zeta/node_modules/.bin");
        std::fs::create_dir_all(&nested_bin).unwrap();
        std::fs::write(nested_bin.join("ghost.cmd"), "@ECHO off\r\n").unwrap();
        std::fs::write(nested_bin.join("keeper.cmd"), "@ECHO off\r\n").unwrap();
        let lockfile = r#"{
            "name": "nested-bins-win",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "nested-bins-win", "version": "1.0.0"},
                "node_modules/zeta": { "version": "1.0.0" },
                "node_modules/zeta/node_modules/keeper": {
                    "version": "1.0.0",
                    "bin": { "keeper": "cli.js" }
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        let removed = prune_stale_bins(&tmp);
        assert_eq!(
            removed,
            ["ghost"],
            "only the undeclared nested .cmd shim is stale"
        );
        assert!(!nested_bin.join("ghost.cmd").exists());
        assert!(
            nested_bin.join("keeper.cmd").exists(),
            "a nested package's declared .cmd shim is kept"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A key that is not a package path is refused before anything is joined
    // to the project directory, and the directory it points at is untouched.
    #[test]
    fn install_refuses_a_key_outside_node_modules() {
        let tmp = fresh_dir("bad-key");
        let project = tmp.join("project");
        let sibling = tmp.join("sibling");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("keep.txt"), "keep").unwrap();
        let lockfile = r#"{
            "name": "bad-key",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "bad-key", "version": "1.0.0"},
                "../sibling": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/sibling/-/sibling-1.0.0.tgz"
                }
            }
        }"#;
        std::fs::write(project.join("package-lock.json"), lockfile).unwrap();

        let (installed, errors) = match install(&project, true, false) {
            Ok(InstallOutcome::Partial {
                installed, errors, ..
            }) => (installed, errors),
            other => panic!("expected a Partial outcome; got {other:?}"),
        };
        assert_eq!(installed, 0);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "OAM-PKG0004");
        assert!(
            errors[0].message.contains("lockfile key"),
            "{}",
            errors[0].message
        );
        assert!(sibling.join("keep.txt").is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // "Installed" means the lockfile's version, not merely a package.json.
    #[test]
    fn installed_version_differs_compares_manifest_to_lockfile() {
        let tmp = fresh_dir("version");
        let manifest = tmp.join("package.json");
        std::fs::write(&manifest, r#"{"name":"p","version":"1.0.0"}"#).unwrap();
        assert!(!installed_version_differs(&manifest, Some("1.0.0")));
        assert!(installed_version_differs(&manifest, Some("1.1.0")));
        assert!(!installed_version_differs(&manifest, None));

        std::fs::write(&manifest, r#"{"name":"p","version":"v1.0.0"}"#).unwrap();
        assert!(!installed_version_differs(&manifest, Some("1.0.0")));

        // Unknown is "same": no version, unparseable, missing.
        std::fs::write(&manifest, r#"{"name":"p"}"#).unwrap();
        assert!(!installed_version_differs(&manifest, Some("1.0.0")));
        std::fs::write(&manifest, "not json").unwrap();
        assert!(!installed_version_differs(&manifest, Some("1.0.0")));
        assert!(!installed_version_differs(
            &tmp.join("absent.json"),
            Some("1.0.0")
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A stale install is replaced by the extract; without `replace` a
    // complete package at dest is a peer's copy and wins.
    #[test]
    fn extract_replaces_a_stale_package_only_when_asked() {
        let tmp = fresh_dir("replace");
        let dest = tmp.join("node_modules").join("p");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(
            dest.join("package.json"),
            r#"{"name":"p","version":"1.0.0"}"#,
        )
        .unwrap();
        std::fs::write(dest.join("old.txt"), "old").unwrap();
        let new = tarball_of(&[("package/package.json", r#"{"name":"p","version":"1.1.0"}"#)]);

        extract_tarball_with(&new, &dest, false, &mut Vec::new()).unwrap();
        assert!(dest.join("old.txt").is_file(), "a peer's copy is kept");

        extract_tarball_with(&new, &dest, true, &mut Vec::new()).unwrap();
        assert!(!dest.join("old.txt").exists(), "the stale tree is gone");
        let manifest = std::fs::read_to_string(dest.join("package.json")).unwrap();
        assert!(manifest.contains("1.1.0"), "{manifest}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // The prune pass removes unlisted PACKAGES (top-level, scoped, nested)
    // and, under the install lock, leftover extract tempdirs -- nothing else.
    #[test]
    fn prune_unlisted_removes_only_packages_the_lockfile_does_not_name() {
        let tmp = fresh_dir("prune");
        let nm = tmp.join("node_modules");
        let package = |rel: &str| {
            let dir = nm.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("package.json"),
                r#"{"name":"x","version":"1.0.0"}"#,
            )
            .unwrap();
        };
        package("keep");
        package("keep/node_modules/stale-nested");
        package("keep/node_modules/kept-nested");
        package("gone");
        package("@s/kept");
        package("@s/dropped");
        std::fs::create_dir_all(nm.join(".bin")).unwrap();
        std::fs::write(nm.join(".bin").join("tool"), "x").unwrap();
        std::fs::create_dir_all(nm.join(".oam").join("precompile")).unwrap();
        std::fs::create_dir_all(nm.join("not-a-package")).unwrap();
        std::fs::write(nm.join("not-a-package").join("notes.txt"), "x").unwrap();
        // Extract tempdirs an interrupted install left, at each level a
        // package is extracted into.
        let leftovers = [
            ".gone.oam-tmp-4242-0",
            "@s/.kept.oam-tmp-4242-1",
            "keep/node_modules/.kept-nested.oam-tmp-4242-2",
        ];
        for rel in leftovers {
            package(rel);
        }

        let known: HashSet<&str> = [
            "node_modules/keep",
            "node_modules/keep/node_modules/kept-nested",
            "node_modules/@s/kept",
        ]
        .into_iter()
        .collect();
        // Without the install lock the tempdirs could belong to a live
        // install, so they stay.
        prune_unlisted(&nm, "node_modules", &known, false);
        for rel in leftovers {
            assert!(nm.join(rel).is_dir(), "{rel} kept when unlocked");
        }
        prune_unlisted(&nm, "node_modules", &known, true);
        for rel in leftovers {
            assert!(!nm.join(rel).exists(), "{rel} swept under the lock");
        }

        assert!(nm.join("keep/package.json").is_file());
        assert!(
            nm.join("keep/node_modules/kept-nested/package.json")
                .is_file()
        );
        assert!(!nm.join("keep/node_modules/stale-nested").exists());
        assert!(!nm.join("gone").exists());
        assert!(nm.join("@s/kept/package.json").is_file());
        assert!(!nm.join("@s/dropped").exists());
        assert!(nm.join(".bin").join("tool").is_file());
        assert!(nm.join(".oam").join("precompile").is_dir());
        assert!(nm.join("not-a-package").join("notes.txt").is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A multi-hash SRI string verifies against its strongest algorithm.
    #[test]
    fn verify_integrity_multiple_hashes() {
        let data = b"hello";
        let b64 = |bytes: &[u8]| {
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
        };
        let sha512 = {
            use sha2::{Digest, Sha512};
            b64(Sha512::digest(data).as_slice())
        };
        let sha256 = {
            use sha2::{Digest, Sha256};
            b64(Sha256::digest(data).as_slice())
        };
        let sha1 = {
            use sha1::Digest;
            b64(sha1::Sha1::digest(data).as_slice())
        };
        let wrong512 = {
            use sha2::{Digest, Sha512};
            b64(Sha512::digest(b"world").as_slice())
        };

        // Both present: fine, in either order, with an options suffix.
        assert!(verify_integrity(data, &format!("sha512-{sha512} sha1-{sha1}")).is_ok());
        assert!(verify_integrity(data, &format!("sha1-{sha1} sha512-{sha512}?opt")).is_ok());
        assert!(verify_integrity(data, &format!("sha256-{sha256}")).is_ok());
        // Two hashes of the strongest algorithm: either may match.
        assert!(verify_integrity(data, &format!("sha512-{wrong512} sha512-{sha512}")).is_ok());
        // The strongest algorithm decides: a matching sha1 does not rescue a
        // sha512 that does not match.
        let err = verify_integrity(data, &format!("sha512-{wrong512} sha1-{sha1}")).unwrap_err();
        assert!(err.contains("sha512 integrity mismatch"), "{err}");
        // An unknown algorithm beside a known one is ignored.
        assert!(verify_integrity(data, &format!("md5-abc sha1-{sha1}")).is_ok());
        assert!(verify_integrity(data, "").is_err());
    }

    /// The `.bin` sweep on the removal path: a broken shim goes, a live one
    /// stays, and a command a surviving package still declares is kept even
    /// when its shim is broken.
    ///
    /// Unix-only: the shims are symlinks, and the discriminator this asserts
    /// (a broken link) does not exist on Windows, where oam writes `.cmd`.
    #[cfg(unix)]
    #[test]
    fn prune_stale_bin_shims_removes_only_broken_or_unwanted_shims() {
        let tmp = fresh_dir("stale-bins");
        let nm = tmp.join("node_modules");
        let bin = nm.join(".bin");
        std::fs::create_dir_all(&bin).unwrap();

        // A package that is still installed. Nothing is created under `gone`:
        // on the removal path `install`'s prune deletes a dropped package's
        // directory before this sweep runs, so a shim the sweep is meant to
        // take must point at a file that is no longer there. Pointing it at a
        // file that exists makes it a working shim no lockfile entry claims,
        // which the sweep keeps (as it keeps `foreign` below).
        let keeper_dir = nm.join("keeper");
        std::fs::create_dir_all(&keeper_dir).unwrap();
        std::fs::write(keeper_dir.join("cli.js"), "").unwrap();

        // `keeper` still declares `keeper`; `gone` is in no lockfile entry, so
        // its command is stale and its link dangles.
        std::os::unix::fs::symlink("../keeper/cli.js", bin.join("keeper")).unwrap();
        std::os::unix::fs::symlink("../gone/cli.js", bin.join("stale")).unwrap();
        // A shim that is still live but belongs to no lockfile entry: kept,
        // because pruning something that works is worse than a stale shim.
        std::os::unix::fs::symlink("../keeper/cli.js", bin.join("foreign")).unwrap();
        // A command a surviving package still declares, whose link dangles
        // (that package's directory is missing): kept, because the lockfile
        // says the command is wanted and the next install re-links it.
        std::os::unix::fs::symlink("../keeper2/cli.js", bin.join("declared")).unwrap();

        // An array, not a `vec!`: nothing here needs to grow, and clippy's
        // useless_vec is denied by the release gate's `-D warnings`.
        let entries = [
            (
                "node_modules/keeper",
                LockfileEntry {
                    bin: Some(serde_json::json!({ "keeper": "cli.js" })),
                    ..Default::default()
                },
            ),
            (
                "node_modules/keeper2",
                LockfileEntry {
                    bin: Some(serde_json::json!({ "declared": "cli.js" })),
                    ..Default::default()
                },
            ),
        ];
        let packages: Vec<(&str, &LockfileEntry)> = entries.iter().map(|(k, e)| (*k, e)).collect();

        let removed = prune_stale_bin_shims(&nm, &packages);
        assert_eq!(removed, ["stale"], "only the broken, unclaimed shim goes");
        assert!(
            bin.join("keeper").exists(),
            "a declared command keeps its shim"
        );
        assert!(bin.join("foreign").exists(), "a live shim is left alone");
        // `symlink_metadata`, not `exists`: the link is dangling on purpose,
        // and `exists` follows it, so it would read the kept link as absent.
        assert!(
            std::fs::symlink_metadata(bin.join("declared")).is_ok(),
            "a declared command keeps its shim even when the link dangles"
        );
        assert!(
            std::fs::symlink_metadata(bin.join("stale")).is_err(),
            "a broken shim is removed"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The `.bin` sweep also walks NESTED `.bin` directories: a broken shim
    /// under `node_modules/zeta/node_modules/.bin` goes, a command a nested
    /// lockfile package still declares is kept, and the nested package's
    /// command does NOT count as wanted in the root `.bin` (or vice versa).
    #[cfg(unix)]
    #[test]
    fn prune_stale_bin_shims_walks_nested_dirs() {
        let tmp = fresh_dir("stale-bins-nested");
        let nm = tmp.join("node_modules");
        let root_bin = nm.join(".bin");
        let nested_bin = nm.join("zeta/node_modules/.bin");
        std::fs::create_dir_all(&root_bin).unwrap();
        std::fs::create_dir_all(&nested_bin).unwrap();

        // Nested package `semver` under zeta is live; its shim stays. A
        // dangling shim in the nested .bin goes.
        let nested_pkg = nm.join("zeta/node_modules/semver");
        std::fs::create_dir_all(nested_pkg.join("bin")).unwrap();
        std::fs::write(nested_pkg.join("bin/semver.js"), "").unwrap();
        std::os::unix::fs::symlink(
            "../../../zeta/node_modules/semver/bin/semver.js",
            nested_bin.join("semver"),
        )
        .unwrap();
        std::os::unix::fs::symlink("../gone/bin/gone.js", nested_bin.join("gone")).unwrap();
        // Root .bin: a shim named `semver` that dangles is stale because the
        // nested package's declaration is in ITS .bin, not the root one.
        std::os::unix::fs::symlink("../semver/bin/top.js", root_bin.join("semver")).unwrap();

        let entries = [(
            "node_modules/zeta/node_modules/semver",
            LockfileEntry {
                bin: Some(serde_json::json!({ "semver": "bin/semver.js" })),
                ..Default::default()
            },
        )];
        let packages: Vec<(&str, &LockfileEntry)> = entries.iter().map(|(k, e)| (*k, e)).collect();
        let removed = prune_stale_bin_shims(&nm, &packages);
        assert_eq!(removed, ["gone", "semver"], "{removed:?}");
        assert!(
            std::fs::symlink_metadata(nested_bin.join("semver")).is_ok(),
            "the nested package's declared shim is kept"
        );
        assert!(std::fs::symlink_metadata(nested_bin.join("gone")).is_err());
        assert!(
            std::fs::symlink_metadata(root_bin.join("semver")).is_err(),
            "the root shim is not claimed by a nested package's bin"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The sweep descends ONLY the `node_modules` structure: a dangling shim
    /// inside a package's source tree (`test/fixtures/node_modules/.bin`) is
    /// not one oam wrote and must survive the prune untouched.
    #[cfg(unix)]
    #[test]
    fn prune_stale_bin_shims_never_descends_a_packages_source_tree() {
        let tmp = fresh_dir("stale-bins-fixture");
        let nm = tmp.join("node_modules");
        let decoy_dir = nm.join("zeta/test/fixtures/node_modules/.bin");
        std::fs::create_dir_all(&decoy_dir).unwrap();
        let decoy = decoy_dir.join("decoy");
        std::os::unix::fs::symlink("../does-not-exist/decoy.js", &decoy).unwrap();
        let packages: &[(&str, &LockfileEntry)] = &[];
        let removed = prune_stale_bin_shims(&nm, packages);
        assert!(
            removed.is_empty(),
            "a fixture .bin under a package's source tree is not swept: {removed:?}"
        );
        assert!(
            std::fs::symlink_metadata(&decoy).is_ok(),
            "the fixture's dangling shim survives"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A scoped package's nested `node_modules/.bin` is descended (the scope
    /// directory is not a package itself): a dangling shim there is removed
    /// and a command the nested package still declares is kept.
    #[cfg(unix)]
    #[test]
    fn prune_stale_bin_shims_descends_scoped_packages() {
        let tmp = fresh_dir("stale-bins-scoped");
        let nm = tmp.join("node_modules");
        let nested_bin = nm.join("@scope/name/node_modules/.bin");
        std::fs::create_dir_all(&nested_bin).unwrap();
        let keeper = nm.join("@scope/name/node_modules/keep/bin/keep.js");
        std::fs::create_dir_all(keeper.parent().unwrap()).unwrap();
        std::fs::write(&keeper, "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("../keep/bin/keep.js", nested_bin.join("keep")).unwrap();
        std::os::unix::fs::symlink("../gone/bin/gone.js", nested_bin.join("gone")).unwrap();

        let entries = [(
            "node_modules/@scope/name/node_modules/keep",
            LockfileEntry {
                bin: Some(serde_json::json!({ "keep": "bin/keep.js" })),
                ..Default::default()
            },
        )];
        let packages: Vec<(&str, &LockfileEntry)> = entries.iter().map(|(k, e)| (*k, e)).collect();
        let removed = prune_stale_bin_shims(&nm, &packages);
        assert_eq!(removed, ["gone"], "{removed:?}");
        assert!(
            std::fs::symlink_metadata(nested_bin.join("keep")).is_ok(),
            "the declared nested scoped command survives"
        );
        assert!(std::fs::symlink_metadata(nested_bin.join("gone")).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The walk skips symlinked package directories and a symlinked nested
    /// `node_modules`: a dangling shim inside either is not touched, and a
    /// self-referential link does not loop or hang the sweep.
    #[cfg(unix)]
    #[test]
    fn prune_stale_bin_shims_skips_symlinked_dirs_and_does_not_loop() {
        let tmp = fresh_dir("stale-bins-symlinked");
        let nm = tmp.join("node_modules");
        std::fs::create_dir_all(&nm).unwrap();

        // A real package OUTSIDE node_modules whose .bin holds a dangling shim,
        // linked into node_modules as a package directory.
        let external_pkg = tmp.join("external-pkg");
        let external_bin = external_pkg.join("node_modules/.bin");
        std::fs::create_dir_all(&external_bin).unwrap();
        let external_decoy = external_bin.join("decoy");
        std::os::unix::fs::symlink("../missing/decoy.js", &external_decoy).unwrap();
        std::os::unix::fs::symlink(&external_pkg, nm.join("linked-pkg")).unwrap();

        // `zeta/node_modules` is itself a symlink to a directory elsewhere.
        let zeta = nm.join("zeta");
        std::fs::create_dir_all(&zeta).unwrap();
        let external_nm = tmp.join("external-nm");
        let external_nm_bin = external_nm.join(".bin");
        std::fs::create_dir_all(&external_nm_bin).unwrap();
        let external_nm_decoy = external_nm_bin.join("decoy");
        std::os::unix::fs::symlink("../missing/decoy.js", &external_nm_decoy).unwrap();
        std::os::unix::fs::symlink(&external_nm, zeta.join("node_modules")).unwrap();

        // A package symlink that would loop the walk if followed.
        std::os::unix::fs::symlink(&nm, nm.join("loop")).unwrap();

        let removed = prune_stale_bin_shims(&nm, &[]);
        assert!(
            removed.is_empty(),
            "nothing behind a symlink is swept: {removed:?}"
        );
        assert!(
            std::fs::symlink_metadata(&external_decoy).is_ok(),
            "the symlinked package's dangling shim is untouched"
        );
        assert!(
            std::fs::symlink_metadata(&external_nm_decoy).is_ok(),
            "the symlinked nested node_modules' dangling shim is untouched"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The walk covers only the `node_modules` structure, so a lockfile key
    /// under a workspace prefix (`packages/a/node_modules/x`, which `link_bins`
    /// DOES write a shim for) is swept too: its dangling shim is removed and a
    /// shim the lockfile still declares there is kept.
    #[cfg(unix)]
    #[test]
    fn prune_stale_bin_shims_sweeps_workspace_prefixed_bin_dirs() {
        let tmp = fresh_dir("stale-bins-workspace");
        let bin = tmp.join("packages/a/node_modules/.bin");
        std::fs::create_dir_all(&bin).unwrap();
        let keeper = tmp.join("packages/a/node_modules/keep/bin/keep.js");
        std::fs::create_dir_all(keeper.parent().unwrap()).unwrap();
        std::fs::write(&keeper, "#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("../keep/bin/keep.js", bin.join("keep")).unwrap();
        std::os::unix::fs::symlink("../gone/bin/gone.js", bin.join("gone")).unwrap();

        let entries = [(
            "packages/a/node_modules/keep",
            LockfileEntry {
                bin: Some(serde_json::json!({ "keep": "bin/keep.js" })),
                ..Default::default()
            },
        )];
        let packages: Vec<(&str, &LockfileEntry)> = entries.iter().map(|(k, e)| (*k, e)).collect();
        let removed = prune_stale_bin_shims(&tmp.join("node_modules"), &packages);
        assert_eq!(removed, ["gone"], "{removed:?}");
        assert!(
            std::fs::symlink_metadata(bin.join("keep")).is_ok(),
            "the declared command survives"
        );
        assert!(std::fs::symlink_metadata(bin.join("gone")).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// When the root `node_modules/.bin` does not exist, a nested `.bin`
    /// directory is still found on disk and its stale shims swept.
    #[cfg(unix)]
    #[test]
    fn prune_stale_bin_shims_sweeps_a_nested_bin_without_a_root_bin() {
        let tmp = fresh_dir("stale-bins-no-root-bin");
        let nm = tmp.join("node_modules");
        let nested_bin = nm.join("zeta/node_modules/.bin");
        std::fs::create_dir_all(&nested_bin).unwrap();
        std::os::unix::fs::symlink("../gone/bin/gone.js", nested_bin.join("gone")).unwrap();
        assert!(
            !nm.join(".bin").exists(),
            "the root .bin is absent on purpose"
        );

        let removed = prune_stale_bin_shims(&nm, &[]);
        assert_eq!(removed, ["gone"], "{removed:?}");
        assert!(std::fs::symlink_metadata(nested_bin.join("gone")).is_err());
        assert!(
            !nm.join(".bin").exists(),
            "the sweep must not create a root .bin"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `owning_node_modules` truncates a lockfile key after its LAST
    /// `node_modules` segment.
    #[test]
    fn owning_node_modules_is_the_last_node_modules_segment() {
        assert_eq!(
            owning_node_modules("node_modules/semver"),
            Some("node_modules")
        );
        assert_eq!(
            owning_node_modules("node_modules/zeta/node_modules/semver"),
            Some("node_modules/zeta/node_modules")
        );
        assert_eq!(
            owning_node_modules("node_modules/@s/a/node_modules/@t/b"),
            Some("node_modules/@s/a/node_modules")
        );
        assert_eq!(
            owning_node_modules("../node_modules/semver"),
            Some("../node_modules")
        );
        assert_eq!(
            owning_node_modules("node_modules/@scope/bar"),
            Some("node_modules")
        );
        assert_eq!(owning_node_modules("foo"), None);
        assert_eq!(owning_node_modules("node_modules"), None);
        assert_eq!(owning_node_modules("node_modules/node_modules"), None);
        assert_eq!(owning_node_modules("node_modulesx/semver"), None);
    }

    // npm strips the tarball's first path component whatever it is called.
    #[test]
    fn extract_tarball_strips_any_root_directory() {
        let gz = tarball_of(&[
            ("pkg-root/package.json", r#"{"name":"t","version":"1.0.0"}"#),
            ("pkg-root/lib/index.js", "module.exports = 1;\n"),
            ("stray-file-beside-the-root", "ignored"),
        ]);
        let tmp = fresh_dir("any-root");
        extract_tarball(&gz, &tmp).unwrap();
        assert!(tmp.join("package.json").is_file());
        assert!(tmp.join("lib").join("index.js").is_file());
        assert!(!tmp.join("pkg-root").exists());
        assert!(!tmp.join("stray-file-beside-the-root").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // Containment is real, not only lexical: an entry whose path runs
    // through a symlink an earlier entry created is refused, and a link
    // whose target climbs after a name is not created at all.
    #[cfg(unix)]
    #[test]
    fn extract_tarball_refuses_an_entry_reached_through_a_symlink() {
        use std::io::Write;

        let build = |link_target: &str, file_path: &str| {
            let mut builder = tar::Builder::new(Vec::new());
            let mut link = tar::Header::new_gnu();
            link.set_entry_type(tar::EntryType::Symlink);
            link.set_size(0);
            link.set_path("package/a/up").unwrap();
            link.set_link_name(link_target).unwrap();
            link.set_cksum();
            builder.append(&link, std::io::empty()).unwrap();

            let content = b"x";
            let mut file = tar::Header::new_gnu();
            file.set_size(content.len() as u64);
            file.set_entry_type(tar::EntryType::Regular);
            file.set_path(file_path).unwrap();
            file.set_cksum();
            builder.append(&file, &content[..]).unwrap();

            let tar_data = builder.into_inner().unwrap();
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            gz.write_all(&tar_data).unwrap();
            gz.finish().unwrap()
        };

        // `a/up -> ..` stays inside the package and is created; a file
        // addressed through it is refused.
        let tmp = fresh_dir("through-link");
        let dest = tmp.join("pkg");
        std::fs::create_dir_all(&dest).unwrap();
        let err = extract_tarball(&build("..", "package/a/up/through.txt"), &dest).unwrap_err();
        assert!(err.contains("through a symlink"), "{err}");
        assert!(!dest.join("through.txt").exists());
        assert!(!tmp.join("through.txt").exists());

        // A target with `..` after a name is skipped with a note, so the
        // file after it is an ordinary write into a real directory.
        let dest2 = tmp.join("pkg2");
        std::fs::create_dir_all(&dest2).unwrap();
        let mut notes = Vec::new();
        extract_tarball_with(
            &build("b/../..", "package/plain.txt"),
            &dest2,
            false,
            &mut notes,
        )
        .unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(std::fs::symlink_metadata(dest2.join("a").join("up")).is_err());
        assert!(dest2.join("plain.txt").is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // Every package links into the `.bin` of its nearest enclosing
    // node_modules (top-level into the root .bin, a nested copy into its
    // parent's `.bin`), a bin name is one file name inside `.bin`, and a bin
    // target stays inside its package.
    #[test]
    fn link_bins_top_level_and_nested_contained() {
        let tmp = fresh_dir("linkbins-contained");
        let nm = tmp.join("node_modules");
        let file = |rel: &str| {
            let path = nm.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
        };
        file("semver/bin/top.js");
        file("zeta/node_modules/semver/bin/nested.js");
        file("odd/run.js");
        file("odd/inside.js");

        let top = LockfileEntry {
            bin: Some(serde_json::json!({"semver": "bin/top.js"})),
            ..Default::default()
        };
        let nested = LockfileEntry {
            bin: Some(serde_json::json!({"semver": "bin/nested.js"})),
            ..Default::default()
        };
        let odd = LockfileEntry {
            bin: Some(serde_json::json!({
                "../../escape": "run.js",
                "climb": "../../inside.js",
                "..": "run.js"
            })),
            ..Default::default()
        };
        let packages: Vec<(&str, &LockfileEntry)> = vec![
            ("node_modules/odd", &odd),
            ("node_modules/semver", &top),
            ("node_modules/zeta/node_modules/semver", &nested),
        ];
        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&nm, &packages, &mut errors);

        // The one unusable entry ("..") is a warning, not prose on stderr.
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "OAM-PKG0005");
        assert!(errors[0].severity == Severity::Warning);

        // What a shim in `bin_dir` points at, as text.
        let shim_in = |bin_dir: &Path, name: &str| -> String {
            #[cfg(windows)]
            let text = std::fs::read_to_string(bin_dir.join(format!("{name}.cmd"))).unwrap();
            #[cfg(not(windows))]
            let text = std::fs::read_link(bin_dir.join(name))
                .unwrap()
                .to_string_lossy()
                .into_owned();
            text
        };
        let root_bin = nm.join(".bin");
        let nested_bin = nm.join("zeta/node_modules/.bin");
        assert!(
            shim_in(&root_bin, "semver").contains("top.js"),
            "{}",
            shim_in(&root_bin, "semver")
        );
        assert!(
            shim_in(&root_bin, "semver").contains("semver/bin/top.js")
                || shim_in(&root_bin, "semver").contains("semver\\bin\\top.js"),
            "{}",
            shim_in(&root_bin, "semver")
        );
        assert!(shim_in(&root_bin, "escape").contains("run.js"));
        assert!(shim_in(&root_bin, "climb").contains("inside.js"));
        // The nested copy's shim lives in zeta's own node_modules/.bin, and
        // points at the nested package's bin -- never at the top-level one.
        assert!(
            nested_bin
                .join(if cfg!(windows) {
                    "semver.cmd"
                } else {
                    "semver"
                })
                .is_file()
        );
        let nested_shim = shim_in(&nested_bin, "semver");
        assert!(nested_shim.contains("nested.js"), "{nested_shim}");
        assert!(nested_shim.contains("semver"), "{nested_shim}");
        assert!(
            !nested_shim.contains("top.js"),
            "the nested shim must not point at the top-level package: {nested_shim}"
        );
        assert!(
            !shim_in(&root_bin, "semver").contains("nested.js"),
            "the root shim must not point at the nested copy"
        );
        // Nothing was written above .bin.
        assert!(!tmp.join("escape").exists());
        assert!(!tmp.join("escape.cmd").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // The relative target a nested shim holds resolves, from its own `.bin`,
    // back to the nested package's bin file (unix symlink; Windows .cmd text).
    #[test]
    fn nested_mesh_shim_targets_the_nested_package_relative_to_its_bin() {
        let tmp = fresh_dir("linkbins-mesh");
        let nm = tmp.join("node_modules");
        let target = nm.join("zeta/node_modules/semver/bin/semver.js");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();
        let entry = LockfileEntry {
            bin: Some(serde_json::json!({"semver": "bin/semver.js"})),
            ..Default::default()
        };
        let packages: Vec<(&str, &LockfileEntry)> =
            vec![("node_modules/zeta/node_modules/semver", &entry)];
        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&nm, &packages, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");

        let nested_bin = nm.join("zeta/node_modules/.bin");
        #[cfg(windows)]
        {
            let cmd = nested_bin.join("semver.cmd");
            assert!(cmd.is_file(), "{cmd:?}");
            let text = std::fs::read_to_string(&cmd).unwrap();
            // The .bin sits beside `semver` inside zeta's node_modules, so the
            // relative target is `..\semver\bin\semver.js`, named `.cmd`.
            assert!(text.contains("..\\semver\\bin\\semver.js"), "{text}");
        }
        #[cfg(not(windows))]
        {
            let link = nested_bin.join("semver");
            let rel = std::fs::read_link(&link).unwrap();
            let text = rel.to_string_lossy().into_owned();
            // The `.bin` sits beside `semver` inside zeta's node_modules.
            assert_eq!(text, "../semver/bin/semver.js");
            // Resolving the relative link against its own .bin lands exactly
            // on the nested package's bin file.
            let resolved = std::fs::canonicalize(nested_bin.join(&rel)).unwrap();
            assert_eq!(resolved, std::fs::canonicalize(&target).unwrap());
            assert!(
                text.starts_with(".."),
                "the shim is a relative link: {text}"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A scoped package nested under a scoped package gets its shim in the
    // enclosing package's node_modules/.bin, while top-level scoped packages
    // share the root .bin.
    #[test]
    fn link_bins_scoped_nested_bin_dir() {
        let tmp = fresh_dir("linkbins-scoped");
        let nm = tmp.join("node_modules");
        let file = |rel: &str| {
            let path = nm.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
        };
        file("@t/b/bin/b.js");
        file("@s/a/node_modules/@t/b/bin/b-nested.js");
        file("@s/a/bin/a.js");

        let top_scoped = LockfileEntry {
            bin: Some(serde_json::json!({"a-cli": "bin/a.js"})),
            ..Default::default()
        };
        let top_tb = LockfileEntry {
            bin: Some(serde_json::json!({"b-cli": "bin/b.js"})),
            ..Default::default()
        };
        let nested_tb = LockfileEntry {
            bin: Some(serde_json::json!({"b-cli": "bin/b-nested.js"})),
            ..Default::default()
        };
        let packages: Vec<(&str, &LockfileEntry)> = vec![
            ("node_modules/@s/a", &top_scoped),
            ("node_modules/@s/a/node_modules/@t/b", &nested_tb),
            ("node_modules/@t/b", &top_tb),
        ];
        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&nm, &packages, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");

        let root_bin = nm.join(".bin");
        let nested_bin = nm.join("@s/a/node_modules/.bin");
        let shim_name = |n: &str| {
            if cfg!(windows) {
                format!("{n}.cmd")
            } else {
                n.to_string()
            }
        };
        assert!(root_bin.join(shim_name("a-cli")).is_file());
        assert!(root_bin.join(shim_name("b-cli")).is_file());
        assert!(
            nested_bin.join(shim_name("b-cli")).is_file(),
            "the nested scoped package's shim is in @s/a's node_modules/.bin"
        );
        assert!(!nested_bin.join(shim_name("a-cli")).exists());
        // Root b-cli points at the top-level @t/b; nested points at the copy.
        #[cfg(not(windows))]
        {
            let root_text = std::fs::read_link(root_bin.join("b-cli"))
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let nested_text = std::fs::read_link(nested_bin.join("b-cli"))
                .unwrap()
                .to_string_lossy()
                .into_owned();
            assert!(root_text.contains("b/bin/b.js"), "{root_text}");
            assert!(nested_text.contains("b-nested.js"), "{nested_text}");
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A name collision inside one .bin dir is first-wins by lockfile key,
    // independent of the order the packages are passed in: the earlier key's
    // shim is kept, and the later package does not overwrite it.
    #[test]
    fn link_bins_first_wins_collision_is_deterministic() {
        let tmp = fresh_dir("linkbins-collision");
        let nm = tmp.join("node_modules");
        let file = |rel: &str| {
            let path = nm.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
        };
        file("alpha/bin/alpha.js");
        file("beta/bin/beta.js");
        let alpha = LockfileEntry {
            bin: Some(serde_json::json!({"tool": "bin/alpha.js"})),
            ..Default::default()
        };
        let beta = LockfileEntry {
            bin: Some(serde_json::json!({"tool": "bin/beta.js"})),
            ..Default::default()
        };
        let forward: Vec<(&str, &LockfileEntry)> =
            vec![("node_modules/alpha", &alpha), ("node_modules/beta", &beta)];
        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&nm, &forward, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let bin = nm.join(".bin");
        #[cfg(windows)]
        let shim = std::fs::read_to_string(bin.join("tool.cmd")).unwrap();
        #[cfg(not(windows))]
        let shim = std::fs::read_link(bin.join("tool"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            shim.contains("alpha.js") && !shim.contains("beta.js"),
            "{shim}"
        );

        // Reverse the input order: the SAME winner (the earlier key, alpha).
        let reverse: Vec<(&str, &LockfileEntry)> =
            vec![("node_modules/beta", &beta), ("node_modules/alpha", &alpha)];
        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&nm, &reverse, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        #[cfg(windows)]
        let shim = std::fs::read_to_string(bin.join("tool.cmd")).unwrap();
        #[cfg(not(windows))]
        let shim = std::fs::read_link(bin.join("tool"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            shim.contains("alpha.js") && !shim.contains("beta.js"),
            "first-wins by lockfile key regardless of input order: {shim}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // Each `.bin` directory is handled on its own: when one directory's
    // create_dir_all fails (a plain FILE sits where the nested `node_modules`
    // dir would be), that directory warns and its shims are skipped, but the
    // root `.bin` shims are still created.
    #[test]
    fn link_bins_isolates_a_failing_bin_dir_from_the_others() {
        let tmp = fresh_dir("linkbins-isolated");
        let nm = tmp.join("node_modules");
        // A package nested under zeta needs `zeta/node_modules/.bin`, but
        // `zeta/node_modules` is a plain FILE, so create_dir_all fails there.
        std::fs::create_dir_all(nm.join("zeta")).unwrap();
        std::fs::write(nm.join("zeta/node_modules"), "not a directory").unwrap();
        // The root package's bin target is a real file; the nested package's
        // target cannot be created under a file.
        let alpha_bin = nm.join("alpha/bin/alpha.js");
        std::fs::create_dir_all(alpha_bin.parent().unwrap()).unwrap();
        std::fs::write(&alpha_bin, "#!/bin/sh\n").unwrap();
        let alpha = LockfileEntry {
            bin: Some(serde_json::json!({"alpha": "bin/alpha.js"})),
            ..Default::default()
        };
        let child = LockfileEntry {
            bin: Some(serde_json::json!({"child": "bin/child.js"})),
            ..Default::default()
        };
        let packages: Vec<(&str, &LockfileEntry)> = vec![
            ("node_modules/alpha", &alpha),
            ("node_modules/zeta/node_modules/child", &child),
        ];
        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&nm, &packages, &mut errors);

        let root_shim = nm
            .join(".bin")
            .join(if cfg!(windows) { "alpha.cmd" } else { "alpha" });
        assert!(
            root_shim.is_file(),
            "a failing nested .bin must not suppress the root .bin: {errors:?}"
        );
        assert!(
            errors.iter().any(|d| d.code == "OAM-PKG0005"
                && d.severity == Severity::Warning
                && d.message.contains("could not create")),
            "the failing .bin dir warns: {errors:?}"
        );
        assert!(
            !errors.iter().any(|d| d.message.contains("bin shim for")),
            "no per-shim warning for the skipped dir: {errors:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // Trust names a package: scripts run only when the directory's lockfile
    // name, the manifest's own name and a registry URL's path all agree.
    #[test]
    fn check_lifecycle_scripts_requires_matching_identity() {
        let tmp = fresh_dir("identity");
        let pkg = tmp.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"other","version":"1.0.0","scripts":{"postinstall":"echo hi"}}"#,
        )
        .unwrap();
        let scripts_ran_dir = tmp.join("node_modules").join(".oam").join("scripts-ran");
        let mut trust = crate::trust::TrustConfig::default();
        trust.add("p");
        trust.add("other");

        // Installed as "p" with no lockfile name: the manifest disagrees.
        let mut errors = Vec::new();
        assert!(
            check_lifecycle_scripts(
                &pkg,
                "p",
                "p",
                None,
                &scripts_ran_dir,
                &trust,
                false,
                false,
                &mut errors
            )
            .is_none()
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "OAM-PKG0007");
        assert!(errors[0].message.contains("names itself 'other'"));

        // Lockfile name agrees with the manifest, the registry path does not.
        let mut errors = Vec::new();
        assert!(
            check_lifecycle_scripts(
                &pkg,
                "p",
                "other",
                Some("https://registry.example.invalid/p/-/p-1.0.0.tgz"),
                &scripts_ran_dir,
                &trust,
                false,
                false,
                &mut errors,
            )
            .is_none()
        );
        assert_eq!(errors.len(), 1, "{errors:?}");

        // All three agree: the scripts are enqueued under the real name, and
        // the run-once marker stays keyed on the lockfile key.
        let mut errors = Vec::new();
        let pending = check_lifecycle_scripts(
            &pkg,
            "p",
            "other",
            Some("https://registry.example.invalid/other/-/other-1.0.0.tgz"),
            &scripts_ran_dir,
            &trust,
            false,
            false,
            &mut errors,
        )
        .expect("consistent identity and trusted");
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(pending.pkg_name, "other");
        assert_eq!(
            pending.marker_path,
            script_marker_path(&scripts_ran_dir, "p")
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolved_url_names_reads_the_registry_path() {
        let base = "https://registry.example.invalid";
        assert!(resolved_url_names(
            &format!("{base}/foo/-/foo-1.0.0.tgz"),
            "foo"
        ));
        assert!(resolved_url_names(
            &format!("{base}/@s/foo/-/foo-1.0.0.tgz"),
            "@s/foo"
        ));
        assert!(resolved_url_names(
            &format!("{base}/@s%2Ffoo/-/foo-1.0.0.tgz"),
            "@s/foo"
        ));
        assert!(!resolved_url_names(
            &format!("{base}/bar/-/bar-1.0.0.tgz"),
            "foo"
        ));
        assert!(!resolved_url_names(
            &format!("{base}/xfoo/-/xfoo-1.0.0.tgz"),
            "foo"
        ));
        // No registry marker: nothing to compare.
        assert!(resolved_url_names(
            &format!("{base}/tarballs/anything.tgz"),
            "foo"
        ));
    }

    // A script's own double quotes reach the shell as written, on both
    // platforms (cmd.exe gets the line verbatim, not C-runtime-escaped).
    #[test]
    fn run_one_script_passes_double_quotes_through() {
        let tmp = fresh_dir("script-quotes");
        run_one_script(
            "echo \"a b\" > marker.txt",
            "postinstall",
            &tmp,
            &[tmp.join("node_modules").join(".bin")],
        )
        .unwrap();
        let got = std::fs::read_to_string(tmp.join("marker.txt")).unwrap();
        assert!(got.contains("a b"), "{got:?}");
        assert!(!got.contains('\\'), "{got:?}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `script_bin_dirs` walks from the package directory up to the
    /// filesystem root, nearest first, and includes only directories that
    /// exist -- the project root is not a stop (npm's set-path.js does not
    /// stop there either).
    #[test]
    fn script_bin_dirs_walks_up_from_the_package_nearest_first() {
        let tmp = fresh_dir("script-bin-dirs");
        let nm = tmp.join("node_modules");
        let pkg = nm.join("zeta/node_modules/tool");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::create_dir_all(nm.join(".bin")).unwrap();
        let nested_bin = nm.join("zeta/node_modules/.bin");
        std::fs::create_dir_all(&nested_bin).unwrap();
        // No `.bin` at the pkg level or under zeta.

        let dirs = script_bin_dirs(&pkg);
        assert_eq!(dirs, vec![nested_bin.clone(), nm.join(".bin")]);
        // A top-level package starts at the root .bin.
        let top = nm.join("alpha");
        std::fs::create_dir_all(&top).unwrap();
        let top_dirs = script_bin_dirs(&top);
        assert_eq!(top_dirs[0], nm.join(".bin"));
        // No `.bin` exists above the temp dir, so nothing else is added.
        assert_eq!(top_dirs, vec![nm.join(".bin")]);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A package nested under `node_modules/zeta` has its nested dependency's
    /// bin on PATH during its lifecycle script (and invokes it), while a
    /// top-level package does not inherit the nested `.bin`.
    ///
    /// Unix: the nested dep's shim is a symlink in `zeta/node_modules/.bin`
    /// and the script runs it. Windows: the `.cmd` shim in the same directory.
    #[test]
    fn lifecycle_script_of_a_nested_package_finds_its_nested_deps_bin() {
        let tmp = fresh_dir("nested-script-path");
        let nm = tmp.join("node_modules");
        // Nested dep `semver` (with a bin) under zeta.
        let semver_pkg = nm.join("zeta/node_modules/semver");
        std::fs::create_dir_all(semver_pkg.join("bin")).unwrap();
        std::fs::write(
            semver_pkg.join("package.json"),
            r#"{"name":"semver","version":"1.0.0","bin":{"semver-cli":"bin/semver.js"}}"#,
        )
        .unwrap();
        std::fs::write(
            semver_pkg.join("bin/semver.js"),
            "#!/usr/bin/env node\nrequire('fs').writeFileSync('semver-ran.txt', 'yes');\n",
        )
        .unwrap();
        // zeta itself, nested-depped on semver, with a postinstall calling it.
        let zeta_pkg = nm.join("zeta");
        std::fs::create_dir_all(&zeta_pkg).unwrap();
        std::fs::write(
            zeta_pkg.join("package.json"),
            r#"{"name":"zeta","version":"1.0.0","scripts":{"postinstall":"semver-cli"}}"#,
        )
        .unwrap();
        let top_pkg = nm.join("alpha");
        std::fs::create_dir_all(&top_pkg).unwrap();
        std::fs::write(
            top_pkg.join("package.json"),
            r#"{"name":"alpha","version":"1.0.0"}"#,
        )
        .unwrap();

        let zeta = LockfileEntry {
            bin: None,
            ..Default::default()
        };
        let semver = LockfileEntry {
            bin: Some(serde_json::json!({"semver-cli": "bin/semver.js"})),
            ..Default::default()
        };
        let packages: Vec<(&str, &LockfileEntry)> = vec![
            ("node_modules/zeta", &zeta),
            ("node_modules/zeta/node_modules/semver", &semver),
        ];
        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&nm, &packages, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let nested_shim = nm.join("zeta/node_modules/.bin").join(if cfg!(windows) {
            "semver-cli.cmd"
        } else {
            "semver-cli"
        });
        assert!(nested_shim.is_file(), "{nested_shim:?}");

        let scripts_ran = nm.join(".oam/scripts-ran");
        let pending = vec![PendingScripts {
            pkg_dir: zeta_pkg.clone(),
            pkg_name: "zeta".to_string(),
            scripts: vec![("postinstall", "semver-cli".to_string())],
            marker_path: script_marker_path(&scripts_ran, "node_modules/zeta"),
            is_optional: false,
        }];
        let mut errors = Vec::new();
        run_lifecycle_scripts(&pending, false, &mut errors);
        // The shim runs the script with `node`; if node is missing from this
        // host's PATH that is an environment issue, not a PATH-wiring one --
        // assert the wiring through the error message in that case.
        if errors.is_empty() {
            assert!(
                zeta_pkg.join("semver-ran.txt").is_file(),
                "the nested dep's bin ran inside zeta's postinstall"
            );
        } else {
            let msg = &errors[0].message;
            assert!(
                !msg.contains("semver-cli: not found")
                    && !msg.contains("'semver-cli' is not recognized"),
                "the nested bin must be found on PATH; got: {msg}"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A package's lifecycle script sees the nearest `.bin` FIRST and the
    /// root `.bin` after it (and the ambient PATH after both), as npm does.
    #[test]
    fn script_bin_dirs_are_prepended_nearest_first_to_path() {
        let tmp = fresh_dir("script-path-order");
        let nm = tmp.join("node_modules");
        let pkg = nm.join("zeta");
        let nested_bin = nm.join("zeta/node_modules/.bin");
        std::fs::create_dir_all(&nested_bin).unwrap();
        std::fs::create_dir_all(nm.join(".bin")).unwrap();
        std::fs::create_dir_all(&pkg).unwrap();
        let dirs = script_bin_dirs(&pkg);
        assert_eq!(dirs, vec![nested_bin, nm.join(".bin")]);
        // Prepending via join_paths keeps the order (the first entry wins).
        let mut paths = dirs.clone();
        paths.push(PathBuf::from("/ambient/bin"));
        let joined = std::env::join_paths(&paths).unwrap();
        let back: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(back, paths);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A nested package's lifecycle script that invokes a command present in
    /// BOTH the nested and the root `.bin` runs the NESTED one: the nearest
    /// directory on PATH wins, as npm's set-path.js order gives it.
    #[test]
    fn lifecycle_script_prefers_the_nearest_bin_over_the_root_bin() {
        let tmp = fresh_dir("nested-shadow");
        let nm = tmp.join("node_modules");
        // Two `tool` packages: one nested under zeta, one at the root. Each
        // writes a different marker into the script's cwd when run.
        let marker_script = |which: &str| {
            format!("#!/usr/bin/env node\nrequire('fs').writeFileSync('which.txt', '{which}');\n")
        };
        let nested_tool = nm.join("zeta/node_modules/tool");
        std::fs::create_dir_all(nested_tool.join("bin")).unwrap();
        std::fs::write(
            nested_tool.join("package.json"),
            r#"{"name":"tool","version":"2.0.0","bin":{"tool":"bin/tool.js"}}"#,
        )
        .unwrap();
        std::fs::write(nested_tool.join("bin/tool.js"), marker_script("nested")).unwrap();
        let root_tool = nm.join("tool");
        std::fs::create_dir_all(root_tool.join("bin")).unwrap();
        std::fs::write(
            root_tool.join("package.json"),
            r#"{"name":"tool","version":"1.0.0","bin":{"tool":"bin/tool.js"}}"#,
        )
        .unwrap();
        std::fs::write(root_tool.join("bin/tool.js"), marker_script("root")).unwrap();
        let zeta_pkg = nm.join("zeta");
        std::fs::write(
            zeta_pkg.join("package.json"),
            r#"{"name":"zeta","version":"1.0.0","scripts":{"postinstall":"tool"}}"#,
        )
        .unwrap();

        let nested_entry = LockfileEntry {
            bin: Some(serde_json::json!({"tool": "bin/tool.js"})),
            ..Default::default()
        };
        let root_entry = LockfileEntry {
            bin: Some(serde_json::json!({"tool": "bin/tool.js"})),
            ..Default::default()
        };
        let zeta = LockfileEntry::default();
        let packages: Vec<(&str, &LockfileEntry)> = vec![
            ("node_modules/zeta", &zeta),
            ("node_modules/zeta/node_modules/tool", &nested_entry),
            ("node_modules/tool", &root_entry),
        ];
        let mut errors: Vec<Diagnostic> = Vec::new();
        link_bins(&nm, &packages, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let shim_name = |n: &str| {
            if cfg!(windows) {
                format!("{n}.cmd")
            } else {
                n.to_string()
            }
        };
        assert!(nm.join(".bin").join(shim_name("tool")).is_file());
        assert!(
            nm.join("zeta/node_modules/.bin")
                .join(shim_name("tool"))
                .is_file()
        );

        let scripts_ran = nm.join(".oam/scripts-ran");
        let pending = vec![PendingScripts {
            pkg_dir: zeta_pkg.clone(),
            pkg_name: "zeta".to_string(),
            scripts: vec![("postinstall", "tool".to_string())],
            marker_path: script_marker_path(&scripts_ran, "node_modules/zeta"),
            is_optional: false,
        }];
        let mut errors = Vec::new();
        run_lifecycle_scripts(&pending, false, &mut errors);
        if errors.is_empty() {
            let which = std::fs::read_to_string(zeta_pkg.join("which.txt")).unwrap();
            assert_eq!(which, "nested", "the nearest .bin's command must win");
        } else {
            // Same environment caveat as the nested-PATH test: a host without
            // `node` on PATH is not a PATH-ordering failure.
            let msg = &errors[0].message;
            assert!(
                !msg.contains("tool: not found") && !msg.contains("'tool' is not recognized"),
                "the nested bin must be found on PATH; got: {msg}"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `script_bin_dirs` does not stop at the project root: a `.bin` in an
    /// outer `node_modules` above the project still lands on the list, after
    /// the project's own directories.
    #[test]
    fn script_bin_dirs_includes_an_ancestor_bin_above_the_project_root() {
        let tmp = fresh_dir("script-ancestor-bin");
        let outer_bin = tmp.join("outer/node_modules/.bin");
        std::fs::create_dir_all(&outer_bin).unwrap();
        let project = tmp.join("outer/proj");
        let pkg = project.join("node_modules/a");
        std::fs::create_dir_all(&pkg).unwrap();
        let project_bin = project.join("node_modules/.bin");
        std::fs::create_dir_all(&project_bin).unwrap();

        let dirs = script_bin_dirs(&pkg);
        assert_eq!(
            dirs,
            vec![project_bin.clone(), outer_bin.clone()],
            "{dirs:?}"
        );
        let outer_pos = dirs
            .iter()
            .position(|d| d == &outer_bin)
            .expect("the ancestor .bin is on the list");
        let project_pos = dirs
            .iter()
            .position(|d| d == &project_bin)
            .expect("the project's .bin is on the list");
        assert!(
            outer_pos > project_pos,
            "the ancestor .bin comes AFTER the project ones: {dirs:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // Two copies of one package (top-level and nested) keep separate
    // run-once stamps: the top-level copy's stamp does not stand in for a
    // nested copy whose scripts never ran.
    #[test]
    fn nested_copy_of_a_package_has_its_own_scripts_ran_stamp() {
        let tmp = fresh_dir("nested-stamp");
        let lockfile = r#"{
            "name": "stamps",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "stamps", "version": "1.0.0"},
                "node_modules/esbuild": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/esbuild/-/esbuild-1.0.0.tgz"
                },
                "node_modules/vite": {
                    "version": "1.0.0",
                    "resolved": "https://registry.example.invalid/vite/-/vite-1.0.0.tgz"
                },
                "node_modules/vite/node_modules/esbuild": {
                    "version": "0.9.0",
                    "resolved": "https://registry.example.invalid/esbuild/-/esbuild-0.9.0.tgz"
                }
            }
        }"#;
        std::fs::write(tmp.join("package-lock.json"), lockfile).unwrap();
        std::fs::create_dir_all(tmp.join(".oam")).unwrap();
        std::fs::write(
            tmp.join(".oam").join("trust.json"),
            r#"{"packages":["esbuild"]}"#,
        )
        .unwrap();
        // All three are already extracted at the lockfile's versions (the
        // warm path: nothing is fetched).
        let nm = tmp.join("node_modules");
        let manifest = |rel: &str, json: &str| {
            let dir = nm.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), json).unwrap();
        };
        let script = r#""scripts":{"postinstall":"echo ran > ran.txt"}"#;
        manifest(
            "esbuild",
            &format!(r#"{{"name":"esbuild","version":"1.0.0",{script}}}"#),
        );
        manifest("vite", r#"{"name":"vite","version":"1.0.0"}"#);
        manifest(
            "vite/node_modules/esbuild",
            &format!(r#"{{"name":"esbuild","version":"0.9.0",{script}}}"#),
        );
        // A prior run ran the TOP-LEVEL copy's scripts only.
        let scripts_ran_dir = nm.join(".oam").join("scripts-ran");
        std::fs::create_dir_all(&scripts_ran_dir).unwrap();
        std::fs::write(scripts_ran_dir.join("esbuild"), b"").unwrap();

        match install(&tmp, true, false) {
            Ok(InstallOutcome::Complete(summary)) => assert_eq!(summary.packages_installed, 3),
            other => panic!("expected Ok(Complete(_)); got {other:?}"),
        }
        assert!(
            nm.join("vite/node_modules/esbuild/ran.txt").is_file(),
            "the nested copy's scripts never ran, so they run now"
        );
        assert!(
            !nm.join("esbuild/ran.txt").exists(),
            "the top-level copy's scripts already ran"
        );
        assert!(scripts_ran_dir.join("vite+node_modules+esbuild").is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A tar header's mode reaches the file without setuid/setgid/sticky or
    // group/other write, and always readable and owner-writable.
    #[test]
    fn tarball_file_mode_keeps_only_plain_permission_bits() {
        assert_eq!(tarball_file_mode(0o644), 0o644);
        assert_eq!(tarball_file_mode(0o755), 0o755);
        assert_eq!(tarball_file_mode(0o4755), 0o755);
        assert_eq!(tarball_file_mode(0o7777), 0o755);
        assert_eq!(tarball_file_mode(0o000), 0o644);
        assert_eq!(tarball_file_mode(0o666), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn extract_tarball_drops_setuid_and_keeps_owner_access() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let mut builder = tar::Builder::new(Vec::new());
        for (path, mode) in [("package/suid.sh", 0o4755), ("package/locked.txt", 0o000)] {
            let content = b"x";
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_path(path).unwrap();
            header.set_mode(mode);
            header.set_cksum();
            builder.append(&header, &content[..]).unwrap();
        }
        let tar_data = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar_data).unwrap();
        let gz_data = gz.finish().unwrap();

        let tmp = fresh_dir("modes");
        extract_tarball(&gz_data, &tmp).unwrap();
        let mode = |name: &str| {
            std::fs::metadata(tmp.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("suid.sh"), 0o755);
        assert_eq!(mode("locked.txt"), 0o644);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A failed phase ends that package's lifecycle: no postinstall after a
    // failed preinstall, one OAM-PKG0009, and no run-once stamp.
    #[test]
    fn run_lifecycle_scripts_stops_a_package_at_its_first_failed_phase() {
        let tmp = fresh_dir("phase-stop");
        let nm = tmp.join("node_modules");
        let pkg_dir = nm.join("p");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let stamp = script_marker_path(&nm.join(".oam").join("scripts-ran"), "node_modules/p");
        // `exit 1` and `echo ... > file` work under both `sh -c` and `cmd /C`.
        let pending = vec![PendingScripts {
            pkg_dir: pkg_dir.clone(),
            pkg_name: "p".to_string(),
            scripts: vec![
                ("preinstall", "exit 1".to_string()),
                ("postinstall", "echo ran > post.txt".to_string()),
            ],
            marker_path: stamp.clone(),
            is_optional: false,
        }];
        let mut errors = Vec::new();
        run_lifecycle_scripts(&pending, false, &mut errors);

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "OAM-PKG0009");
        assert!(
            errors[0].message.contains("preinstall"),
            "{}",
            errors[0].message
        );
        assert!(
            !pkg_dir.join("post.txt").exists(),
            "postinstall must not run"
        );
        assert!(!stamp.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A failed script on an OPTIONAL package is a WARNING, so the install
    /// still succeeds -- npm treats an optional dependency's install as
    /// best-effort end to end, and a failed optional FETCH was already
    /// tolerated (see `install()`); a failed optional SCRIPT used to be an
    /// Error, which made the two halves disagree.
    #[test]
    fn a_failed_optional_script_is_a_warning_not_an_error() {
        let tmp = fresh_dir("optional-script-failure");
        let nm = tmp.join("node_modules");
        let pkg_dir = nm.join("opt");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let stamp = script_marker_path(&nm.join(".oam").join("scripts-ran"), "node_modules/opt");
        let pending = vec![PendingScripts {
            pkg_dir: pkg_dir.clone(),
            pkg_name: "opt".to_string(),
            scripts: vec![("postinstall", "exit 1".to_string())],
            marker_path: stamp.clone(),
            is_optional: true,
        }];
        let mut errors = Vec::new();
        run_lifecycle_scripts(&pending, false, &mut errors);

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "OAM-PKG0009");
        assert_eq!(
            errors[0].severity,
            Severity::Warning,
            "an optional package's failed script must not fail the command"
        );
        assert!(
            errors[0].message.contains("optional"),
            "and the message says why it is not fatal: {}",
            errors[0].message
        );
        // No marker: a later warm install re-attempts it.
        assert!(!stamp.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// An optional package's failed script stops neither the install nor the
    /// packages after it.
    ///
    /// The single-package case is already pinned above
    /// (`a_failed_optional_script_is_a_warning_not_an_error`); what that test
    /// cannot show is the CONSEQUENCE, because with one package there is
    /// nothing left to continue to. Here a required package is queued behind
    /// the failing optional one, so the pass continuing is observable: the
    /// required package's script still runs and still gets its run-once
    /// stamp, and the only diagnostic is the optional package's Warning. Read
    /// off the diagnostics alone this would be ambiguous -- an Error and a
    /// Warning look equally "reported" -- which is why the assertion is on
    /// what ran, not just on what was said.
    #[test]
    fn an_optional_entrys_failed_script_does_not_fail_the_install() {
        let tmp = fresh_dir("optional-script-continues");
        let nm = tmp.join("node_modules");
        let scripts_ran_dir = nm.join(".oam").join("scripts-ran");
        let optional_dir = nm.join("fsevents");
        let required_dir = nm.join("after");
        std::fs::create_dir_all(&optional_dir).unwrap();
        std::fs::create_dir_all(&required_dir).unwrap();

        let optional_stamp = script_marker_path(&scripts_ran_dir, "node_modules/fsevents");
        let required_stamp = script_marker_path(&scripts_ran_dir, "node_modules/after");
        let pending = vec![
            PendingScripts {
                pkg_dir: optional_dir,
                pkg_name: "fsevents".to_string(),
                // `exit 1` works under both `sh -c` and `cmd /C`.
                scripts: vec![("postinstall", "exit 1".to_string())],
                marker_path: optional_stamp.clone(),
                is_optional: true,
            },
            PendingScripts {
                pkg_dir: required_dir.clone(),
                pkg_name: "after".to_string(),
                scripts: vec![("postinstall", "echo ran > ran.txt".to_string())],
                marker_path: required_stamp.clone(),
                is_optional: false,
            },
        ];
        let mut errors = Vec::new();
        run_lifecycle_scripts(&pending, false, &mut errors);

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "OAM-PKG0009");
        assert_eq!(
            errors[0].severity,
            Severity::Warning,
            "the optional package's failure must not make the install fail"
        );
        assert!(
            errors[0].message.contains("fsevents") && errors[0].message.contains("optional"),
            "and the diagnostic names the package and why it is not fatal: {}",
            errors[0].message
        );
        // The install continued: the next package's script ran and stamped.
        assert!(
            required_dir.join("ran.txt").is_file(),
            "a failure in an optional package must not skip the packages after it"
        );
        assert!(
            required_stamp.is_file(),
            "and its run-once stamp is written"
        );
        assert!(
            !optional_stamp.exists(),
            "the optional package gets no stamp, so a warm install re-attempts it"
        );

        // A required package's failure is the contrast that makes the above
        // mean something: the same failure shape, an Error severity.
        let mut errors = Vec::new();
        run_lifecycle_scripts(
            &[PendingScripts {
                pkg_dir: nm.join("required"),
                pkg_name: "required".to_string(),
                scripts: vec![("postinstall", "exit 1".to_string())],
                marker_path: script_marker_path(&scripts_ran_dir, "node_modules/required"),
                is_optional: false,
            }],
            false,
            &mut errors,
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].severity, Severity::Error);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // A bin target that does not exist yet (a postinstall generates it) still
    // gets a relative shim path: the missing tail is appended to the
    // canonical form of the part that exists.
    #[test]
    fn pathdiff_is_relative_for_a_target_that_does_not_exist_yet() {
        let tmp = fresh_dir("pathdiff-missing");
        let nm = tmp.join("node_modules");
        std::fs::create_dir_all(nm.join(".bin")).unwrap();
        std::fs::create_dir_all(nm.join("pkg")).unwrap();
        let base = std::fs::canonicalize(nm.join(".bin")).unwrap();

        let missing = nm.join("pkg").join("bin").join("gen.js");
        let want: PathBuf = ["..", "pkg", "bin", "gen.js"].iter().collect();
        assert_eq!(pathdiff(&missing, &base), want);

        // An existing target gives the same shape.
        std::fs::write(nm.join("pkg").join("main.js"), "").unwrap();
        let want: PathBuf = ["..", "pkg", "main.js"].iter().collect();
        assert_eq!(pathdiff(&nm.join("pkg").join("main.js"), &base), want);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn status_is_transient_retries_only_what_can_change() {
        use reqwest::StatusCode;
        for final_status in [404, 401, 403, 410] {
            assert!(!status_is_transient(
                StatusCode::from_u16(final_status).unwrap()
            ));
        }
        for transient in [408, 429, 500, 502, 503] {
            assert!(status_is_transient(
                StatusCode::from_u16(transient).unwrap()
            ));
        }
    }

    // A 404 is the registry's final answer: one request, no retries.
    #[test]
    fn tarball_download_does_not_retry_a_404() {
        use std::io::{Read, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&served);
        let server = std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { break };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match conn.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => break,
                    }
                }
                if head.is_empty() {
                    // The test's wake-up connection: stop serving.
                    break;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = conn.write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let url = format!("http://127.0.0.1:{port}/missing/-/missing-1.0.0.tgz");
        let err = download_with_retry(&rt, &client, &url, 3).unwrap_err();
        drop(std::net::TcpStream::connect(("127.0.0.1", port)).unwrap());
        server.join().unwrap();
        assert!(err.contains("404"), "{err}");
        assert_eq!(served.load(Ordering::SeqCst), 1);
    }

    /// More wanted tarballs than [`PREFETCH_CONCURRENCY`]: the window refills
    /// as `take` consumes results, including the path where the requested
    /// index is ALREADY in `ready` (the refill that spawns must still run on
    /// the runtime -- `JoinSet::spawn` outside `block_on` panics).
    ///
    /// Determinism comes from a latch rather than a sleep: the server holds
    /// p0's response until it has written the responses for p1..p7 (the rest
    /// of the first window), so p0 necessarily lands last and `take(0)`
    /// leaves the others in `ready`; `take(1)` then takes the refill branch.
    /// The overlap is proven by the server seeing the whole window in flight
    /// at once (8 requests, p0 blocked on the latch), and the bound is
    /// asserted CLIENT-side after every take -- the server-side peak includes
    /// the wake-up connection and is not the thing the window promises.
    #[test]
    fn prefetch_refills_the_window_deterministically_and_stays_bounded() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Condvar, Mutex};

        let count = PREFETCH_CONCURRENCY + 4;
        let body = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.p = true;\n"),
        ]);
        let integrity = sri_of(&body);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peak = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        // (number of non-p0 responses written, condvar waking p0's handler)
        let answered: Arc<(Mutex<usize>, Condvar)> = Arc::new((Mutex::new(0), Condvar::new()));
        let (inflight_srv, peak_srv) = (Arc::clone(&in_flight), Arc::clone(&peak));
        let answered_srv = Arc::clone(&answered);
        let body_srv = body.clone();
        let server = std::thread::spawn(move || {
            for conn in listener.incoming().take(count + 1) {
                let Ok(mut conn) = conn else { break };
                let current = inflight_srv.fetch_add(1, Ordering::SeqCst) + 1;
                peak_srv.fetch_max(current, Ordering::SeqCst);
                let inf = Arc::clone(&inflight_srv);
                let body_srv = body_srv.clone();
                let answered = Arc::clone(&answered_srv);
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        match conn.read(&mut byte) {
                            Ok(1) => head.push(byte[0]),
                            _ => break,
                        }
                    }
                    if head.is_empty() {
                        // The wake-up connection that ends the accept loop.
                        inf.fetch_sub(1, Ordering::SeqCst);
                        return;
                    }
                    let is_p0 = head.starts_with(b"GET /p0 ");
                    if is_p0 {
                        // Hold p0 until the rest of the first window has been
                        // answered, so its result arrives last.
                        let (lock, cvar) = &*answered;
                        let mut done = lock.lock().unwrap();
                        while *done < PREFETCH_CONCURRENCY - 1 {
                            done = cvar.wait(done).unwrap();
                        }
                    }
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body_srv.len()
                    );
                    let _ = conn.write_all(&body_srv);
                    if !is_p0 {
                        let (lock, cvar) = &*answered;
                        let mut done = lock.lock().unwrap();
                        *done += 1;
                        cvar.notify_all();
                    }
                    inf.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        let project = fresh_dir("prefetch-window");
        let entries: Vec<LockfileEntry> = (0..count)
            .map(|i| LockfileEntry {
                name: None,
                version: Some("1.0.0".to_string()),
                resolved: Some(format!("http://127.0.0.1:{port}/p{i}")),
                integrity: Some(integrity.clone()),
                bin: None,
                link: false,
                optional: false,
                extraneous: false,
                os: None,
                cpu: None,
                libc: None,
            })
            .collect();
        let keys: Vec<String> = (0..count).map(|i| format!("node_modules/p{i}")).collect();
        let names: Vec<String> = (0..count).map(|i| format!("p{i}")).collect();
        let plan: Vec<(&str, &str, &LockfileEntry)> = (0..count)
            .map(|i| (keys[i].as_str(), names[i].as_str(), &entries[i]))
            .collect();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let mut prefetch = Prefetch::new(&client, None, &plan, &project);
        let mut got: Vec<Option<Result<Vec<u8>, String>>> = Vec::with_capacity(count);
        for i in 0..count {
            got.push(prefetch.take(&rt, i));
            assert!(
                prefetch.joins.len() + prefetch.ready.len() <= PREFETCH_CONCURRENCY,
                "after take({i}) the window is bounded: joins {} + ready {} <= {PREFETCH_CONCURRENCY}",
                prefetch.joins.len(),
                prefetch.ready.len()
            );
        }
        // Wake the accept loop (its `.take(count + 1)` ends on this) and join.
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();

        for (i, slot) in got.iter().enumerate() {
            assert!(
                matches!(slot.as_ref(), Some(Ok(v)) if v == &body),
                "entry {i} carries the tarball bytes: {:?}",
                slot.as_ref().map(|r| r.as_ref().map(|v| v.len()))
            );
        }
        assert!(
            peak.load(Ordering::SeqCst) >= 2,
            "the window overlapped downloads (peak in flight {})",
            peak.load(Ordering::SeqCst)
        );
        let _ = std::fs::remove_dir_all(&project);
    }

    // ── Prefetch / download tests against a loopback server ─────────────

    /// A lockfile entry pointing at `resolved` with `integrity` -- the shape
    /// every test in this block builds its plan from.
    fn test_entry(resolved: String, integrity: Option<String>) -> LockfileEntry {
        LockfileEntry {
            name: None,
            version: Some("1.0.0".to_string()),
            resolved: Some(resolved),
            integrity,
            bin: None,
            link: false,
            optional: false,
            extraneous: false,
            os: None,
            cpu: None,
            libc: None,
        }
    }

    /// A loopback HTTP server for the prefetch/download tests.
    ///
    /// Each request is answered on its own thread by `answer(path, n)`,
    /// where `n` is the 1-based count of requests to that path; the returned
    /// `(status, body)` becomes the response. The accept loop ends on a
    /// connection that sends nothing -- what [`Loopback::stop`] does.
    struct Loopback {
        port: u16,
        requests: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl Loopback {
        fn start(answer: impl Fn(&str, usize) -> (u16, Vec<u8>) + Send + Sync + 'static) -> Self {
            use std::io::{Read, Write};
            use std::sync::{Arc, Mutex};

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests: Arc<Mutex<std::collections::HashMap<String, usize>>> =
                Arc::new(Mutex::new(std::collections::HashMap::new()));
            let requests_srv = Arc::clone(&requests);
            let answer = Arc::new(answer);
            let join = std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(mut conn) = conn else { break };
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        match conn.read(&mut byte) {
                            Ok(1) => head.push(byte[0]),
                            _ => break,
                        }
                    }
                    if head.is_empty() {
                        // The wake-up connection.
                        break;
                    }
                    let path = String::from_utf8_lossy(&head)
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let n = {
                        let mut counts = requests_srv.lock().unwrap();
                        let c = counts.entry(path.clone()).or_insert(0);
                        *c += 1;
                        *c
                    };
                    let answer = Arc::clone(&answer);
                    std::thread::spawn(move || {
                        let (status, body) = answer(&path, n);
                        let reason = match status {
                            200 => "OK",
                            404 => "Not Found",
                            503 => "Service Unavailable",
                            _ => "Status",
                        };
                        let _ = write!(
                            conn,
                            "HTTP/1.1 {status} {reason}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = conn.write_all(&body);
                    });
                }
            });
            Self {
                port,
                requests,
                join: Some(join),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.port)
        }

        fn count(&self, path: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .get(path)
                .copied()
                .unwrap_or(0)
        }

        fn total(&self) -> usize {
            self.requests.lock().unwrap().values().sum()
        }

        /// Never-returning `start` for a test that only needs
        /// `has_in`/`take` answers: kept unused-free by `stop`.
        fn stop(&mut self) {
            let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    #[test]
    fn prefetch_skips_a_cache_hit_index_mid_plan_and_keeps_later_results() {
        let body = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.p = true;\n"),
        ]);
        let integrity = sri_of(&body);
        // Index 1 is a different package (its own bytes and integrity), so
        // its cache hit does not also cover 0 and 2.
        let cached_body = tarball_of(&[
            (
                "package/package.json",
                r#"{"name":"cached","version":"1.0.0"}"#,
            ),
            ("package/index.js", "exports.cached = true;\n"),
        ]);
        let cached_integrity = sri_of(&cached_body);
        let body_srv = body.clone();
        let mut server = Loopback::start(move |_path, _n| (200, body_srv.clone()));

        let cache_dir = fresh_dir("prefetch-cache-hit").join("tarballs");
        crate::tarball_cache::put_in(
            &cache_dir,
            &cached_integrity,
            &cached_body,
            verify_integrity,
        );

        let project = fresh_dir("prefetch-cache-hit-project");
        let entries: Vec<LockfileEntry> = (0..3)
            .map(|i| {
                let sri = if i == 1 {
                    cached_integrity.clone()
                } else {
                    integrity.clone()
                };
                test_entry(server.url(&format!("/p{i}")), Some(sri))
            })
            .collect();
        let plan: Vec<(&str, &str, &LockfileEntry)> = vec![
            ("node_modules/p0", "p0", &entries[0]),
            ("node_modules/p1", "p1", &entries[1]),
            ("node_modules/p2", "p2", &entries[2]),
        ];
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let mut prefetch = Prefetch::new(&client, Some(&cache_dir), &plan, &project);
        let got: Vec<_> = (0..3).map(|i| prefetch.take(&rt, i)).collect();
        server.stop();

        assert!(
            matches!(got[0].as_ref(), Some(Ok(v)) if v == &body),
            "index 0 carries the tarball bytes: {:?}",
            got[0]
        );
        assert!(
            got[1].is_none(),
            "index 1 is a cache hit, left to the serial path: {:?}",
            got[1]
        );
        assert!(
            matches!(got[2].as_ref(), Some(Ok(v)) if v == &body),
            "index 2 still carries the tarball bytes: {:?}",
            got[2]
        );
        assert_eq!(server.count("/p0"), 1, "index 0 was fetched");
        assert_eq!(server.count("/p1"), 0, "the cached index was never fetched");
        assert_eq!(server.count("/p2"), 1, "index 2 was fetched");
        assert_eq!(server.total(), 2, "the server saw exactly two requests");
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn prefetch_integrity_mismatch_is_an_error_and_stores_nothing() {
        let genuine = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.genuine = true;\n"),
        ]);
        let served = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"9.9.9"}"#),
            ("package/index.js", "exports.tampered = true;\n"),
        ]);
        let integrity = sri_of(&genuine);
        let served_srv = served.clone();
        let mut server = Loopback::start(move |_path, _n| (200, served_srv.clone()));

        let cache_dir = fresh_dir("prefetch-mismatch").join("tarballs");
        let project = fresh_dir("prefetch-mismatch-project");
        let entry = test_entry(server.url("/p0"), Some(integrity.clone()));
        let plan = [("node_modules/p0", "p0", &entry)];
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let mut prefetch = Prefetch::new(&client, Some(&cache_dir), &plan, &project);
        let got = prefetch.take(&rt, 0);
        server.stop();

        let msg = match got {
            Some(Err(msg)) => msg,
            other => panic!("expected Some(Err(...)) for a mismatched tarball, got {other:?}"),
        };
        assert!(
            msg.contains("integrity"),
            "the error names the integrity check: {msg}"
        );
        assert!(
            !crate::tarball_cache::has_in(&cache_dir, &integrity),
            "a tarball that fails verification must not land in the cache"
        );
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn prefetch_isolates_a_failure_before_the_last_index() {
        let body = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.p = true;\n"),
        ]);
        let integrity = sri_of(&body);
        let body_srv = body.clone();
        let mut server = Loopback::start(move |path, _n| {
            if path == "/p1" {
                (404, Vec::new())
            } else {
                (200, body_srv.clone())
            }
        });
        let project = fresh_dir("prefetch-mid-failure");
        let entries: Vec<LockfileEntry> = (0..3)
            .map(|i| test_entry(server.url(&format!("/p{i}")), Some(integrity.clone())))
            .collect();
        let plan: Vec<(&str, &str, &LockfileEntry)> = vec![
            ("node_modules/p0", "p0", &entries[0]),
            ("node_modules/p1", "p1", &entries[1]),
            ("node_modules/p2", "p2", &entries[2]),
        ];
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let mut prefetch = Prefetch::new(&client, None, &plan, &project);
        let got: Vec<_> = (0..3).map(|i| prefetch.take(&rt, i)).collect();
        server.stop();

        assert!(
            matches!(got[0].as_ref(), Some(Ok(v)) if v == &body),
            "index 0 succeeds: {:?}",
            got[0]
        );
        assert!(
            got[1]
                .as_ref()
                .is_some_and(|r| r.as_ref().is_err_and(|e| e.contains("404"))),
            "index 1 carries its own 404 error: {:?}",
            got[1]
        );
        assert!(
            matches!(got[2].as_ref(), Some(Ok(v)) if v == &body),
            "index 2 succeeds after the failure: {:?}",
            got[2]
        );
        let _ = std::fs::remove_dir_all(&project);
    }

    #[test]
    fn download_async_with_retry_retries_transient_status_and_stops_on_404() {
        let body = b"the flaky tarball bytes".to_vec();
        let body_srv = body.clone();
        let mut server = Loopback::start(move |path, n| match path {
            "/flaky" => {
                if n <= 2 {
                    (503, Vec::new())
                } else {
                    (200, body_srv.clone())
                }
            }
            "/missing" => (404, Vec::new()),
            "/always503" => (503, Vec::new()),
            _ => (404, Vec::new()),
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();

        // The retry sleep is real time here (tokio's `test-util` is off), so
        // this test pays ~1 s for /flaky's two retries and ~1.5 s for
        // /always503's three.
        let got = rt
            .block_on(download_async_with_retry(&client, &server.url("/flaky"), 3))
            .expect("two 503s are retried into a 200");
        assert_eq!(got, body);
        assert_eq!(server.count("/flaky"), 3, "two retries, then success");

        let err = rt
            .block_on(download_async_with_retry(
                &client,
                &server.url("/missing"),
                3,
            ))
            .unwrap_err();
        assert!(err.contains("404"), "{err}");
        assert_eq!(server.count("/missing"), 1, "a 404 is final: no retry");

        let err = rt
            .block_on(download_async_with_retry(
                &client,
                &server.url("/always503"),
                3,
            ))
            .unwrap_err();
        assert!(err.contains("503"), "{err}");
        assert_eq!(
            server.count("/always503"),
            4,
            "the first attempt plus three retries"
        );
        server.stop();
    }

    #[test]
    fn sync_and_async_download_errors_for_404_are_identical() {
        let mut server = Loopback::start(|_path, _n| (404, Vec::new()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let url = server.url("/pkg/-/pkg-1.0.0.tgz");

        let sync_err = download_with_retry(&rt, &client, &url, 3).unwrap_err();
        let after_sync = server.count("/pkg/-/pkg-1.0.0.tgz");
        let async_err = rt
            .block_on(download_async_with_retry(&client, &url, 3))
            .unwrap_err();
        let after_async = server.count("/pkg/-/pkg-1.0.0.tgz");
        server.stop();

        assert_eq!(sync_err, async_err, "both paths word the error alike");
        assert!(sync_err.contains("404"), "{sync_err}");
        assert_eq!(after_sync, 1, "the sync path asked exactly once");
        assert_eq!(
            after_async, 2,
            "the async path added exactly one request of its own"
        );
    }

    #[test]
    fn a_failed_prefetched_optional_entry_is_a_warning_not_an_error() {
        let mut server = Loopback::start(|_path, _n| (404, Vec::new()));
        let url = server.url("/opt/-/opt-1.0.0.tgz");
        let tmp = fresh_dir("optional-prefetch-404");
        let lockfile = serde_json::json!({
            "name": "opt-project",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {"name": "opt-project", "version": "1.0.0"},
                "node_modules/opt": {
                    "version": "1.0.0",
                    "resolved": url,
                    "integrity": "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==",
                    "optional": true
                }
            }
        });
        std::fs::write(tmp.join("package-lock.json"), format!("{lockfile:#}\n")).unwrap();

        let outcome = install(&tmp, true, false);
        server.stop();

        let errors = match outcome {
            Ok(InstallOutcome::Partial {
                installed, errors, ..
            }) => {
                assert_eq!(installed, 0, "nothing was installed");
                errors
            }
            other => panic!("a warning must not fail the install; got {other:?}"),
        };
        assert!(
            errors.iter().all(|d| d.severity != Severity::Error),
            "no Error diagnostic: {errors:?}"
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "OAM-PKG0004");
        assert_eq!(
            errors[0].severity,
            Severity::Warning,
            "an optional package's failed fetch is a warning"
        );
        assert!(
            errors[0]
                .message
                .contains("optional package node_modules/opt was not installed"),
            "{}",
            errors[0].message
        );
        assert_eq!(
            server.count("/opt/-/opt-1.0.0.tgz"),
            1,
            "the 404 came from the prefetched attempt, and was not retried"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The FULL install path wires nested `.bin` shims: a lockfile with a
    /// nested package declaring a `bin` installs from a loopback registry and
    /// lands the shim in `node_modules/zeta/node_modules/.bin`.
    #[test]
    fn install_wires_a_nested_packages_bin_shim() {
        let zeta_tgz = tarball_of(&[
            (
                "package/package.json",
                r#"{"name":"zeta","version":"1.0.0","dependencies":{"semver":"1.0.0"}}"#,
            ),
            ("package/index.js", "module.exports = 'zeta';\n"),
        ]);
        let semver_tgz = tarball_of(&[
            (
                "package/package.json",
                r#"{"name":"semver","version":"1.0.0","bin":{"semver-cli":"bin/semver.js"}}"#,
            ),
            ("package/bin/semver.js", "#!/usr/bin/env node\n"),
        ]);
        let zeta_integrity = sri_of(&zeta_tgz);
        let semver_integrity = sri_of(&semver_tgz);
        let zeta_srv = zeta_tgz.clone();
        let semver_srv = semver_tgz.clone();
        let mut server = Loopback::start(move |path, _n| match path {
            "/zeta" => (200, zeta_srv.clone()),
            "/semver" => (200, semver_srv.clone()),
            _ => (404, Vec::new()),
        });
        let tmp = fresh_dir("install-nested-bin");
        let lockfile = serde_json::json!({
            "name": "nested-bin-project",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "nested-bin-project",
                    "version": "1.0.0",
                    "dependencies": { "zeta": "1.0.0" }
                },
                "node_modules/zeta": {
                    "version": "1.0.0",
                    "resolved": server.url("/zeta"),
                    "integrity": zeta_integrity
                },
                "node_modules/zeta/node_modules/semver": {
                    "version": "1.0.0",
                    "resolved": server.url("/semver"),
                    "integrity": semver_integrity,
                    "bin": { "semver-cli": "bin/semver.js" }
                }
            }
        });
        std::fs::write(tmp.join("package-lock.json"), format!("{lockfile:#}\n")).unwrap();

        match install(&tmp, true, false) {
            Ok(InstallOutcome::Complete(summary)) => assert_eq!(summary.packages_installed, 2),
            other => panic!("expected Ok(Complete(_)); got {other:?}"),
        }
        server.stop();
        let nested_shim = tmp
            .join("node_modules/zeta/node_modules/.bin")
            .join(if cfg!(windows) {
                "semver-cli.cmd"
            } else {
                "semver-cli"
            });
        assert!(
            nested_shim.is_file(),
            "install() must wire the nested package's .bin shim: {nested_shim:?}"
        );
        assert!(
            tmp.join("node_modules/zeta/node_modules/semver/bin/semver.js")
                .is_file(),
            "the nested package's bin target was extracted"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn prefetch_new_skips_a_cached_tarball_and_serial_path_serves_it_with_no_network() {
        let body = tarball_of(&[
            (
                "package/package.json",
                r#"{"name":"cached","version":"1.0.0"}"#,
            ),
            ("package/index.js", "exports.cached = true;\n"),
        ]);
        let integrity = sri_of(&body);
        let tmp = fresh_dir("prefetch-cache-wiring");
        let cache_dir = tmp.join("tarballs");
        crate::tarball_cache::put_in(&cache_dir, &integrity, &body, verify_integrity);
        let project = tmp.join("project");
        std::fs::create_dir_all(&project).unwrap();
        // Nothing listens on port 1: any network attempt would fail loudly.
        let dead = "http://127.0.0.1:1/never".to_string();
        let entry = test_entry(dead.clone(), Some(integrity.clone()));
        let plan = [("node_modules/p", "p", &entry)];

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();

        let mut prefetch = Prefetch::new(&client, Some(&cache_dir), &plan, &project);
        assert!(
            prefetch.take(&rt, 0).is_none(),
            "a cache hit is left to the serial path, so the prefetch queues nothing"
        );

        // The serial path's lookup is `tarball_bytes_with` (the explicit-cache
        // form `tarball_bytes` -> `fetch_and_extract` uses): the cached bytes
        // are served without touching the dead URL, and they extract.
        let got = tarball_bytes_with(Some(&cache_dir), &rt, &client, &dead, Some(&integrity))
            .expect("the cached tarball is served with no network");
        assert_eq!(got, body);
        let dest = project.join("node_modules/p");
        extract_tarball_with(&got, &dest, false, &mut Vec::new()).unwrap();
        assert!(dest.join("index.js").is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── Verify-count tests: exactly ONE integrity hash per install path ────

    /// A counting wrapper around the real `verify_integrity`: same verdicts,
    /// plus a per-call count.
    struct CountingVerify {
        calls: std::cell::Cell<usize>,
    }

    impl CountingVerify {
        fn new() -> Self {
            Self {
                calls: std::cell::Cell::new(0),
            }
        }
        fn verify(&self, data: &[u8], integrity: &str) -> Result<(), String> {
            self.calls.set(self.calls.get() + 1);
            verify_integrity(data, integrity)
        }
        fn count(&self) -> usize {
            self.calls.get()
        }
        fn reset(&self) {
            self.calls.set(0);
        }
    }

    /// `tarball_bytes_with_verify`: a cache HIT is hashed exactly once (by
    /// `get_in`), and a fresh DOWNLOAD with a cache is hashed exactly once
    /// (by the verify before `put_verified`) -- not twice.
    #[test]
    fn tarball_bytes_hashes_each_path_exactly_once() {
        let body = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.p = true;\n"),
        ]);
        let integrity = sri_of(&body);
        let body_srv = body.clone();
        let mut server = Loopback::start(move |_path, _n| (200, body_srv.clone()));
        let cache = fresh_dir("verify-count-cache").join("tarballs");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let counting = CountingVerify::new();
        let verify = |d: &[u8], i: &str| counting.verify(d, i);

        // Fresh download with a cache: one hash, then stored.
        let url = server.url("/p/-/p-1.0.0.tgz");
        let got =
            tarball_bytes_with_verify(verify, Some(&cache), &rt, &client, &url, Some(&integrity))
                .expect("fresh download verifies");
        assert_eq!(got, body);
        assert_eq!(counting.count(), 1, "fresh download with cache hashes once");
        assert!(crate::tarball_cache::has_in(&cache, &integrity), "stored");

        // Cache hit: one hash (inside get_in), no second.
        counting.reset();
        let url_dead = "http://127.0.0.1:1/never";
        let hit = tarball_bytes_with_verify(
            verify,
            Some(&cache),
            &rt,
            &client,
            url_dead,
            Some(&integrity),
        )
        .expect("cache hit");
        assert_eq!(hit, body);
        assert_eq!(counting.count(), 1, "cache hit hashes once");

        // No cache, no integrity: no hash at all.
        counting.reset();
        let _ = tarball_bytes_with_verify(
            verify,
            None,
            &rt,
            &client,
            &server.url("/p/-/p-1.0.0.tgz"),
            None,
        )
        .expect("unverified download");
        assert_eq!(counting.count(), 0, "no integrity means no hash");

        // A download that FAILS verification: exactly one hash, and nothing
        // is stored under the integrity.
        counting.reset();
        let bad_integrity = format!("sha512-{}", "A".repeat(86));
        let bad_cache = fresh_dir("verify-count-bad-cache").join("tarballs");
        let err = tarball_bytes_with_verify(
            verify,
            Some(&bad_cache),
            &rt,
            &client,
            &server.url("/p/-/p-1.0.0.tgz"),
            Some(&bad_integrity),
        )
        .unwrap_err();
        assert!(err.contains("integrity"), "{err}");
        assert_eq!(counting.count(), 1, "a mismatched download hashes once");
        assert!(
            !crate::tarball_cache::has_in(&bad_cache, &bad_integrity),
            "a mismatched tarball is not stored"
        );

        server.stop();
    }

    /// `prefetch_one_with`: a cache hit is hashed exactly once (by `get_in`),
    /// and a fresh download with a cache is hashed exactly once.
    #[test]
    fn prefetch_one_hashes_each_path_exactly_once() {
        let body = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.p = true;\n"),
        ]);
        let integrity = sri_of(&body);
        let body_srv = body.clone();
        let mut server = Loopback::start(move |_path, _n| (200, body_srv.clone()));
        let cache = fresh_dir("verify-count-prefetch").join("tarballs");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let counting = CountingVerify::new();

        // Fresh download with a cache.
        let url = server.url("/p/-/p-1.0.0.tgz");
        let got = rt.block_on(prefetch_one_with(
            |d, i| counting.verify(d, i),
            &client,
            Some(&cache),
            &url,
            Some(&integrity),
        ));
        assert!(got.as_ref().is_ok_and(|b| b == &body), "{got:?}");
        assert_eq!(counting.count(), 1, "prefetch download hashes once");
        assert!(crate::tarball_cache::has_in(&cache, &integrity));

        // Prefetch cache hit: one hash, no second.
        counting.reset();
        let hit = rt.block_on(prefetch_one_with(
            |d, i| counting.verify(d, i),
            &client,
            Some(&cache),
            "http://127.0.0.1:1/never",
            Some(&integrity),
        ));
        assert!(hit.as_ref().is_ok_and(|b| b == &body), "{hit:?}");
        assert_eq!(counting.count(), 1, "prefetch cache hit hashes once");

        // No integrity: no hash.
        counting.reset();
        let got = rt.block_on(prefetch_one_with(
            |d, i| counting.verify(d, i),
            &client,
            None,
            &server.url("/p/-/p-1.0.0.tgz"),
            None,
        ));
        assert!(got.is_ok());
        assert_eq!(counting.count(), 0);

        server.stop();
    }

    /// A POISONED cache entry on the install path: the right file name with
    /// the wrong bytes is deleted by `get_in`, the real tarball is downloaded
    /// and verified ONCE, the re-stored entry is valid, and a second call is a
    /// cache hit that never touches the server.
    #[test]
    fn a_poisoned_cache_entry_is_replaced_by_one_verified_download() {
        let body = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.p = true;\n"),
        ]);
        let integrity = sri_of(&body);
        let body_srv = body.clone();
        let mut server = Loopback::start(move |_path, _n| (200, body_srv.clone()));
        let cache = fresh_dir("verify-count-poisoned").join("tarballs");
        // Store the genuine entry, then poison its bytes in place: the right
        // file name with the wrong contents.
        crate::tarball_cache::put_verified(&cache, &integrity, &body);
        let entry_path = std::fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_file())
            .expect("the stored entry exists");
        std::fs::write(&entry_path, b"poisoned bytes").unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let counting = CountingVerify::new();
        let verify = |d: &[u8], i: &str| counting.verify(d, i);
        let url = server.url("/p/-/p-1.0.0.tgz");

        let got =
            tarball_bytes_with_verify(verify, Some(&cache), &rt, &client, &url, Some(&integrity))
                .expect("the poisoned entry falls through to a verified download");
        assert_eq!(got, body);
        assert_eq!(
            server.count("/p/-/p-1.0.0.tgz"),
            1,
            "exactly one download for the poisoned entry"
        );
        assert_eq!(
            counting.count(),
            2,
            "one hash to reject the poisoned entry, one to verify the download"
        );
        assert_eq!(
            std::fs::read(&entry_path).unwrap(),
            body,
            "the entry was re-stored with the verified bytes"
        );

        // Second call: a cache hit. One hash (by get_in), no server request.
        counting.reset();
        let hit = tarball_bytes_with_verify(
            verify,
            Some(&cache),
            &rt,
            &client,
            "http://127.0.0.1:1/never",
            Some(&integrity),
        )
        .expect("the re-stored entry is a cache hit");
        assert_eq!(hit, body);
        assert_eq!(counting.count(), 1, "the cache hit hashes once");
        assert_eq!(server.total(), 1, "the server saw only the one download");

        server.stop();
        let _ = std::fs::remove_dir_all(cache.parent().unwrap());
    }

    /// `prefetch_one_with` with an integrity but NO cache: downloads, verifies
    /// exactly once, and returns the bytes without storing anything.
    #[test]
    fn prefetch_one_without_a_cache_verifies_once_and_stores_nothing() {
        let body = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.p = true;\n"),
        ]);
        let integrity = sri_of(&body);
        let body_srv = body.clone();
        let mut server = Loopback::start(move |_path, _n| (200, body_srv.clone()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let counting = CountingVerify::new();

        let got = rt.block_on(prefetch_one_with(
            |d, i| counting.verify(d, i),
            &client,
            None,
            &server.url("/p/-/p-1.0.0.tgz"),
            Some(&integrity),
        ));
        assert!(got.as_ref().is_ok_and(|b| b == &body), "{got:?}");
        assert_eq!(counting.count(), 1, "one download verifies exactly once");
        assert_eq!(server.total(), 1, "exactly one fetch");
        server.stop();
    }

    /// `tarball_bytes_with_verify` with an integrity but NO cache: verifies
    /// exactly once, and with no cache directory passed there is nothing to
    /// create -- no entry lands anywhere.
    #[test]
    fn tarball_bytes_without_a_cache_verifies_once_and_stores_nothing() {
        let body = tarball_of(&[
            ("package/package.json", r#"{"name":"p","version":"1.0.0"}"#),
            ("package/index.js", "exports.p = true;\n"),
        ]);
        let integrity = sri_of(&body);
        let body_srv = body.clone();
        let mut server = Loopback::start(move |_path, _n| (200, body_srv.clone()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = http_client_builder().no_proxy().build().unwrap();
        let counting = CountingVerify::new();
        let verify = |d: &[u8], i: &str| counting.verify(d, i);

        let got = tarball_bytes_with_verify(
            verify,
            None,
            &rt,
            &client,
            &server.url("/p/-/p-1.0.0.tgz"),
            Some(&integrity),
        )
        .expect("an un-cached download verifies");
        assert_eq!(got, body);
        assert_eq!(counting.count(), 1, "one hash, no cache");
        assert!(
            !crate::tarball_cache::dir()
                .is_some_and(|d| crate::tarball_cache::has_in(&d, &integrity)),
            "the cache-less path stores nothing"
        );

        server.stop();
    }
}
