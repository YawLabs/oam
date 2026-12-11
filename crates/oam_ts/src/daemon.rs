//! The oam type-check daemon (Gradle model): one resident process per
//! tsconfig project, serving `oam check` over loopback TCP.
//!
//! What it buys today (probed against tsgo 7.0.0-dev on a 300-file
//! project): repeat checks with an unchanged tree return the cached ODIF
//! instantly (the agent-loop case: re-check after a step that touched no
//! TS files); changed trees pay one warm incremental tsgo run (~300ms vs
//! ~500ms cold) with the build-info kept under oam's cache. tsgo's LSP
//! advertises workspaceDiagnostics:false and the @typescript/api ships at
//! TS 7.1 — when either matures, in-process incremental checking slots in
//! behind this same client protocol.
//!
//! Reliability contract: the daemon may NEVER make `oam check` worse than
//! one-shot — neither slower by more than a bounded margin nor wrong.
//! Every client-side failure (spawn, connect, version skew, protocol,
//! timeout) degrades silently to the one-shot path; `OAM_DEBUG=1` in
//! oam_cli prints the swallowed reason. The cache is keyed by a fingerprint
//! of EXACTLY the files tsgo's program reads (`--listFilesOnly`, refreshed
//! on every fill) plus a widened walk of the tsconfig dir (new files), the
//! tsconfig `extends`/`references` chain, package.json and the lockfiles —
//! so an edit to anything that can change the diagnostics misses the cache.
//!
//! Threads: the main thread only accepts, reads one request, answers
//! Ping/Shutdown in O(1), and hands EVERY Check to ONE check worker — the
//! worker probes the cache itself, so the accept thread never runs the
//! fingerprint walk (up to 50k stats on a large tree, which would starve a
//! Ping past the client's 2s budget and make it spawn a duplicate daemon).
//! A Ping is answered even while a minutes-long check runs, and a client
//! that queues behind a fill of the same tree gets that fill's result
//! instead of a second tsgo run. A watchdog thread implements the idle
//! shutdown by sending Shutdown to our own listener.
//!
//! Protocol: one JSONL request line in, one response line out, connection
//! per request. The token (in a user-only state file) authenticates that
//! the thing on the recorded port is OUR daemon — loopback port numbers
//! get reused by other software. Clients Ping (2s) before committing to
//! the long Check wait, so a stale port held by something that accepts and
//! never answers costs 2s, not the whole check budget.
//!
//! Sidecar files next to the state file: `<state>.error` (why the last
//! start failed) and `<state>.spawn-failed` (timestamp of the last spawn
//! that never came up; clients skip spawning for 5 minutes after it).
//! `oam daemon status` reports both. A client that gives up on a spawn
//! writes its own reason with the marker, unless the daemon has already
//! recorded one; a daemon that fails later still overwrites it with its
//! more specific reason. So the marker never stands without a reason.

use crate::{Diagnostic, TsgoHandle, find_tsconfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SPAWN_WAIT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const PING_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// How long retire() waits for an old daemon that ACKED Shutdown to
/// actually exit before falling back to kill_daemon.
const RETIRE_EXIT_WAIT: Duration = Duration::from_secs(2);
/// Server-side bound on writing one response (and the client's bound on
/// writing its request).
const REQUEST_IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Server-side bound on reading one request line. The read runs on the
/// accept thread before the token is checked, so it must stay well under
/// [`PING_TIMEOUT`]: a peer that connects and sends nothing would otherwise
/// hold the accept loop past a real client's Ping budget, and that client
/// would spawn a duplicate daemon. A request is one small line the client
/// writes right after connecting, in a single write (see `send`).
const REQUEST_READ_TIMEOUT: Duration = Duration::from_millis(500);
/// After a spawn that never came up, don't try again for this long.
const SPAWN_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// A daemon Check is bounded by four tsgo runs plus slack: the file listing
/// and the check, each of which runs a second time against the user's own
/// tsconfig when the wrapper config's run fails on a config-level problem
/// (`list_files`, `check_cancellable`). The two extra runs are the fast
/// shapes -- a listing never type-checks, and an options failure exits
/// before the semantic pass -- but the bound is the bound; the client waits
/// this long, never longer, and then runs one-shot.
fn check_timeout() -> Duration {
    crate::tsgo_timeout() * 4 + Duration::from_secs(30)
}

/// 30 minutes, overridable (tests use a short value so any spawn/lifecycle
/// regression fails in seconds instead of wedging a suite for half an hour).
fn idle_shutdown() -> Duration {
    std::env::var("OAM_DAEMON_IDLE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(30 * 60))
}

#[derive(Serialize, Deserialize)]
struct StateFile {
    pid: u32,
    port: u16,
    token: String,
    version: String,
    tsconfig: String,
    /// The program the spawner's environment/project resolved to (unprobed
    /// spelling — see `crate::tsgo_lookup`); a client whose lookup differs
    /// retires this daemon.
    #[serde(default)]
    tsgo_lookup: String,
    /// The program that answered `--version`, and what it said.
    #[serde(default)]
    tsgo_path: String,
    #[serde(default)]
    tsgo_version: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
enum Request {
    Ping { token: String },
    Check { token: String },
    Shutdown { token: String },
}

#[derive(Default, Serialize, Deserialize)]
struct Response {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diagnostics: Option<Vec<Diagnostic>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checks_served: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_hits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tsgo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tsgo_version: Option<String>,
}

impl Response {
    fn failure(message: impl Into<String>) -> Self {
        Response {
            ok: false,
            error: Some(message.into()),
            ..Default::default()
        }
    }

    fn checked(cached: bool, diagnostics: Vec<Diagnostic>) -> Self {
        Response {
            ok: true,
            cached: Some(cached),
            diagnostics: Some(diagnostics),
            ..Default::default()
        }
    }
}

/// The environment inputs [`resolve_cache_root`] decides from, read in one
/// place so the path logic itself stays pure and unit-testable.
pub(crate) struct CacheEnv {
    pub override_dir: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub xdg_cache_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub temp_dir: PathBuf,
}

impl CacheEnv {
    fn from_process() -> Self {
        Self::from_lookup(
            |name| std::env::var_os(name).map(PathBuf::from),
            std::env::temp_dir(),
        )
    }

    /// [`CacheEnv::from_process`] over an injected variable lookup, so the
    /// two filters below are unit-tested without touching the process
    /// environment.
    ///
    /// An EMPTY value counts as unset, and so does a RELATIVE platform
    /// directory (the XDG base-directory spec says to ignore one): either
    /// would resolve under the process cwd -- the user's project -- which is
    /// the one place the cache must never land. The explicit `OAM_CACHE_DIR`
    /// override is honoured when relative, but made absolute here, once:
    /// tsgo runs from the project directory and the generated wrapper config
    /// sits in its own, so a relative path to the declarations file or the
    /// build-info would name a different file from each.
    fn from_lookup(lookup: impl Fn(&str) -> Option<PathBuf>, temp_dir: PathBuf) -> Self {
        let var = |name: &str| lookup(name).filter(|dir| !dir.as_os_str().is_empty());
        let absolute_only = |name: &str| var(name).filter(|dir| dir.is_absolute());
        let override_dir = var("OAM_CACHE_DIR");
        CacheEnv {
            override_dir: override_dir.map(|dir| std::path::absolute(&dir).unwrap_or(dir)),
            local_app_data: absolute_only("LOCALAPPDATA"),
            xdg_cache_home: absolute_only("XDG_CACHE_HOME"),
            home: absolute_only("HOME"),
            temp_dir,
        }
    }
}

/// Cache/state root: `OAM_CACHE_DIR` override (tests), else the platform
/// cache dir (`%LOCALAPPDATA%\oam`; `$XDG_CACHE_HOME/oam` or
/// `~/.cache/oam`), else `<temp>/oam` — NEVER the process cwd: with
/// LOCALAPPDATA/HOME unset (env -i, hermetic sandboxes, root units) the old
/// "." fallback wrote build-info and daemon state into the user's project.
///
/// Mirrors `oam_engine::code_cache::cache_root`, `oam_engine::crash`'s
/// `cache_root` and `oam_loader::transpile_cache::cache_root`, kept as
/// separate copies so neither the v8-bound engine nor the loader depends on
/// the tsgo crate; change all four together.
pub(crate) fn resolve_cache_root(env: &CacheEnv) -> PathBuf {
    if let Some(dir) = &env.override_dir {
        return dir.clone();
    }
    let platform = if cfg!(windows) {
        env.local_app_data.as_ref().map(|d| d.join("oam"))
    } else {
        env.xdg_cache_home
            .as_ref()
            .map(|d| d.join("oam"))
            .or_else(|| env.home.as_ref().map(|h| h.join(".cache").join("oam")))
    };
    platform.unwrap_or_else(|| env.temp_dir.join("oam"))
}

pub(crate) fn cache_root() -> PathBuf {
    let env = CacheEnv::from_process();
    // Unit tests never write into the developer's real cache: without an
    // explicit OAM_CACHE_DIR they get a scratch root of their own. (They
    // used to leave a wrapper per scratch project in `~/.cache/oam`, and
    // could prune the installed oam's declarations file.)
    #[cfg(test)]
    {
        if env.override_dir.is_none() {
            return test_cache_root();
        }
    }
    resolve_cache_root(&env)
}

/// One scratch cache root per test process.
#[cfg(test)]
fn test_cache_root() -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        std::env::temp_dir().join(format!(
            "oam-ts-test-cache-{}-{}",
            std::process::id(),
            now_millis()
        ))
    })
    .clone()
}

pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Stable per-project key from the canonicalized tsconfig path: the
/// PARENT dir is canonicalized (symlinks, Windows case) and the file name
/// re-joined, so two spellings of one project share a daemon and a
/// build-info file, while two projects that share a symlinked tsconfig do
/// NOT collapse into one daemon with the wrong root. Falls back to the
/// absolute path when the dir does not exist.
pub(crate) fn project_key(tsconfig: &Path) -> String {
    let absolute = std::path::absolute(tsconfig).unwrap_or_else(|_| tsconfig.to_path_buf());
    let canonical = match absolute.file_name() {
        Some(name) => canonical_root(&absolute).join(name),
        None => absolute,
    };
    format!("{:016x}", fnv1a64(canonical.to_string_lossy().as_bytes()))
}

/// The project root (the tsconfig's parent dir) canonicalized the same way
/// [`project_key`] canonicalizes — symlinks resolved, Windows case/drive
/// spellings folded. `tsgo_lookup` must be computed from THIS root on both
/// sides (`serve_inner` records it, `try_existing` compares it): with the
/// raw spelling, two clients addressing one project via different
/// spellings (Windows case/drive-letter variants, Unix symlinked dirs)
/// recorded different lookup strings, and every alternation of `oam check`
/// retired and cold-respawned the daemon `project_key` deliberately
/// shares. Falls back to the un-canonicalized parent when it cannot be
/// resolved (then both sides fall back identically).
fn canonical_root(tsconfig: &Path) -> PathBuf {
    let absolute = std::path::absolute(tsconfig).unwrap_or_else(|_| tsconfig.to_path_buf());
    match absolute.parent() {
        Some(parent) => std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()),
        None => absolute,
    }
}

fn state_path(tsconfig: &Path) -> PathBuf {
    cache_root()
        .join("ts-daemons")
        .join(format!("{}.json", project_key(tsconfig)))
}

/// `<state file>.<suffix>`.
fn sidecar(state_file: &Path, suffix: &str) -> PathBuf {
    let mut name = state_file.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Record that the spawn this client started never came up, and why.
///
/// The reason goes in first, and only if the daemon has not recorded its
/// own: the daemon writes `<state>.error` from its process, when its setup
/// fails, and that can be after this client stopped waiting (a slow tsgo
/// probe under load). Without a reason of the client's own, `oam daemon
/// status` would answer `spawn_failed_ms_ago` with no `last_error` for that
/// whole window, while the 5-minute backoff points the user at it.
fn mark_spawn_failed(state_file: &Path, reason: &str) {
    if let Some(dir) = state_file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(sidecar(state_file, "error"))
    {
        let _ = file.write_all(reason.as_bytes());
    }
    let _ = std::fs::write(
        sidecar(state_file, "spawn-failed"),
        now_millis().to_string(),
    );
}

/// How long ago the last spawn failure was recorded, if one is.
fn spawn_failure_age(state_file: &Path) -> Option<Duration> {
    let raw = std::fs::read_to_string(sidecar(state_file, "spawn-failed")).ok()?;
    let stamp: u128 = raw.trim().parse().ok()?;
    Some(Duration::from_millis(
        u64::try_from(now_millis().saturating_sub(stamp)).unwrap_or(u64::MAX),
    ))
}

fn last_error(state_file: &Path) -> Option<String> {
    std::fs::read_to_string(sidecar(state_file, "error"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Good-enough loopback auth: the secret lives in a user-only file anyway,
/// so the token's job is daemon identity (port reuse), not cryptography.
fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut token = String::with_capacity(64);
    for _ in 0..4 {
        let hash = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        token.push_str(&format!("{hash:016x}"));
    }
    token
}

// ------------------------------------------------------------ fingerprint --

/// Extensions tsc can load (allowJs/checkJs, resolveJsonModule; `.d.ts`
/// and `.d.mts` fall under ts/mts).
fn tsc_loadable(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e,
                "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "json"
            )
        })
}

const LOCKFILES: [&str; 5] = [
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "node_modules/.package-lock.json",
];

/// A file's identity for the fingerprint; `None` = missing.
type Stamp = Option<(u128, u64)>;

fn stamp(meta: std::io::Result<std::fs::Metadata>) -> Stamp {
    let meta = meta.ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime, meta.len()))
}

/// Entry-set stamp for an out-of-root directory: FNV over the sorted
/// entry names plus the entry count. Dir mtime is deliberately NOT
/// trusted here: Linux stamps directories with the coarse clock (one
/// jiffy — up to 10ms), so a create/delete landing in the same tick as
/// the previous one keeps mtime identical, and ext4 dir size sits at
/// 4096 regardless — the name set is the only signal that cannot lie.
/// `None` = unreadable/vanished, which hashes as "missing".
fn dir_listing_stamp(dir: &Path) -> Stamp {
    let read = std::fs::read_dir(dir).ok()?;
    let mut names: Vec<std::ffi::OsString> = read.flatten().map(|e| e.file_name()).collect();
    names.sort_unstable();
    let mut hash: u64 = 0xcbf29ce484222325;
    for name in &names {
        hash ^= fnv1a64(name.to_string_lossy().as_bytes());
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Some((hash as u128, names.len() as u64))
}

/// Whole-project content fingerprint, FNV-mixed over (path, mtime, size)
/// of: every file in `listed` (tsgo's own program file list — covers
/// allowJs/checkJs, .json modules, @types, tsgo's lib .d.ts, and
/// extends/include targets outside the tsconfig dir; a listed file that
/// has since vanished hashes as "missing"), plus a walk of the tsconfig
/// dir over every tsc-loadable extension (catches NEW files the last
/// listing predates; skips node_modules/.git/.oam anywhere and `target`
/// only directly under the root), plus an entry-listing stamp of the
/// parent DIRECTORIES of listed files outside the root (the sorted name
/// set changes on create/delete/rename, so a file ADDED under an
/// out-of-root include/references dir — which no walk covers — still
/// misses the cache; dir mtime is not trusted for this, see
/// dir_listing_stamp), plus the tsconfig
/// `extends`/`references` chain, plus package.json and the lockfiles on
/// every ancestor (dependency upgrades). None = too big to fingerprint
/// (then we simply never serve from cache — correctness first).
///
/// Staleness envelope (probed): a same-size rewrite within the mtime
/// granularity window would produce the same fingerprint. Tier-1
/// filesystems are ns-class (NTFS 100ns — probed unreproducible with
/// back-to-back writes; ext4/APFS ns), so this only matters on FAT/exFAT
/// (2s) or some network mounts. Revisit with content hashing if a real
/// report ever lands.
///
/// Concurrent-spawn note (probed): racing `oam check` calls can spawn
/// sibling daemons; the state file is last-writer-wins and orphans
/// self-reap after one idle period having served at most their own
/// spawner correctly. Benign by design — no wrong results possible, and
/// an orphan's exit only removes the state file it still owns.
fn fingerprint(root: &Path, tsconfig: &Path, listed: &[PathBuf]) -> Option<u64> {
    const CAP: usize = 50_000;
    let mut entries: BTreeMap<PathBuf, Stamp> = BTreeMap::new();

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            // A directory the walk cannot list (another user's volume
            // mounted into the project, a `chmod 000` dir) is one tsgo's
            // own glob cannot list either, and any file tsgo still reaches
            // inside it by name is in `listed`, stamped below. Recorded as
            // "unlistable" rather than aborting the fingerprint -- which
            // made the whole project uncacheable, every check paying a
            // listing run for a cache that could never fill -- so that its
            // becoming listable later changes the hash.
            entries.insert(dir, None);
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                let skip = matches!(name.as_ref(), "node_modules" | ".git" | ".oam")
                    || (name == "target" && dir == root);
                if !skip {
                    stack.push(path);
                }
                continue;
            }
            if name != "tsconfig.json" && !tsc_loadable(&name) {
                continue;
            }
            entries.insert(path, stamp(entry.metadata()));
            if entries.len() > CAP {
                return None;
            }
        }
    }

    for path in listed {
        entries.insert(path.clone(), stamp(std::fs::metadata(path)));
        // A listed file OUTSIDE the walked root (out-of-root include /
        // references / extends targets, @types and lib dirs): stamp its
        // parent DIRECTORY's entry listing too — the name set changes
        // when a sibling is created or deleted, so `../shared/new.ts`
        // invalidates the cache even though no listing names it yet and
        // no walk reaches it. (Not the dir's mtime: Linux's coarse clock
        // leaves a same-jiffy create invisible — see dir_listing_stamp.)
        if !path.starts_with(root)
            && let Some(parent) = path.parent()
        {
            entries
                .entry(parent.to_path_buf())
                .or_insert_with(|| dir_listing_stamp(parent));
        }
    }
    for path in tsconfig_chain(tsconfig) {
        entries.insert(path.clone(), stamp(std::fs::metadata(&path)));
    }
    for ancestor in root.ancestors() {
        for name in LOCKFILES {
            let path = ancestor.join(name);
            if let Ok(meta) = std::fs::metadata(&path) {
                entries.insert(path, stamp(Ok(meta)));
            }
        }
        // Whether a `node_modules` exists at this level, stamped present or
        // absent. The walk skips its contents by design and the listed
        // files under it are stamped one by one -- but a node_modules that
        // was ABSENT at the last fill listed nothing, so a reinstall that
        // leaves the lockfile alone (pnpm, yarn, bun, a plain `mv` back)
        // would be served the verdict cached against the missing directory
        // (#130 made that verdict a cacheable TS2688 where it used to be an
        // uncacheable internal error). A directory's mtime moves when a
        // direct child appears or vanishes, which is what an install does.
        let node_modules = ancestor.join("node_modules");
        entries.insert(
            node_modules.clone(),
            stamp(std::fs::metadata(&node_modules)),
        );
    }
    if entries.len() > CAP {
        return None;
    }

    let mut hash: u64 = 0xcbf29ce484222325;
    for (path, stamp) in entries {
        let (mtime, len) = stamp.unwrap_or((u128::MAX, u64::MAX));
        hash ^= fnv1a64(path.to_string_lossy().as_bytes()) ^ (mtime as u64) ^ len.rotate_left(32);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Some(hash)
}

/// `tsconfig` plus every config it `extends` (string or array, relative or
/// bare-package) and every project it `references`, transitively, cycle-
/// guarded. Best-effort: an unparseable config contributes itself only.
fn tsconfig_chain(tsconfig: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut queue = vec![tsconfig.to_path_buf()];
    while let Some(config) = queue.pop() {
        if out.contains(&config) || out.len() >= 64 {
            continue;
        }
        out.push(config.clone());
        let Some(dir) = config.parent() else { continue };
        let Ok(raw) = std::fs::read_to_string(&config) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(&raw)) else {
            continue;
        };
        let extends: Vec<&str> = match json.get("extends") {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(items)) => {
                items.iter().filter_map(|v| v.as_str()).collect()
            }
            _ => Vec::new(),
        };
        for spec in extends {
            if let Some(path) = resolve_extends(dir, spec) {
                queue.push(path);
            }
        }
        if let Some(serde_json::Value::Array(refs)) = json.get("references") {
            for reference in refs {
                if let Some(path) = reference.get("path").and_then(|v| v.as_str()) {
                    let path = crate::normalize_path(&dir.join(path));
                    queue.push(if path.is_dir() {
                        path.join("tsconfig.json")
                    } else {
                        path
                    });
                }
            }
        }
    }
    out
}

/// An `extends` value that names a FILE (relative or rooted) rather than a
/// package to look up under `node_modules`.
pub(crate) fn extends_is_path(spec: &str) -> bool {
    spec.starts_with("./")
        || spec.starts_with("../")
        || spec.starts_with('/')
        || Path::new(spec).is_absolute()
}

/// TypeScript's `extends` resolution, minus what a package can say about
/// itself -- package.json `tsconfig` fields, `exports` maps, Plug'n'Play --
/// so for a PACKAGE spec None means "not found by this probe", not "does
/// not exist" (`decls::visit` gives up on the wrapper for that reason):
/// `./x` / `../x` / absolute -> that file (`.json` appended if needed, a dir
/// means its tsconfig.json); anything else -> `node_modules/<spec>` walking
/// up.
pub(crate) fn resolve_extends(dir: &Path, spec: &str) -> Option<PathBuf> {
    fn existing(base: PathBuf) -> Option<PathBuf> {
        // Lexically folded (`pkg/../base.json` -> `base.json`) so one file
        // reached through two configs dedupes to one fingerprint entry.
        let base = crate::normalize_path(&base);
        if base.is_file() {
            return Some(base);
        }
        if base.is_dir() {
            let nested = base.join("tsconfig.json");
            return nested.is_file().then_some(nested);
        }
        let mut with_json = base.into_os_string();
        with_json.push(".json");
        let with_json = PathBuf::from(with_json);
        with_json.is_file().then_some(with_json)
    }
    if extends_is_path(spec) {
        return existing(dir.join(spec));
    }
    let mut probe = dir.to_path_buf();
    loop {
        if let Some(found) = existing(probe.join("node_modules").join(spec)) {
            return Some(found);
        }
        if !probe.pop() {
            return None;
        }
    }
}

/// tsconfig.json is JSONC: drop a BOM, `//` and `/* */` comments, and
/// trailing commas before serde sees it. Same job as the loader's
/// `oam_loader::tsconfig::strip_jsonc` (which strips comments first and
/// drops trailing commas in a second pass), duplicated for the same
/// no-dependency reason as `find_tsconfig`; this one is single-pass, so
/// its trailing-comma look-ahead skips comments itself.
pub(crate) fn strip_jsonc(input: &str) -> String {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '"' => {
                out.push(c);
                i += 1;
                while i < chars.len() {
                    let d = chars[i];
                    out.push(d);
                    i += 1;
                    if d == '\\' && i < chars.len() {
                        out.push(chars[i]);
                        i += 1;
                    } else if d == '"' {
                        break;
                    }
                }
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            ',' => {
                // The look-ahead skips comments as well as whitespace: a
                // commented-out last option (`"strict": true, // "x": 1\n}`)
                // leaves a trailing comma that tsgo accepts.
                let j = skip_whitespace_and_comments(&chars, i + 1);
                if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                    i += 1;
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// The index of the first char at or after `from` that is neither
/// whitespace nor inside a `//` or `/* */` comment (`chars.len()` when none).
fn skip_whitespace_and_comments(chars: &[char], from: usize) -> usize {
    let mut j = from;
    while j < chars.len() {
        if chars[j].is_whitespace() {
            j += 1;
        } else if chars[j] == '/' && chars.get(j + 1) == Some(&'/') {
            while j < chars.len() && chars[j] != '\n' {
                j += 1;
            }
        } else if chars[j] == '/' && chars.get(j + 1) == Some(&'*') {
            j += 2;
            while j + 1 < chars.len() && !(chars[j] == '*' && chars[j + 1] == '/') {
                j += 1;
            }
            j = (j + 2).min(chars.len());
        } else {
            break;
        }
    }
    j
}

// ---------------------------------------------------------------- client --

#[derive(Debug, Serialize)]
pub struct DaemonStatus {
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks_served: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_hits: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tsgo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tsgo_version: Option<String>,
    /// Why the last daemon start failed (from `<state>.error`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Milliseconds since the last spawn that never came up (from
    /// `<state>.spawn-failed`); spawns are skipped for 5 minutes after it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spawn_failed_ms_ago: Option<u64>,
}

/// The recorded daemon for `tsconfig`'s project, read only from a state
/// directory that is this user's own ([`trusted_state_dir`]): everything a
/// client does next -- which port it asks, whose verdict it believes, which
/// pid `stop` may kill -- comes out of this file.
fn read_state(tsconfig: &Path) -> Option<StateFile> {
    let state_file = state_path(tsconfig);
    if !state_file.parent().is_some_and(trusted_state_dir) {
        return None;
    }
    let raw = std::fs::read_to_string(state_file).ok()?;
    serde_json::from_str(&raw).ok()
}

/// One request/response round trip to `port`. `read_timeout` is the whole
/// budget for the answer; the connect is always 500ms.
fn send(port: u16, request: &Request, read_timeout: Duration) -> Option<Response> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).ok()?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(read_timeout)).ok()?;
    stream.set_write_timeout(Some(REQUEST_IO_TIMEOUT)).ok()?;
    // One line, one write: the payload and its newline in a single buffer
    // (a `writeln!` on a raw stream issues them as two syscalls).
    let mut line = serde_json::to_string(request).ok()?;
    line.push('\n');
    (&stream).write_all(line.as_bytes()).ok()?;
    let mut response = String::new();
    BufReader::new(&stream).read_line(&mut response).ok()?;
    serde_json::from_str(&response).ok()
}

fn request(state: &StateFile, request: &Request, read_timeout: Duration) -> Option<Response> {
    send(state.port, request, read_timeout)
}

/// Check `target`'s project through the daemon, spawning it if needed.
/// Err = use the one-shot path instead (NEVER a user-facing failure); the
/// string is the reason, for `OAM_DEBUG`.
pub fn check_via_daemon(target: &Path) -> Result<Vec<Diagnostic>, String> {
    let target = std::path::absolute(target).map_err(|e| e.to_string())?;
    let tsconfig = find_tsconfig(&target).ok_or("no tsconfig: single-file checks stay one-shot")?;

    if let Some(result) = try_existing(&tsconfig) {
        return result;
    }
    let state_file = state_path(&tsconfig);
    // A state directory that exists and is not this user's own: no daemon
    // would start there (serve refuses), so do not spawn one to find out.
    if let Some(dir) = state_file.parent()
        && dir.exists()
        && !trusted_state_dir(dir)
    {
        return Err(format!(
            "{} is not owned by and writable only by the current user; \
             not using a daemon (set OAM_CACHE_DIR)",
            dir.display()
        ));
    }
    if let Some(age) = spawn_failure_age(&state_file) {
        if age < SPAWN_BACKOFF {
            return Err(format!(
                "daemon spawn failed {}s ago; not retrying for {}s (see `oam daemon status`)",
                age.as_secs(),
                SPAWN_BACKOFF.as_secs()
            ));
        }
        let _ = std::fs::remove_file(sidecar(&state_file, "spawn-failed"));
    }
    // A reason left by an earlier attempt would stand in for this one's:
    // mark_spawn_failed does not overwrite a reason it finds.
    let _ = std::fs::remove_file(sidecar(&state_file, "error"));
    let mut child = spawn_daemon(&tsconfig)?;
    let deadline = Instant::now() + SPAWN_WAIT;
    while Instant::now() < deadline {
        // A daemon that dies during setup is reported at once (with the
        // reason it wrote), not after the full wait.
        if let Ok(Some(status)) = child.try_wait() {
            let exited = format!("daemon exited during startup ({status})");
            let reason = last_error(&state_file)
                .map(|e| format!(": {e}"))
                .unwrap_or_default();
            mark_spawn_failed(&state_file, &exited);
            return Err(format!("{exited}{reason}"));
        }
        if let Some(result) = try_existing(&tsconfig) {
            return result;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let reason = format!(
        "daemon did not come up within {}s (a daemon still starting replaces \
         this with its own reason if it then fails)",
        SPAWN_WAIT.as_secs()
    );
    mark_spawn_failed(&state_file, &reason);
    Err(reason)
}

/// None = no usable daemon (caller spawns). Some(Err) = the daemon answered
/// but could not check (caller falls back without spawning).
fn try_existing(tsconfig: &Path) -> Option<Result<Vec<Diagnostic>, String>> {
    let state = read_state(tsconfig)?;
    // Canonicalized so the compared lookup string agrees with the one
    // serve_inner recorded regardless of the path spelling THIS client
    // used — see canonical_root.
    let root = canonical_root(tsconfig);
    if state.version != env!("CARGO_PKG_VERSION") || state.tsgo_lookup != crate::tsgo_lookup(&root)
    {
        // Version skew (oam upgraded, or the tsgo this project resolves to
        // changed): retire the old daemon, caller respawns.
        retire(&state, tsconfig);
        return None;
    }
    // Liveness first, on a short leash: a crashed daemon whose port is now
    // held by something that accepts and never answers must cost 2s, not
    // the whole check budget. A daemon mid-check still answers (the check
    // runs on its worker thread).
    let alive = request(
        &state,
        &Request::Ping {
            token: state.token.clone(),
        },
        PING_TIMEOUT,
    )
    .is_some_and(|r| r.ok);
    if !alive {
        return None;
    }
    // From here the daemon is KNOWN to be up (it just answered the Ping), so
    // a Check with no answer is "the daemon answered but could not check",
    // not "no daemon": the read ran out the whole check budget, or the
    // daemon went away mid-check (retired by a client whose tsgo lookup
    // differs, stopped, killed). Reporting it as None made the caller spawn
    // a sibling and wait a SECOND full budget on it -- past the bound
    // check_timeout documents -- and, when that also ran out, record a
    // "did not come up" spawn failure and its 5-minute backoff against a
    // daemon that had come up fine.
    let Some(response) = request(
        &state,
        &Request::Check {
            token: state.token.clone(),
        },
        check_timeout(),
    ) else {
        return Some(Err(
            "the daemon stopped answering mid-check (timed out, or exited)".into(),
        ));
    };
    if response.ok {
        Some(Ok(response.diagnostics.unwrap_or_default()))
    } else {
        Some(Err(response
            .error
            .unwrap_or_else(|| "daemon returned ok:false".into())))
    }
}

/// Retire an outdated daemon (version skew, tsgo lookup change): ask it to
/// shut down and WAIT (bounded) until its process is actually gone, falling
/// back to [`kill_daemon`] like `stop()` does. Returning while the old
/// process still runs would let a busy old daemon process the queued
/// Shutdown minutes later and delete the NEW daemon's freshly written
/// state file, orphaning it (the next check would then spawn a third).
fn retire(state: &StateFile, tsconfig: &Path) {
    let answered = request(
        state,
        &Request::Shutdown {
            token: state.token.clone(),
        },
        SHUTDOWN_TIMEOUT,
    )
    .is_some_and(|r| r.ok);
    if answered {
        // Acked: exit is imminent (the accept loop returns right after
        // responding); poll briefly and only then stop being polite.
        wait_for_daemon_exit(state.pid, RETIRE_EXIT_WAIT);
    } else {
        // Wedged, or an old single-threaded daemon deep in a check that
        // would only process our queued Shutdown afterwards: kill it now
        // so its delayed cleanup can never fire.
        kill_daemon(state.pid);
    }
    let _ = std::fs::remove_file(state_path(tsconfig));
}

/// Poll until `pid` no longer names a live oam process, killing it at the
/// deadline. Bounds an old daemon's delayed cleanup to BEFORE the caller
/// proceeds to respawn.
fn wait_for_daemon_exit(pid: u32, wait: Duration) {
    wait_for_exit(
        wait,
        || daemon_process_alive(pid),
        || {
            kill_daemon(pid);
        },
    );
}

/// [`wait_for_daemon_exit`]'s loop, with its probe and its kill injected so a
/// test can drive the deadline/exit logic directly. The loop is worth testing
/// on its own: a test that instead timed the real probe is timing a spawn of
/// `tasklist`/`ps`, which costs ~0.2s idle and tens of seconds on a saturated
/// box (cargo's parallel run) -- and that is exactly what made the
/// non-oam-pid test flake.
fn wait_for_exit(wait: Duration, mut alive: impl FnMut() -> bool, mut kill: impl FnMut()) {
    let deadline = Instant::now() + wait;
    while alive() {
        if Instant::now() >= deadline {
            kill();
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn status(target: &Path) -> DaemonStatus {
    let mut status = DaemonStatus {
        running: false,
        pid: None,
        port: None,
        version: None,
        checks_served: None,
        cache_hits: None,
        tsgo: None,
        tsgo_version: None,
        last_error: None,
        spawn_failed_ms_ago: None,
    };
    let Ok(target) = std::path::absolute(target) else {
        return status;
    };
    let Some(tsconfig) = find_tsconfig(&target) else {
        return status;
    };
    let state_file = state_path(&tsconfig);
    status.last_error = last_error(&state_file);
    status.spawn_failed_ms_ago = spawn_failure_age(&state_file)
        .map(|age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX));
    let Some(state) = read_state(&tsconfig) else {
        return status;
    };
    if let Some(response) = request(
        &state,
        &Request::Ping {
            token: state.token.clone(),
        },
        PING_TIMEOUT,
    )
    .filter(|r| r.ok)
    {
        status.running = true;
        status.pid = Some(state.pid);
        status.port = Some(state.port);
        status.version = response.version;
        status.checks_served = response.checks_served;
        status.cache_hits = response.cache_hits;
        status.tsgo = response.tsgo;
        status.tsgo_version = response.tsgo_version;
    }
    status
}

/// Stop the project's daemon if one is running. Returns whether one was.
/// A daemon that does not answer Shutdown within 2s is killed by its
/// recorded pid (after checking that pid still names an oam daemon process —
/// best-effort, see [`kill_daemon`]); the state file goes either way.
pub fn stop(target: &Path) -> bool {
    let Ok(target) = std::path::absolute(target) else {
        return false;
    };
    let Some(tsconfig) = find_tsconfig(&target) else {
        return false;
    };
    let Some(state) = read_state(&tsconfig) else {
        return false;
    };
    let stopped = request(
        &state,
        &Request::Shutdown {
            token: state.token.clone(),
        },
        SHUTDOWN_TIMEOUT,
    )
    .is_some_and(|r| r.ok);
    let killed = !stopped && kill_daemon(state.pid);
    let _ = std::fs::remove_file(state_path(&tsconfig));
    stopped || killed
}

/// Kill a wedged daemon by pid with OS tools (no libc/oam_core dependency
/// here). Refuses unless the pid names an oam process whose command line
/// carries the daemon's `__oamd-ts` subcommand: the image name alone cannot
/// tell the daemon from a user's `oam run server.ts` or `oam mcp` that was
/// handed a recycled pid after the daemon died without removing its state
/// file. A refused kill leaves the caller to drop the state file; a live
/// orphan daemon then idles out on its own. Best-effort only: the
/// verify-then-kill sequence is a TOCTOU window shell tools cannot close —
/// the pid could in principle be recycled between the probe and the
/// taskkill/kill — so this guards against the stale-state-file case, not
/// against a determined race.
fn kill_daemon(pid: u32) -> bool {
    use std::process::Command;
    // 0 and 1 never name a daemon, and negated below they would name this
    // process's own group and every process respectively.
    if pid <= 1 || !daemon_process_alive(pid) {
        return false;
    }
    if !daemon_command_line(pid).is_some_and(|line| command_line_is_daemon(&line)) {
        return false;
    }
    let pid_str = pid.to_string();
    let status = if cfg!(windows) {
        let mut command = Command::new("taskkill");
        command.args(["/T", "/F", "/PID", &pid_str]);
        quiet(&mut command);
        command.status()
    } else {
        // The daemon's process GROUP first (spawn_daemon makes it the
        // leader of its own, and the tsgo it runs inherits the group), so
        // an in-flight compiler does not outlive the daemon that would have
        // bounded it -- the Unix counterpart of taskkill's /T. A negative
        // pid names the group; `--` keeps it from being read as an option.
        // This fails harmlessly (no such group) for a daemon that is not a
        // group leader -- one started by an oam from before the daemon had
        // a group -- and the plain kill below still ends that one.
        let mut group = Command::new("kill");
        group.args(["-KILL", "--", &format!("-{pid_str}")]);
        quiet(&mut group);
        let group_killed = group.status().is_ok_and(|s| s.success());
        let mut command = Command::new("kill");
        command.args(["-KILL", &pid_str]);
        quiet(&mut command);
        let single = command.status();
        if group_killed {
            return true;
        }
        single
    };
    status.is_ok_and(|s| s.success())
}

fn quiet(command: &mut std::process::Command) {
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
}

/// Does `pid` currently name an oam process? Probed with `tasklist` (CSV)
/// on Windows and `ps -o comm=` elsewhere; the image name must EQUAL
/// `oam`/`oam.exe` (case-insensitive), never a substring match — ANY
/// process whose listing merely contained "oam" somewhere (e.g.
/// `roaming-helper.exe`) used to pass and get its whole tree killed.
fn daemon_process_alive(pid: u32) -> bool {
    use std::process::Command;
    let image = if cfg!(windows) {
        let mut command = Command::new("tasklist");
        command.args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
        quiet(&mut command);
        command.output()
    } else {
        let mut command = Command::new("ps");
        command.args(["-p", &pid.to_string(), "-o", "comm="]);
        quiet(&mut command);
        command.output()
    };
    image.is_ok_and(|out| {
        process_image_name(&String::from_utf8_lossy(&out.stdout), cfg!(windows))
            .is_some_and(|name| image_is_oam(&name))
    })
}

/// The full command line of `pid`, or None when it cannot be read. Unix:
/// `ps -o args=`. Windows: `tasklist` cannot show it, so this asks CIM's
/// `Win32_Process` through Windows PowerShell -- slow to start, but this
/// runs only on the kill fallback, never on a normal check.
fn daemon_command_line(pid: u32) -> Option<String> {
    use std::process::Command;
    let output = if cfg!(windows) {
        let mut command = Command::new("powershell");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}').CommandLine"),
        ]);
        quiet(&mut command);
        command.output()
    } else {
        let mut command = Command::new("ps");
        command.args(["-p", &pid.to_string(), "-o", "args="]);
        quiet(&mut command);
        command.output()
    };
    let output = output.ok().filter(|out| out.status.success())?;
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// Does this command line run the daemon -- `__oamd-ts` as a whole
/// argument (quoted or not), as [`spawn_daemon`] passes it?
fn command_line_is_daemon(line: &str) -> bool {
    line.split_whitespace()
        .any(|arg| arg.trim_matches('"') == "__oamd-ts")
}

/// The process image name out of `tasklist /FO CSV /NH` output (`csv`
/// true: the first quoted field) or `ps -o comm=` output (Linux prints the
/// bare name, macOS the full executable path — take the file name). None =
/// no parseable process line (e.g. tasklist's "INFO: No tasks..." notice).
fn process_image_name(raw: &str, csv: bool) -> Option<String> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?.trim();
    if csv {
        line.strip_prefix('"')?
            .split("\",\"")
            .next()
            .map(str::to_string)
    } else {
        Path::new(line)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    }
}

fn image_is_oam(name: &str) -> bool {
    name.eq_ignore_ascii_case("oam") || name.eq_ignore_ascii_case("oam.exe")
}

/// Windows: a spawned child inherits EVERY inheritable handle in our table,
/// not just its configured stdio. When `oam check` itself runs with piped
/// stdio (cargo test, CI, agents), those pipe write-handles leak into the
/// detached daemon, and the parent's `.output()` blocks until the DAEMON
/// exits — observed as a 30-minute test hang. Clearing the inherit flag on
/// our own std handles before the spawn closes the leak; our own IO is
/// unaffected (the flag only governs inheritance).
///
/// The `oam` binary does this, and more, once at startup:
/// oam_core::disable_stdio_inheritance (oam_cli's main, right after
/// snapshot_inherited_fds) clears the flag on these three handles and on
/// the CRT fds 0 through 63 the parent passed, as node does with
/// uv_disable_stdio_inheritance, so no child of the CLI -- a detached one
/// included -- inherits them. This copy stays for library embedders, which
/// never run that main, at its call sites (spawn_daemon below, the tsgo
/// spawn in lib.rs, oam_mcp); oam_ts cannot call oam_core's, which it does
/// not depend on.
///
/// IMPORTANT: every INTERMEDIATE spawner needs this too — `oam mcp` piping
/// `oam run` leaked ITS std handles (the agent's pipes) into the run child
/// as non-stdio extras, which the daemon then inherited transitively. Any
/// oam code spawning children with piped/null stdio should call this first
/// (the one-shot tsgo spawn in `run_with_timeout` does). A later
/// Stdio::inherit is unaffected: std duplicates the std handle it passes as
/// a fresh inheritable handle (library/std/src/sys/process/windows.rs), and
/// so does oam_core's child_win for an inherited fd, as libuv does -- it
/// used to pass the handle itself, and a spawn with extra stdio entries
/// then failed with EINVAL once this had run. The durable fix is an explicit
/// PROC_THREAD_ATTRIBUTE_HANDLE_LIST; tracked for the perf/correctness pass.
#[cfg(windows)]
pub fn unshare_std_handles() {
    unsafe extern "system" {
        fn GetStdHandle(std_handle: u32) -> *mut core::ffi::c_void;
        fn SetHandleInformation(handle: *mut core::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for std_id in [-10i32, -11, -12] {
        // SAFETY: GetStdHandle/SetHandleInformation on our own process's
        // std handles; null/INVALID_HANDLE_VALUE are guarded, and a failed
        // SetHandleInformation is harmless (worst case: the old behavior).
        unsafe {
            let handle = GetStdHandle(std_id as u32);
            if !handle.is_null() && handle as isize != -1 {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Non-Windows: handle inheritance is governed by CLOEXEC, which Rust std
/// sets on everything it creates; nothing to do.
#[cfg(not(windows))]
pub fn unshare_std_handles() {}

/// Spawn the daemon process. The returned `Child` is only ever `try_wait`ed
/// (an early exit means setup failed); dropping it does not kill it.
fn spawn_daemon(tsconfig: &Path) -> Result<std::process::Child, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("__oamd-ts")
        .arg(tsconfig)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Test/ops overrides (OAM_CACHE_DIR, OAM_DAEMON_IDLE_MS, OAM_TSGO,
    // OAM_TSGO_TIMEOUT_MS) reach the daemon by plain inheritance: a
    // std::process::Command passes the whole parent environment through
    // unless env_clear is called, which nothing here does.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        unshare_std_handles();
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        command.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    // Unix's half of the same detachment: a process group of its own. Left
    // in the spawning client's group, the daemon took the terminal's Ctrl+C
    // (SIGINT goes to the whole foreground group) along with the `oam check`
    // that happened to start it, leaving a stale state file and a cold
    // respawn. The group is also what kill_daemon signals: the daemon's
    // tsgo children inherit it, so a wedged daemon and its in-flight
    // compiler go together.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- server --

/// State shared by the accept loop, the check worker and the watchdog.
struct Shared {
    token: String,
    tsconfig: PathBuf,
    root: PathBuf,
    tsgo_path: String,
    tsgo_version: String,
    /// The in-flight tsgo of the worker; Shutdown cancels it.
    handle: TsgoHandle,
    cache: Mutex<Cache>,
    checks_served: AtomicU64,
    cache_hits: AtomicU64,
    /// A check is running: the watchdog must not idle-reap under it.
    busy: AtomicBool,
    last_activity: Mutex<Instant>,
}

#[derive(Default)]
struct Cache {
    entry: Option<(u64, Vec<Diagnostic>)>,
    /// tsgo's program file list as of the last fill.
    listed: Vec<PathBuf>,
    /// The last fill listed the program and could not fingerprint it (over
    /// the entry cap): see `Shared::fill`.
    too_big: bool,
}

impl Shared {
    fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.last_activity
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
    }

    /// The cached diagnostics, if the tree still matches the last fill.
    fn cached_if_fresh(&self) -> Option<Vec<Diagnostic>> {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let (fp, diagnostics) = cache.entry.as_ref()?;
        (fingerprint(&self.root, &self.tsconfig, &cache.listed) == Some(*fp))
            .then(|| diagnostics.clone())
    }

    /// Cache miss: refresh tsgo's file list, fingerprint BEFORE the check
    /// (an edit during the run must miss next time), run it, store.
    ///
    /// A tree too big to fingerprint can never fill the cache, so the
    /// listing run would be pure cost on every check -- two tsgo runs where
    /// one-shot pays one. Once a fill has found that, later fills first
    /// repeat the walk alone (no tsgo; the project walk is a subset of the
    /// full fingerprint, so while IT is over the cap the full one is too)
    /// and skip the listing until the tree fits again.
    fn fill(&self) -> Result<Vec<Diagnostic>, Diagnostic> {
        let too_big = self.cache.lock().unwrap_or_else(|p| p.into_inner()).too_big;
        let listed = if too_big && fingerprint(&self.root, &self.tsconfig, &[]).is_none() {
            None
        } else {
            crate::list_files(&self.tsconfig, &self.handle).ok()
        };
        let fp = listed
            .as_deref()
            .and_then(|listed| fingerprint(&self.root, &self.tsconfig, listed));
        let diagnostics = crate::check_cancellable(&self.tsconfig, &self.handle)?;
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        // Only a listing that succeeded says anything new about the size;
        // a skipped one leaves the verdict that skipped it.
        if listed.is_some() {
            cache.too_big = fp.is_none();
        }
        match (fp, listed) {
            (Some(fp), Some(listed)) => {
                cache.entry = Some((fp, diagnostics.clone()));
                cache.listed = listed;
            }
            _ => cache.entry = None,
        }
        Ok(diagnostics)
    }
}

/// Daemon main loop. Runs until shutdown request or idle timeout; the state
/// file is written only once the listener is live (clients poll for it).
/// Any setup failure is also recorded in `<state>.error` for
/// `oam daemon status`.
pub fn serve(tsconfig: &Path) -> std::io::Result<()> {
    let tsconfig = std::path::absolute(tsconfig)?;
    let state_file = state_path(&tsconfig);
    create_private_state_dir(state_file.parent().expect("state dir"))?;
    match serve_inner(&tsconfig, &state_file) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::write(sidecar(&state_file, "error"), e.to_string());
            Err(e)
        }
    }
}

fn serve_inner(tsconfig: &Path, state_file: &Path) -> std::io::Result<()> {
    let root = tsconfig
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    // Prove the tsgo this project resolves to before advertising ourselves:
    // a daemon with no usable compiler must fail setup (recorded), not
    // serve OAM-TS0002 for its whole idle life. without_console: this
    // process was spawned DETACHED_PROCESS (spawn_daemon) and has no console
    // for its children to inherit, so on Windows they are spawned windowless
    // rather than each getting a console with a visible window.
    let handle = TsgoHandle::without_console();
    let (tsgo_path, tsgo_version) =
        crate::resolve_tsgo(&root, &handle).map_err(|d| std::io::Error::other(d.message))?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let token = random_token();

    let state = StateFile {
        pid: std::process::id(),
        port,
        token: token.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        tsconfig: tsconfig.to_string_lossy().into_owned(),
        // Recorded from the canonicalized root (NOT this daemon's spawn-arg
        // spelling) so every client spelling of the project compares equal.
        tsgo_lookup: crate::tsgo_lookup(&canonical_root(tsconfig)),
        tsgo_path: tsgo_path.to_string_lossy().into_owned(),
        tsgo_version: tsgo_version.clone(),
    };
    write_state_file(state_file, &serde_json::to_string(&state)?)?;
    // We are up: whatever the previous attempt recorded is history.
    let _ = std::fs::remove_file(sidecar(state_file, "error"));
    let _ = std::fs::remove_file(sidecar(state_file, "spawn-failed"));

    let shared = Arc::new(Shared {
        token,
        tsconfig: tsconfig.to_path_buf(),
        root,
        tsgo_path: state.tsgo_path.clone(),
        tsgo_version,
        handle,
        cache: Mutex::new(Cache::default()),
        checks_served: AtomicU64::new(0),
        cache_hits: AtomicU64::new(0),
        busy: AtomicBool::new(false),
        last_activity: Mutex::new(Instant::now()),
    });
    let (tx, rx) = std::sync::mpsc::channel::<TcpStream>();
    {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || check_worker(rx, shared));
    }
    {
        let shared = Arc::clone(&shared);
        let state_file = state_file.to_path_buf();
        std::thread::spawn(move || idle_watchdog(port, shared, state_file));
    }

    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            // Transient accept failure (EMFILE and friends): don't spin.
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        // handle_connection touches the idle clock once the token matches:
        // a stray connect that never authenticates must not keep the daemon
        // from idling out.
        if !handle_connection(stream, &shared, &tx) {
            // Shutdown: take the in-flight tsgo (if any) down with us, and
            // remove the state file only if it is still OURS — a sibling
            // spawned by a racing client may have overwritten it.
            shared.handle.cancel();
            remove_state_if_owned(state_file);
            return Ok(());
        }
    }
    Ok(())
}

/// Write the state file -- it holds the token -- readable by its owner only
/// from the moment it exists. Unix: created 0600 (a plain write followed by
/// a chmod left it at the umask's mode in between); a file left by an
/// earlier daemon is removed first so the mode applies to a fresh one, and
/// the chmod stays for the case where a sibling daemon re-created it in
/// that gap. Windows: the cache dir is under the user's profile, whose ACL
/// already limits it.
fn write_state_file(state_file: &Path, contents: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let _ = std::fs::remove_file(state_file);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(state_file)?;
        file.write_all(contents.as_bytes())?;
        let _ = std::fs::set_permissions(state_file, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(state_file, contents)
    }
}

/// Is `dir` -- the directory the state files live in -- this user's own to
/// trust? A state file names the port and token a client then believes a
/// verdict from, and the pid `stop`/`retire` may kill, so it is read only
/// from a directory no other account can write into. The usual roots (under
/// the home directory) pass trivially; this matters for the `<temp>/oam`
/// fallback of an environment with no home, which is shared.
///
/// Unix: a real directory (not a symlink), owned by the current user, not
/// writable by group or other. Windows: `%LOCALAPPDATA%` and `%TEMP%` are
/// per-user on every stock configuration; nothing to check.
#[cfg(unix)]
fn state_dir_is_private(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    meta.is_dir() && meta.mode() & 0o022 == 0 && current_uid(dir) == Some(meta.uid())
}

#[cfg(not(unix))]
fn state_dir_is_private(_dir: &Path) -> bool {
    true
}

/// The current effective uid, learned without libc (this crate has no FFI
/// on Unix) from the ownership of a probe file this process creates in
/// `dir`; read through the open handle, so it is the file just created
/// whatever happens to the name. Cached once learned. None = the probe
/// could not be created, which callers treat as "not ours".
#[cfg(unix)]
fn current_uid(dir: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    static UID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    if let Some(uid) = UID.get() {
        return Some(*uid);
    }
    let probe = dir.join(format!(
        ".uid-probe-{}-{}",
        std::process::id(),
        now_millis()
    ));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .ok()?;
    let uid = file.metadata().ok().map(|meta| meta.uid());
    drop(file);
    let _ = std::fs::remove_file(&probe);
    let uid = uid?;
    Some(*UID.get_or_init(|| uid))
}

/// [`state_dir_is_private`], after first narrowing an existing directory to
/// user-only on Unix: one created by an earlier oam under a permissive
/// umask is ours to fix, and the chmod fails on a directory that is not
/// ours, which the check then reports.
fn trusted_state_dir(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    state_dir_is_private(dir)
}

/// Create the state directory, user-only on Unix, and confirm it is one to
/// trust ([`trusted_state_dir`]). The daemon refuses to start otherwise.
fn create_private_state_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    if trusted_state_dir(dir) {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{} is not a directory owned by and writable only by the current user; \
             the type-check daemon keeps no state there (set OAM_CACHE_DIR)",
            dir.display()
        )))
    }
}

/// Delete the state file only when it still records our pid.
fn remove_state_if_owned(state_file: &Path) {
    let owned = std::fs::read_to_string(state_file)
        .ok()
        .and_then(|raw| serde_json::from_str::<StateFile>(&raw).ok())
        .is_some_and(|state| state.pid == std::process::id());
    if owned {
        let _ = std::fs::remove_file(state_file);
    }
}

/// Idle shutdown: once nothing has arrived for `OAM_DAEMON_IDLE_MS` and no
/// check is running, ask our own accept loop to exit (it owns the state
/// file); if that somehow fails, exit directly.
fn idle_watchdog(port: u16, shared: Arc<Shared>, state_file: PathBuf) {
    let idle = idle_shutdown();
    let tick = idle
        .min(Duration::from_secs(1))
        .max(Duration::from_millis(10));
    loop {
        std::thread::sleep(tick);
        if shared.busy.load(Ordering::SeqCst) || shared.idle_for() <= idle {
            continue;
        }
        let answered = send(
            port,
            &Request::Shutdown {
                token: shared.token.clone(),
            },
            SHUTDOWN_TIMEOUT,
        )
        .is_some_and(|r| r.ok);
        if !answered {
            shared.handle.cancel();
            remove_state_if_owned(&state_file);
            std::process::exit(0);
        }
        return;
    }
}

fn respond(stream: &TcpStream, response: &Response) {
    if let Ok(mut line) = serde_json::to_string(response) {
        line.push('\n');
        let _ = (&*stream).write_all(line.as_bytes());
    }
}

/// Every Check, one at a time, off the accept thread — the cache probe runs
/// here too (a fingerprint walk on the accept thread would starve Ping). A
/// client that was queued behind a fill of the same tree is served from
/// that fill.
fn check_worker(rx: Receiver<TcpStream>, shared: Arc<Shared>) {
    for stream in rx {
        shared.busy.store(true, Ordering::SeqCst);
        if let Some(diagnostics) = shared.cached_if_fresh() {
            shared.cache_hits.fetch_add(1, Ordering::Relaxed);
            respond(&stream, &Response::checked(true, diagnostics));
        } else {
            match shared.fill() {
                Ok(diagnostics) => respond(&stream, &Response::checked(false, diagnostics)),
                Err(failure) => respond(&stream, &Response::failure(failure.to_jsonl())),
            }
        }
        shared.busy.store(false, Ordering::SeqCst);
        shared.touch();
    }
}

/// The largest request line the daemon reads. A request is one small JSON
/// object (a command name and the 64-character token); anything longer is
/// not one of ours.
const MAX_REQUEST_BYTES: usize = 4096;

/// One request line off `stream`, bounded in BOTH size and time. This runs
/// on the accept thread before the token is checked, so neither bound may
/// depend on the peer: the line is capped at [`MAX_REQUEST_BYTES`] (a
/// `read_line` grew its buffer for as long as bytes without a newline kept
/// coming), and [`REQUEST_READ_TIMEOUT`] covers the whole line, not each read
/// (a per-read timeout restarts with every byte that arrives). None = the
/// read failed or the time ran out; the connection is dropped unanswered,
/// as a failed read always was. An over-long or newline-less line comes
/// back as far as it was read and fails to parse as a request.
fn read_request_line(stream: &TcpStream) -> Option<String> {
    use std::io::Read;
    let deadline = Instant::now() + REQUEST_READ_TIMEOUT;
    let mut reader = stream;
    let mut bytes: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    while !bytes.contains(&b'\n') && bytes.len() < MAX_REQUEST_BYTES {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())?;
        stream.set_read_timeout(Some(remaining)).ok()?;
        let read = reader.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    let end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .unwrap_or(bytes.len());
    String::from_utf8(bytes[..end].to_vec()).ok()
}

/// Returns false when the daemon should exit (shutdown request).
fn handle_connection(stream: TcpStream, shared: &Shared, worker: &Sender<TcpStream>) -> bool {
    let _ = stream.set_write_timeout(Some(REQUEST_IO_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let Some(line) = read_request_line(&stream) else {
        return true;
    };

    let Ok(request) = serde_json::from_str::<Request>(line.trim()) else {
        respond(&stream, &Response::failure("malformed request"));
        return true;
    };
    let presented = match &request {
        Request::Ping { token } | Request::Check { token } | Request::Shutdown { token } => token,
    };
    if *presented != shared.token {
        respond(&stream, &Response::failure("bad token"));
        return true;
    }
    shared.touch();

    match request {
        Request::Ping { .. } => {
            respond(
                &stream,
                &Response {
                    ok: true,
                    version: Some(env!("CARGO_PKG_VERSION").to_string()),
                    checks_served: Some(shared.checks_served.load(Ordering::Relaxed)),
                    cache_hits: Some(shared.cache_hits.load(Ordering::Relaxed)),
                    tsgo: Some(shared.tsgo_path.clone()),
                    tsgo_version: Some(shared.tsgo_version.clone()),
                    ..Default::default()
                },
            );
            true
        }
        Request::Shutdown { .. } => {
            respond(
                &stream,
                &Response {
                    ok: true,
                    ..Default::default()
                },
            );
            false
        }
        Request::Check { .. } => {
            shared.checks_served.fetch_add(1, Ordering::Relaxed);
            // Always queued, never probed here: cached_if_fresh runs the
            // full fingerprint walk, and on a large tree that would hold
            // the accept thread (and the cache mutex) past the next Ping's
            // 2s budget — the client would conclude the daemon is dead and
            // spawn a duplicate. The worker re-probes the cache first, so a
            // hit still skips tsgo; accept-thread latency stays O(1).
            if let Err(std::sync::mpsc::SendError(stream)) = worker.send(stream) {
                respond(&stream, &Response::failure("daemon check worker is gone"));
            }
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oam-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fnv_is_stable() {
        assert_eq!(fnv1a64(b"oam"), fnv1a64(b"oam"));
        assert_ne!(fnv1a64(b"oam"), fnv1a64(b"oan"));
    }

    #[test]
    fn fingerprint_changes_on_edit() {
        let dir = scratch("fp");
        let tsconfig = dir.join("tsconfig.json");
        std::fs::write(&tsconfig, "{}").unwrap();
        std::fs::write(dir.join("a.ts"), "export const a = 1;").unwrap();
        let before = fingerprint(&dir, &tsconfig, &[]).expect("fingerprints");
        // Size change guarantees a new fingerprint even on coarse mtimes.
        std::fs::write(dir.join("a.ts"), "export const a = 12;").unwrap();
        let after = fingerprint(&dir, &tsconfig, &[]).expect("fingerprints");
        assert_ne!(before, after);
        // Irrelevant files don't participate.
        std::fs::write(dir.join("notes.txt"), "hi").unwrap();
        assert_eq!(after, fingerprint(&dir, &tsconfig, &[]).unwrap());
    }

    #[test]
    fn fingerprint_tracks_node_modules_presence_on_every_ancestor() {
        // A verdict cached with no node_modules (a TS2688 for its missing
        // @types) must not survive the directory coming back; nothing else
        // in the fingerprint sees a reinstall that leaves the lockfile alone.
        let dir = scratch("fp-nm");
        let tsconfig = dir.join("tsconfig.json");
        std::fs::write(&tsconfig, "{}").unwrap();
        let absent = fingerprint(&dir, &tsconfig, &[]).unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        let present = fingerprint(&dir, &tsconfig, &[]).unwrap();
        assert_ne!(absent, present, "a node_modules appearing must invalidate");
        std::fs::remove_dir(dir.join("node_modules")).unwrap();
        assert_eq!(
            absent,
            fingerprint(&dir, &tsconfig, &[]).unwrap(),
            "and its removal restores the earlier fingerprint"
        );
        // The stamp is per ancestor: a hoisted install above the project
        // counts the same way.
        let package = dir.join("packages").join("foo");
        std::fs::create_dir_all(&package).unwrap();
        let nested = package.join("tsconfig.json");
        std::fs::write(&nested, "{}").unwrap();
        let before = fingerprint(&package, &nested, &[]).unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        assert_ne!(before, fingerprint(&package, &nested, &[]).unwrap());
    }

    #[test]
    fn fingerprint_covers_checkjs_json_nested_target_and_new_files() {
        // The blind spots that served stale clean results: .js under
        // checkJs, .json modules, anything under a nested `target` dir,
        // and a file added after the last listing.
        let dir = scratch("fp-wide");
        let tsconfig = dir.join("tsconfig.json");
        std::fs::write(&tsconfig, "{}").unwrap();
        std::fs::create_dir_all(dir.join("src").join("target")).unwrap();
        std::fs::write(dir.join("src").join("j.js"), "x").unwrap();
        std::fs::write(dir.join("src").join("d.json"), "{}").unwrap();
        std::fs::write(dir.join("src").join("target").join("t.ts"), "x").unwrap();
        let base = fingerprint(&dir, &tsconfig, &[]).unwrap();

        std::fs::write(dir.join("src").join("j.js"), "xyz").unwrap();
        let js = fingerprint(&dir, &tsconfig, &[]).unwrap();
        assert_ne!(base, js, "checkJs .js edit must invalidate");

        std::fs::write(dir.join("src").join("d.json"), "{\"a\":1}").unwrap();
        let json = fingerprint(&dir, &tsconfig, &[]).unwrap();
        assert_ne!(js, json, ".json module edit must invalidate");

        std::fs::write(dir.join("src").join("target").join("t.ts"), "xyz").unwrap();
        let nested = fingerprint(&dir, &tsconfig, &[]).unwrap();
        assert_ne!(json, nested, "src/target is NOT a build dir");

        std::fs::write(dir.join("src").join("new.ts"), "x").unwrap();
        let added = fingerprint(&dir, &tsconfig, &[]).unwrap();
        assert_ne!(nested, added, "a new file must invalidate");

        // The root-level `target` (a Rust build dir) stays skipped.
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target").join("build.ts"), "x").unwrap();
        assert_eq!(added, fingerprint(&dir, &tsconfig, &[]).unwrap());
    }

    #[test]
    fn fingerprint_tracks_listed_files_outside_the_root_and_their_removal() {
        let dir = scratch("fp-listed");
        let root = dir.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let tsconfig = root.join("tsconfig.json");
        std::fs::write(&tsconfig, "{}").unwrap();
        let outside = dir.join("types.d.ts");
        std::fs::write(&outside, "declare const x: number;").unwrap();
        let listed = vec![outside.clone()];
        let before = fingerprint(&root, &tsconfig, &listed).unwrap();
        // Different length on purpose: a same-size rewrite inside one mtime
        // clock tick is the documented staleness envelope (see fingerprint's
        // doc), and back-to-back test writes land in the same tick.
        std::fs::write(&outside, "declare const x: string | number;").unwrap();
        let edited = fingerprint(&root, &tsconfig, &listed).unwrap();
        assert_ne!(before, edited, "an @types/extends target outside the root");
        std::fs::remove_file(&outside).unwrap();
        let removed = fingerprint(&root, &tsconfig, &listed).unwrap();
        assert_ne!(edited, removed, "a vanished program file");
    }

    #[test]
    fn fingerprint_catches_files_added_under_out_of_root_dirs() {
        // Regression: tsconfig `"include": ["src", "../shared"]`, then
        // create ../shared/new.ts — the walk never leaves the root and no
        // listing names the new file, so only the parent-dir LISTING stamp
        // of the listed ../shared files can invalidate the cached result.
        // (Listing, not mtime: Linux's coarse clock made the mtime version
        // of this flake on the release builder — same-jiffy create.)
        let dir = scratch("fp-outside-add");
        let root = dir.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let tsconfig = root.join("tsconfig.json");
        std::fs::write(&tsconfig, "{}").unwrap();
        let shared = dir.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let existing = shared.join("a.ts");
        std::fs::write(&existing, "export const a: number = 1;").unwrap();
        let listed = vec![existing.clone()];
        let before = fingerprint(&root, &tsconfig, &listed).unwrap();

        std::fs::write(shared.join("new.ts"), "export const b: string = 1;").unwrap();
        let added = fingerprint(&root, &tsconfig, &listed).unwrap();
        assert_ne!(before, added, "../shared/new.ts must invalidate");

        std::fs::remove_file(shared.join("new.ts")).unwrap();
        let removed = fingerprint(&root, &tsconfig, &listed).unwrap();
        assert_ne!(added, removed, "deleting it must invalidate again");
    }

    #[test]
    fn fingerprint_tracks_extends_targets_and_lockfiles() {
        let dir = scratch("fp-chain");
        let root = dir.join("pkg");
        std::fs::create_dir_all(&root).unwrap();
        let tsconfig = root.join("tsconfig.json");
        std::fs::write(
            &tsconfig,
            "{\n  // comment\n  \"extends\": \"../tsconfig.base\",\n  \"compilerOptions\": { \"strict\": true, },\n}",
        )
        .unwrap();
        let base_cfg = dir.join("tsconfig.base.json");
        std::fs::write(&base_cfg, "{\"compilerOptions\":{\"strict\":false}}").unwrap();
        let chain = tsconfig_chain(&tsconfig);
        assert!(chain.contains(&base_cfg), "chain: {chain:?}");

        let before = fingerprint(&root, &tsconfig, &[]).unwrap();
        std::fs::write(&base_cfg, "{\"compilerOptions\":{\"strict\":true}}").unwrap();
        let after = fingerprint(&root, &tsconfig, &[]).unwrap();
        assert_ne!(before, after, "an extends target above the root");

        // A lockfile above the root (monorepo layout) is watched too.
        std::fs::write(dir.join("pnpm-lock.yaml"), "lockfileVersion: 9").unwrap();
        let locked = fingerprint(&root, &tsconfig, &[]).unwrap();
        assert_ne!(after, locked);
    }

    #[test]
    fn strip_jsonc_handles_comments_trailing_commas_and_strings() {
        let raw = "\u{feff}{ // c\n \"a\": \"x // not a comment\", /* b */ \"b\": [1, 2,], }";
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(raw)).unwrap();
        assert_eq!(parsed["a"], "x // not a comment");
        assert_eq!(parsed["b"], serde_json::json!([1, 2]));
    }

    #[test]
    fn strip_jsonc_drops_a_trailing_comma_followed_by_a_comment() {
        let raw = "{\n  \"a\": 1,\n  // \"b\": 2\n}";
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(raw)).unwrap();
        assert_eq!(parsed, serde_json::json!({ "a": 1 }));
        let raw = "{ \"c\": [1, /* x */ ], \"d\": [2, // y\n /* z */ ] }";
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(raw)).unwrap();
        assert_eq!(parsed, serde_json::json!({ "c": [1], "d": [2] }));
        // A comma before a comment that is followed by more members stays.
        let raw = "{ \"e\": 1, /* x */ \"f\": 2 }";
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(raw)).unwrap();
        assert_eq!(parsed, serde_json::json!({ "e": 1, "f": 2 }));
    }

    #[test]
    fn project_keys_are_path_stable() {
        let a = project_key(Path::new("/p/tsconfig.json"));
        assert_eq!(a, project_key(Path::new("/p/tsconfig.json")));
        assert_ne!(a, project_key(Path::new("/q/tsconfig.json")));
    }

    #[test]
    fn project_key_collapses_spellings_of_one_existing_dir() {
        let dir = scratch("Key-Case");
        let tsconfig = dir.join("tsconfig.json");
        std::fs::write(&tsconfig, "{}").unwrap();
        let canonical = project_key(&tsconfig);
        #[cfg(windows)]
        {
            // NTFS is case-insensitive: the same dir spelled differently.
            let upper =
                PathBuf::from(dir.to_string_lossy().to_ascii_uppercase()).join("tsconfig.json");
            let lower =
                PathBuf::from(dir.to_string_lossy().to_ascii_lowercase()).join("tsconfig.json");
            assert_eq!(canonical, project_key(&upper), "{upper:?}");
            assert_eq!(canonical, project_key(&lower), "{lower:?}");
        }
        #[cfg(unix)]
        {
            let link = dir.with_file_name(format!(
                "{}-link",
                dir.file_name().unwrap().to_string_lossy()
            ));
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            assert_eq!(canonical, project_key(&link.join("tsconfig.json")));
        }
        // A dotted spelling of the same dir too.
        let dotted = dir.join(".").join("tsconfig.json");
        assert_eq!(canonical, project_key(&dotted));
        // A different project stays different, even as a symlink target's twin.
        let other = scratch("key-other");
        std::fs::write(other.join("tsconfig.json"), "{}").unwrap();
        assert_ne!(canonical, project_key(&other.join("tsconfig.json")));
    }

    #[test]
    fn canonical_root_collapses_spellings_so_tsgo_lookup_agrees() {
        // Regression: try_existing compared a tsgo_lookup built from the
        // client's raw spelling against one serve_inner built from the
        // daemon's spawn-arg spelling, so two spellings of one project
        // retired each other's daemon on every alternation.
        let dir = scratch("Lookup-Case");
        let tsconfig = dir.join("tsconfig.json");
        std::fs::write(&tsconfig, "{}").unwrap();
        let base = canonical_root(&tsconfig);
        #[cfg(windows)]
        {
            let upper =
                PathBuf::from(dir.to_string_lossy().to_ascii_uppercase()).join("tsconfig.json");
            let lower =
                PathBuf::from(dir.to_string_lossy().to_ascii_lowercase()).join("tsconfig.json");
            assert_eq!(base, canonical_root(&upper), "{upper:?}");
            assert_eq!(base, canonical_root(&lower), "{lower:?}");
            assert_eq!(
                crate::tsgo_lookup(&canonical_root(&upper)),
                crate::tsgo_lookup(&canonical_root(&lower)),
                "case variants of one project must not retire each other's daemon"
            );
        }
        #[cfg(unix)]
        {
            let link = dir.with_file_name(format!(
                "{}-link",
                dir.file_name().unwrap().to_string_lossy()
            ));
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            let linked = canonical_root(&link.join("tsconfig.json"));
            assert_eq!(base, linked);
            assert_eq!(
                crate::tsgo_lookup(&base),
                crate::tsgo_lookup(&linked),
                "a symlinked spelling must not retire the daemon"
            );
        }
        // A dotted spelling of the same dir too.
        assert_eq!(base, canonical_root(&dir.join(".").join("tsconfig.json")));
    }

    #[test]
    fn cache_root_never_falls_back_to_the_cwd() {
        let temp = PathBuf::from("/tmpdir");
        let bare = CacheEnv {
            override_dir: None,
            local_app_data: None,
            xdg_cache_home: None,
            home: None,
            temp_dir: temp.clone(),
        };
        assert_eq!(resolve_cache_root(&bare), temp.join("oam"));

        let overridden = CacheEnv {
            override_dir: Some(PathBuf::from("/explicit")),
            local_app_data: Some(PathBuf::from("/lad")),
            xdg_cache_home: Some(PathBuf::from("/xdg")),
            home: Some(PathBuf::from("/home/u")),
            temp_dir: temp.clone(),
        };
        assert_eq!(resolve_cache_root(&overridden), PathBuf::from("/explicit"));

        let platform = CacheEnv {
            override_dir: None,
            local_app_data: Some(PathBuf::from("/lad")),
            xdg_cache_home: Some(PathBuf::from("/xdg")),
            home: Some(PathBuf::from("/home/u")),
            temp_dir: temp.clone(),
        };
        let expected = if cfg!(windows) {
            PathBuf::from("/lad").join("oam")
        } else {
            PathBuf::from("/xdg").join("oam")
        };
        assert_eq!(resolve_cache_root(&platform), expected);

        let home_only = CacheEnv {
            override_dir: None,
            local_app_data: None,
            xdg_cache_home: None,
            home: Some(PathBuf::from("/home/u")),
            temp_dir: temp.clone(),
        };
        let expected = if cfg!(windows) {
            temp.join("oam")
        } else {
            PathBuf::from("/home/u").join(".cache").join("oam")
        };
        assert_eq!(resolve_cache_root(&home_only), expected);
    }

    #[test]
    fn cache_env_treats_empty_as_unset_and_never_keeps_a_relative_dir() {
        // An absolute path in this platform's own spelling.
        let abs = std::env::temp_dir().join("oam-cache-env");
        assert!(abs.is_absolute());
        let temp = std::env::temp_dir();

        // Every variable set but empty: all unset, so the temp fallback.
        let empty = CacheEnv::from_lookup(|_| Some(PathBuf::new()), temp.clone());
        assert!(empty.override_dir.is_none());
        assert!(empty.local_app_data.is_none());
        assert!(empty.xdg_cache_home.is_none());
        assert!(empty.home.is_none());
        assert_eq!(resolve_cache_root(&empty), temp.join("oam"));

        // A relative platform dir is ignored; a relative override is kept
        // but made absolute, so nothing derived from it depends on which
        // directory reads it.
        let relative = CacheEnv::from_lookup(|_| Some(PathBuf::from("rel")), temp.clone());
        assert!(relative.local_app_data.is_none());
        assert!(relative.xdg_cache_home.is_none());
        assert!(relative.home.is_none());
        let root = resolve_cache_root(&relative);
        assert!(root.is_absolute(), "{}", root.display());
        assert!(root.ends_with("rel"), "{}", root.display());

        // Absolute values pass through untouched.
        let absolute = CacheEnv::from_lookup(|_| Some(abs.clone()), temp);
        assert_eq!(absolute.override_dir.as_deref(), Some(abs.as_path()));
        assert_eq!(absolute.home.as_deref(), Some(abs.as_path()));
    }

    #[test]
    fn fingerprint_survives_a_directory_it_cannot_list() {
        // One unlistable directory used to abort the whole fingerprint,
        // which made the project permanently uncacheable. A root that does
        // not exist fails read_dir the same way a forbidden one does.
        let dir = scratch("fp-unlistable");
        let tsconfig = dir.join("tsconfig.json");
        std::fs::write(&tsconfig, "{}").unwrap();
        let absent = dir.join("absent");
        let unlistable = fingerprint(&absent, &tsconfig, &[]).expect("still fingerprints");
        // ...and it becoming listable is a change.
        std::fs::create_dir_all(&absent).unwrap();
        let listable = fingerprint(&absent, &tsconfig, &[]).expect("fingerprints");
        assert_ne!(unlistable, listable);
    }

    #[test]
    fn extends_specs_split_into_paths_and_packages() {
        assert!(extends_is_path("./base.json"));
        assert!(extends_is_path("../base"));
        assert!(extends_is_path("/abs/base.json"));
        assert!(!extends_is_path("@acme/tsconfig/base.json"));
        assert!(!extends_is_path("tsconfig-base"));
    }

    #[test]
    fn a_request_line_is_bounded_in_size() {
        // The pre-token read on the accept thread: a peer that sends bytes
        // with no newline must not grow the buffer without limit.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let writer = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            // Ignore the result: the reader stops early and may close.
            let _ = stream.write_all(&vec![b'x'; 64 * 1024]);
        });
        let (stream, _) = listener.accept().unwrap();
        let line = read_request_line(&stream).expect("a capped line, not a failure");
        assert!(line.len() >= MAX_REQUEST_BYTES, "{}", line.len());
        assert!(line.len() < MAX_REQUEST_BYTES + 1024, "{}", line.len());
        drop(stream);
        writer.join().unwrap();

        // A well-formed line comes back without its newline.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let writer = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.write_all(b"{\"cmd\":\"ping\"}\ntrailing").unwrap();
        });
        let (stream, _) = listener.accept().unwrap();
        assert_eq!(
            read_request_line(&stream).as_deref(),
            Some("{\"cmd\":\"ping\"}")
        );
        writer.join().unwrap();
    }

    #[test]
    fn a_silent_peer_releases_the_accept_thread_inside_the_ping_budget() {
        // The pre-token read runs on the accept thread: a peer that connects
        // and sends nothing must give it back well before a real client's
        // Ping gives up and spawns a duplicate daemon.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let started = Instant::now();
        assert_eq!(read_request_line(&stream), None);
        let waited = started.elapsed();
        assert!(waited < PING_TIMEOUT / 2, "{waited:?}");
        drop(peer);
    }

    #[cfg(unix)]
    #[test]
    fn the_state_file_is_user_only_from_creation_and_its_dir_is_checked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("state-private").join("ts-daemons");
        create_private_state_dir(&dir).expect("our own scratch dir is trusted");
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let state = dir.join("abc.json");
        // Over a pre-existing, wider file too.
        std::fs::write(&state, "old").unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_state_file(&state, "{}").unwrap();
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "{}");
        assert_eq!(
            std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // A symlink standing in for the directory is not trusted, whoever
        // owns what it points at.
        let link = dir.with_file_name("ts-daemons-link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(!trusted_state_dir(&link));
        assert!(!trusted_state_dir(&dir.with_file_name("absent")));
    }

    #[test]
    fn sidecar_paths_hang_off_the_state_file() {
        let state = Path::new("/c/ts-daemons/abc.json");
        assert_eq!(
            sidecar(state, "error"),
            PathBuf::from("/c/ts-daemons/abc.json.error")
        );
        assert_eq!(
            sidecar(state, "spawn-failed"),
            PathBuf::from("/c/ts-daemons/abc.json.spawn-failed")
        );
    }

    #[test]
    fn process_image_name_parses_tasklist_csv_and_ps_comm() {
        // tasklist /FO CSV /NH: the image is the first quoted field.
        assert_eq!(
            process_image_name(
                "\"oam.exe\",\"4242\",\"Console\",\"1\",\"12,345 K\"\r\n",
                true
            )
            .as_deref(),
            Some("oam.exe")
        );
        // tasklist's no-match notice has no CSV shape: must parse as None,
        // never as a process name.
        assert_eq!(
            process_image_name(
                "INFO: No tasks are running which match the specified criteria.\r\n",
                true
            ),
            None
        );
        // ps -o comm=: bare name on Linux, full executable path on macOS.
        assert_eq!(process_image_name("oam\n", false).as_deref(), Some("oam"));
        assert_eq!(
            process_image_name("/usr/local/bin/oam\n", false).as_deref(),
            Some("oam")
        );
        assert_eq!(process_image_name("", false), None);
        assert_eq!(process_image_name("   \n\n", true), None);
    }

    #[test]
    fn kill_daemon_identity_requires_exact_oam_image_name() {
        assert!(image_is_oam("oam"));
        assert!(image_is_oam("oam.exe"));
        assert!(image_is_oam("OAM.EXE"), "NTFS spellings vary in case");
        // Substring matches that used to pass and must not: unrelated
        // processes whose listing merely contains "oam".
        assert!(!image_is_oam("roaming-helper.exe"));
        assert!(!image_is_oam("yoam"));
        assert!(!image_is_oam("oamd"));
        assert!(!image_is_oam("oam-helper.exe"));
        assert!(!image_is_oam(""));
    }

    #[test]
    fn kill_daemon_identity_requires_the_daemon_subcommand() {
        assert!(command_line_is_daemon(
            "/usr/local/bin/oam __oamd-ts /p/tsconfig.json"
        ));
        assert!(command_line_is_daemon(
            r#""C:\Program Files\oam\oam.exe" __oamd-ts C:\p\tsconfig.json"#
        ));
        assert!(command_line_is_daemon(r#"oam.exe "__oamd-ts" x"#));
        // Other oam processes share the image name and must not pass.
        assert!(!command_line_is_daemon("oam run server.ts"));
        assert!(!command_line_is_daemon("oam mcp"));
        assert!(!command_line_is_daemon("oam run __oamd-ts-like.ts"));
        assert!(!command_line_is_daemon(""));
    }

    #[test]
    fn this_test_process_is_not_taken_for_a_daemon() {
        // A live pid whose command line has no `__oamd-ts`: the probe must
        // read it (or fail) and never call it the daemon.
        assert!(
            !daemon_command_line(std::process::id())
                .is_some_and(|line| command_line_is_daemon(&line))
        );
        // ...and the same pid must not read as a live OAM process at all:
        // the test binary is oam_ts-<hash>, not oam. Untimed on purpose --
        // the probe spawns tasklist/ps, so its cost is the host's, and
        // asserting on it was the flake this file used to carry.
        assert!(!daemon_process_alive(std::process::id()));
    }

    #[test]
    fn wait_for_daemon_exit_never_kills_a_non_oam_process() {
        // A pid that does not name an oam process -- our own test binary
        // (oam_ts-<hash>), say -- must be probed once and left alone: never
        // spun to the deadline, never killed. The probe is injected because
        // the real one spawns tasklist/ps, whose cost is the host's, not the
        // loop's: ~0.2s idle and tens of seconds on a saturated box, which
        // is what flaked this test under cargo's parallel run.
        let mut probes = 0;
        let mut killed = false;
        wait_for_exit(
            Duration::from_secs(10),
            || {
                probes += 1;
                false
            },
            || killed = true,
        );
        assert_eq!(probes, 1, "a live-but-foreign pid is probed once");
        assert!(!killed, "a foreign pid is never killed");
    }

    #[test]
    fn wait_for_daemon_exit_polls_a_live_pid_to_the_deadline_then_kills() {
        // The other half of the contract: a pid that keeps naming a live oam
        // process is polled (not killed) until the deadline, and then killed
        // -- the bound that keeps an old daemon's delayed cleanup from firing
        // after the caller has respawned.
        let started = Instant::now();
        let mut probes = 0;
        let mut killed = false;
        wait_for_exit(
            Duration::from_millis(200),
            || {
                probes += 1;
                true
            },
            || killed = true,
        );
        let took = started.elapsed();
        assert!(probes > 1, "a live pid is polled, not killed at once");
        assert!(killed, "a still-live pid is killed at the deadline");
        assert!(
            took >= Duration::from_millis(200),
            "the deadline is honoured, not cut short: {took:?}"
        );
    }

    #[test]
    fn spawn_failure_marker_round_trips() {
        let dir = scratch("marker");
        let state = dir.join("x.json");
        assert!(spawn_failure_age(&state).is_none());
        mark_spawn_failed(&state, "gave up");
        let age = spawn_failure_age(&state).expect("marker readable");
        assert!(age < Duration::from_secs(5), "{age:?}");
    }

    #[test]
    fn a_spawn_failure_is_recorded_with_its_reason() {
        // #209: the marker alone let `oam daemon status` report a failed
        // spawn with no last_error until the daemon got round to its own.
        let dir = scratch("marker-reason");
        let state = dir.join("x.json");
        mark_spawn_failed(&state, "daemon did not come up within 5s");
        assert!(spawn_failure_age(&state).is_some());
        assert_eq!(
            last_error(&state).as_deref(),
            Some("daemon did not come up within 5s")
        );
    }

    #[test]
    fn a_spawn_failure_keeps_the_daemons_own_reason() {
        let dir = scratch("marker-keeps");
        let state = dir.join("x.json");
        // The daemon failed first and said why: the client's guess must
        // not replace it.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(sidecar(&state, "error"), "unexpected tsgo version").unwrap();
        mark_spawn_failed(&state, "daemon exited during startup (exit code: 1)");
        assert_eq!(
            last_error(&state).as_deref(),
            Some("unexpected tsgo version")
        );
        // ...and a daemon that fails after the client gave up overwrites
        // the client's reason with its own, as serve() does.
        let late = dir.join("y.json");
        mark_spawn_failed(&late, "daemon did not come up within 5s");
        std::fs::write(sidecar(&late, "error"), "unexpected tsgo version").unwrap();
        assert_eq!(
            last_error(&late).as_deref(),
            Some("unexpected tsgo version")
        );
    }
}
