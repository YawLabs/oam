//! Per-resolver caches for the loader.
//!
//! The original `oam_loader` kept two process-globals (`negative_probe_cache`
//! in `lib.rs` and `tsconfig_cache` in `tsconfig.rs`) via `OnceLock<Mutex<...>>`.
//! That worked for short-lived CLI invocations (`oam run` is a fresh process)
//! but a longer-lived process -- a daemon, an LSP, a test harness that drives
//! many resolves, an MCP server -- can have the same `oam_loader` instance
//! resolve before and after a project layout change (e.g. `oam install` adds
//! a new `node_modules/foo` or rewrites `tsconfig.json`). The process-global
//! cache would return the stale "not found" / stale parsed config.
//!
//! `Resolver` owns the caches. Construct one per long-lived scope; call
//! `clear_caches()` after any project layout mutation. The free functions
//! (`resolve_import`, `transpile_typescript`, ...) keep their existing
//! signatures by routing through a thread-local default `Resolver` -- so
//! existing callers and tests are unaffected.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use oam_diagnostics::{Diagnostic, Origin, Severity};

/// A loaded tsconfig entry: either a parsed `PathsConfig` (may be empty) or
/// the explicit `None` we cached for a tsconfig that had no `paths` field.
pub type TsconfigEntry = Option<crate::tsconfig::TsconfigInfo>;

/// Owns the per-resolver caches that used to be process-globals.
#[derive(Default)]
pub struct Resolver {
    /// Paths confirmed NOT to exist on a recent resolve. Speeds up repeated
    /// misses for the same specifier across the same resolver scope. Only a
    /// shortcut past candidates that lose to a later one: before a resolve
    /// fails, every cached miss it relied on is stat'd again.
    negative_probes: Mutex<HashSet<PathBuf>>,
    /// `tsconfig.json` path -> parsed paths config. None = file existed but
    /// had no paths (so we don't re-stat it).
    tsconfigs: Mutex<HashMap<PathBuf, TsconfigEntry>>,
    /// Directory -> the nearest `tsconfig.json` at or above it (None =
    /// walked to the root and found nothing). Consulted before any stat, so
    /// a project with no tsconfig pays the ancestor walk once per
    /// directory, not once per resolve. Carries a generation stamp so
    /// `clear_caches` cannot be silently undone by an in-flight walk's
    /// back-fill (see `nearest_tsconfig_from_dir`).
    tsconfig_dirs: Mutex<TsconfigDirCache>,
    /// `fs::canonicalize` answers (already verbatim-stripped) for paths that
    /// exist. The engine keys every module by its canonical path and each
    /// resolve canonicalizes its result; the same handful of files came up
    /// hundreds of times per run on a warm MCP server start (measured: 987
    /// duplicate canonicalize calls for a 151-module graph). Only successful
    /// canonicalizations are cached -- a failed one can turn into a success
    /// when a file appears -- and `clear_caches` drops them.
    realpaths: Mutex<HashMap<PathBuf, PathBuf>>,
    /// Directory -> the nearest `package.json` at or above it, recorded only
    /// when one was found (see [`Resolver::package_scope`]): cuts the
    /// ancestor `is_file` walk (556 walks / 340 repeats per warm run) to one
    /// stat per directory. Cleared by `clear_caches`.
    package_scopes: Mutex<HashMap<PathBuf, PathBuf>>,
    /// Local generation of the filesystem-layout memos: bumped by every
    /// clear (`clear_caches`, `fs_layout_changed`, a global sync). A lookup
    /// snapshots it before reading the filesystem and a memo fill skips its
    /// insert when the generation moved, so a fill that read the old layout
    /// cannot land after the invalidation it raced.
    layout_gen: AtomicU64,
    /// The [`LAYOUT_EPOCH`] value this resolver last synced to. Only the
    /// thread-local default resolvers (`follows_global_layout`) consult the
    /// global epoch; an explicit `Resolver` is its owner's to clear, as
    /// [`default_clear_caches`]' scope note says.
    layout_seen: AtomicU64,
    /// True for the thread-local default resolvers [`default_resolver`]
    /// hands out: they drop their layout memos whenever
    /// [`default_fs_layout_changed`] has announced a change. False for
    /// `Resolver::new()`.
    follows_global_layout: bool,
}

/// Process-wide filesystem-layout epoch. Bumped by
/// [`default_fs_layout_changed`] -- which the engine's fs ops call after a
/// rename, symlink, link, unlink, rm or mkdir -- so every thread's default
/// `Resolver` drops its layout memos on its next lookup. A layout change can
/// run on any thread (an async fs op's blocking work, a worker script), while
/// each thread's default resolver lives on its own thread; the counter is
/// what reaches them all without a lock.
static LAYOUT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// What `Resolver::probe_file` learned about one candidate path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileProbe {
    /// Stat'd just now: a file.
    File,
    /// Stat'd just now: not a file (and now recorded in the negative cache).
    Missing,
    /// Not stat'd: the negative cache says it was missing earlier.
    CachedMissing,
}

/// The tsconfig discovery cache plus the generation stamp guarding its
/// back-fill.
#[derive(Default)]
struct TsconfigDirCache {
    /// Bumped by every `clear_caches`. A discovery walk snapshots it before
    /// touching the filesystem and re-checks it under the lock before
    /// back-filling: without the check, a walk racing a `clear_caches` could
    /// re-insert its pre-clear answers AFTER the clear, leaving a
    /// `tsconfig.json` written just before the clear invisible to every
    /// subsequent resolve.
    generation: u64,
    map: HashMap<PathBuf, Option<PathBuf>>,
}

impl Resolver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop every cached entry. Call this when the project layout has
    /// changed (e.g. after `oam install`, after editing `tsconfig.json`).
    pub fn clear_caches(&self) {
        self.negative_probes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.tsconfigs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut dirs = self.tsconfig_dirs.lock().unwrap_or_else(|e| e.into_inner());
        dirs.map.clear();
        dirs.generation = dirs.generation.wrapping_add(1);
        drop(dirs);
        self.clear_layout_memos();
    }

    /// Forget this resolver's filesystem-layout memos (`realpaths`,
    /// `package_scopes`): after a rename, a symlink or hard link, an unlink,
    /// rm, mkdir, mkdtemp or write. `clear_caches` calls this too. Only this
    /// resolver is reached; [`default_fs_layout_changed`] is the process-wide
    /// announce the engine's fs ops call.
    pub fn fs_layout_changed(&self) {
        self.clear_layout_memos();
    }

    /// Drop the layout memos and move the local generation on, so a fill
    /// that read the tree before this cannot insert after it.
    fn clear_layout_memos(&self) {
        // Bump FIRST: a fill that snapshotted the old generation must see the
        // moved generation when it checks under the cache lock, so it cannot
        // re-insert after the clear.
        self.layout_gen.fetch_add(1, Ordering::SeqCst);
        self.realpaths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.package_scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// A default resolver drops its layout memos if a layout change has been
    /// announced (`default_fs_layout_changed`) since it last looked. Runs at
    /// the top of every lookup that reads them: the common case is one
    /// relaxed load and no lock.
    fn sync_layout(&self) {
        if !self.follows_global_layout {
            return;
        }
        let global = LAYOUT_EPOCH.load(Ordering::SeqCst);
        if self.layout_seen.load(Ordering::Relaxed) != global {
            self.clear_layout_memos();
            self.layout_seen.store(global, Ordering::SeqCst);
        }
    }

    /// Snapshot for the fill-race guard: `(local generation, global epoch)`.
    /// `0` for the global when this resolver does not follow it.
    fn layout_mark(&self) -> (u64, u64) {
        let global = if self.follows_global_layout {
            LAYOUT_EPOCH.load(Ordering::SeqCst)
        } else {
            0
        };
        (self.layout_gen.load(Ordering::SeqCst), global)
    }

    /// Whether nothing that invalidates the layout memos has happened since
    /// `mark` was taken: checked after taking the memo's cache lock (every
    /// caller checks under its lock), so a concurrent clear cannot interleave
    /// between the check and the insert.
    fn layout_still_at(&self, mark: (u64, u64)) -> bool {
        let (generation, global) = mark;
        self.layout_gen.load(Ordering::SeqCst) == generation && self.layout_mark().1 == global
    }

    /// `fs::canonicalize(path)` (verbatim prefix stripped), memoized per
    /// resolver. Only hits are cached: a miss falls through to the filesystem
    /// every time so a file created after a failed lookup is still found.
    /// Returns `None` on the same errors `fs::canonicalize` does. Dropped by
    /// `clear_caches` and by any announced layout change
    /// ([`default_fs_layout_changed`]).
    pub fn canonicalize(&self, path: &Path) -> Option<PathBuf> {
        self.sync_layout();
        {
            let cache = self.realpaths.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = cache.get(path) {
                return Some(hit.clone());
            }
        }
        let mark = self.layout_mark();
        let real = crate::pathutil::canonicalize_stripped(path)?;
        let mut cache = self.realpaths.lock().unwrap_or_else(|e| e.into_inner());
        // The canonicalize read the tree before any layout change since: its
        // answer may describe the layout that was just replaced.
        if self.layout_still_at(mark) {
            cache.insert(path.to_path_buf(), real.clone());
        }
        Some(real)
    }

    /// The nearest `package.json` above `path` (as `package_scope` walks it),
    /// memoized per starting directory. Only the directory a walk started in
    /// (and the directories it passed through below a FOUND manifest) are
    /// recorded, and only for a found manifest: a `None` stays uncached so a
    /// package.json created later in the same run is still found, matching
    /// the negative-probe cache's contract. Cleared by `clear_caches` and by
    /// any announced layout change.
    pub(crate) fn package_scope(&self, path: &Path) -> Option<PathBuf> {
        self.sync_layout();
        let start = path.parent()?;
        {
            let cache = self
                .package_scopes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = cache.get(start) {
                return Some(hit.clone());
            }
        }
        let mark = self.layout_mark();
        let mut visited: Vec<PathBuf> = Vec::new();
        let mut dir = Some(start);
        let mut found: Option<PathBuf> = None;
        while let Some(current) = dir {
            {
                let cache = self
                    .package_scopes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(hit) = cache.get(current) {
                    found = Some(hit.clone());
                    break;
                }
            }
            if current
                .file_name()
                .is_some_and(|name| name == "node_modules")
            {
                break;
            }
            let manifest_path = current.join("package.json");
            if manifest_path.is_file() {
                found = Some(manifest_path);
                visited.push(current.to_path_buf());
                break;
            }
            visited.push(current.to_path_buf());
            dir = current.parent();
        }
        // Same rule as `canonicalize`: a walk that straddled a layout change
        // tells nothing about the layout that exists now.
        if let Some(found) = &found {
            // Lock first, then check the generation: a clear that ran after
            // the walk must not be undone by this insert.
            let mut cache = self
                .package_scopes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.layout_still_at(mark) {
                for visited_dir in visited {
                    cache.insert(visited_dir, found.clone());
                }
            }
        }
        found
    }

    pub(crate) fn tsconfigs(&self) -> &Mutex<HashMap<PathBuf, TsconfigEntry>> {
        &self.tsconfigs
    }

    /// Nearest `tsconfig.json` at or above `referrer` (a file or a
    /// directory), through this resolver's discovery cache. Pure discovery:
    /// no parsing, no node_modules boundary (that applies when the OPTIONS
    /// are consumed). None when no ancestor has one.
    pub fn find_tsconfig(&self, referrer: &Path) -> Option<PathBuf> {
        crate::tsconfig::find_tsconfig_with(self, referrer)
    }

    /// The cached ancestor walk behind `find_tsconfig`: every directory
    /// visited on the way to an answer is recorded with that answer, so the
    /// next lookup from anywhere in the same subtree is a single map hit.
    pub(crate) fn nearest_tsconfig_from_dir(&self, start: PathBuf) -> Option<PathBuf> {
        // Snapshot the generation BEFORE any filesystem probe: every answer
        // this walk produces is only as fresh as the cache state right now,
        // and the back-fill below must not outlive a concurrent clear.
        let generation = self
            .tsconfig_dirs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        let mut visited: Vec<PathBuf> = Vec::new();
        let mut dir = start;
        let found = loop {
            {
                let cache = self.tsconfig_dirs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(hit) = cache.map.get(&dir) {
                    break hit.clone();
                }
            }
            let candidate = dir.join("tsconfig.json");
            visited.push(dir.clone());
            if candidate.is_file() {
                break Some(candidate);
            }
            if !dir.pop() {
                break None;
            }
        };
        self.backfill_tsconfig_dirs(generation, visited, &found);
        found
    }

    /// Record a completed walk's answers, unless a `clear_caches` intervened
    /// since `generation` was snapshotted -- those answers predate the clear,
    /// and inserting them would resurrect exactly the staleness the clear
    /// existed to drop.
    fn backfill_tsconfig_dirs(
        &self,
        generation: u64,
        visited: Vec<PathBuf>,
        found: &Option<PathBuf>,
    ) {
        let mut cache = self.tsconfig_dirs.lock().unwrap_or_else(|e| e.into_inner());
        if cache.generation != generation {
            return;
        }
        for visited_dir in visited {
            cache.map.insert(visited_dir, found.clone());
        }
    }

    /// Resolve a `require()` specifier from the CJS module at `referrer`,
    /// through this resolver's caches. See the free `resolve_require` for
    /// the algorithm.
    pub fn resolve_require(&self, specifier: &str, referrer: &Path) -> Result<PathBuf, Diagnostic> {
        crate::npm::resolve_require_with(self, specifier, referrer)
    }

    /// Whether `path` is a file, consulting the negative cache first: a path
    /// recorded as missing answers `CachedMissing` WITHOUT touching the
    /// filesystem, so that answer can be stale (the file may have been
    /// created since). A caller about to report a failure must confirm such
    /// candidates with `restat_file` first -- `probe_candidates` does.
    pub(crate) fn probe_file(&self, path: &Path) -> FileProbe {
        {
            let neg = self
                .negative_probes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if neg.contains(path) {
                return FileProbe::CachedMissing;
            }
        }
        if crate::pathutil::is_file(path) {
            FileProbe::File
        } else {
            self.negative_probes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path.to_path_buf());
            FileProbe::Missing
        }
    }

    /// Stat `path` regardless of the negative cache, and bring the cache up
    /// to date with the answer. The slow path behind a `CachedMissing`: a
    /// resolve never FAILS on a cached miss alone, so a module written after
    /// a failed `import()` is found by the next one, as in node.
    pub(crate) fn restat_file(&self, path: &Path) -> bool {
        let is_file = crate::pathutil::is_file(path);
        let mut neg = self
            .negative_probes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if is_file {
            neg.remove(path);
        } else {
            neg.insert(path.to_path_buf());
        }
        is_file
    }

    /// Resolve an import specifier as written in the module at `referrer`.
    ///
    /// Relative + absolute paths: candidate order for './x' is exact (if it has
    /// an extension), TS-source fallback for JS extensions ('./x.js' -> x.ts
    /// then x.tsx, './x.jsx' -> x.tsx, './x.mjs' -> x.mts, './x.cjs' -> x.cts;
    /// the tsc rewrite convention), then extensionless probing (.ts, .tsx,
    /// .mts, .js, .jsx, .mjs) and directory index (index.ts, index.tsx,
    /// index.js, index.jsx) -- see `probe_candidates`.
    ///
    /// Bare specifiers resolve via tsconfig paths (if a tsconfig.json is found
    /// in the referrer's ancestor tree) then the Node ESM node_modules walk.
    ///
    /// `node:` / `oam:` specifiers resolve to virtual builtin paths.
    /// `node:`-prefixed builtins not yet in wave 1 surface OAM-MOD0006.
    ///
    /// Successful file resolutions are realpath'd (Node's default
    /// no-preserve-symlinks semantics): the module's identity is its real
    /// location, which is what makes pnpm symlink/junction layouts resolve
    /// transitive deps correctly.
    pub fn resolve_import(&self, specifier: &str, referrer: &Path) -> Result<PathBuf, Diagnostic> {
        self.resolve_import_inner(specifier, referrer)
            .map(crate::pathutil::finalize_resolved)
    }

    fn resolve_import_inner(
        &self,
        specifier: &str,
        referrer: &Path,
    ) -> Result<PathBuf, Diagnostic> {
        let specifier = &*url_specifier_input(specifier);
        // Shapes that are invalid as ESM specifiers everywhere — npm resolution
        // will never fix these, so they get their own diagnostic, not MOD0002.
        if specifier.is_empty() || specifier == "." || specifier == ".." || specifier.contains('\\')
        {
            return Err(Diagnostic::new(
                "OAM-MOD0004",
                Severity::Error,
                Origin::Resolve,
                format!(
                    "invalid module specifier '{specifier}' in {}: use './name' / '../name' with forward slashes",
                    referrer.display()
                ),
            ));
        }

        // file: URLs are valid ESM specifiers (static and dynamic import):
        // convert to a filesystem path and probe like any absolute import.
        // Other URL schemes (data:, https:) are unsupported and fall through
        // to the bare-specifier diagnostics below.
        if specifier
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
        {
            let raw = crate::pathutil::file_url_to_path(specifier).map_err(|why| {
                Diagnostic::new(
                    "OAM-MOD0002",
                    Severity::Error,
                    Origin::Resolve,
                    format!(
                        "cannot resolve '{specifier}' in {}: {why}",
                        referrer.display()
                    ),
                )
            })?;
            let (found, candidates) = crate::probe_candidates(self, &raw);
            return found.ok_or_else(|| {
                Diagnostic::new(
                    "OAM-MOD0001",
                    Severity::Error,
                    Origin::Resolve,
                    format!(
                        "cannot resolve '{specifier}' from {} (tried {})",
                        referrer.display(),
                        candidates
                            .iter()
                            .map(|c| c.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
            });
        }

        let is_relative = specifier.starts_with("./") || specifier.starts_with("../");
        let is_root_relative = specifier.starts_with('/');
        if !is_relative && !is_root_relative && !Path::new(specifier).is_absolute() {
            // Builtins bypass tsconfig paths entirely: Node guarantees node:
            // (and bare builtin names) never hit userland resolution, and
            // require() in the same project would disagree otherwise — two
            // identities for 'fs' in one run. oam: runtime modules get the
            // same guarantee. (`resolve_require_inner` hoists the identical
            // guard above its paths block.)
            if crate::is_builtin_specifier(specifier) {
                return crate::npm::resolve_bare_in(
                    self,
                    specifier,
                    referrer,
                    crate::npm::ResolveMode::Import,
                );
            }
            // Bare specifier: tsconfig paths get first crack (plan §2.6 — the
            // resolver honors tsconfig exactly as tsgo does), then the Node ESM
            // node_modules walk.
            let mut consulted_paths = false;
            if let Some(config) = crate::tsconfig::load_for_with(self, referrer) {
                consulted_paths = true;
                for raw in crate::tsconfig::match_specifier(&config, specifier) {
                    if let (Some(found), _) = crate::probe_candidates(self, &raw) {
                        return Ok(found);
                    }
                }
            }
            return crate::npm::resolve_bare_in(
                self,
                specifier,
                referrer,
                crate::npm::ResolveMode::Import,
            )
            .map_err(|mut failure| {
                if consulted_paths && failure.code == "OAM-MOD0002" {
                    failure
                        .message
                        .push_str(" (tsconfig paths were consulted; no pattern produced a file)");
                }
                failure
            });
        }

        let raw = if is_relative {
            let base = referrer.parent().unwrap_or_else(|| Path::new("."));
            base.join(specifier)
        } else if is_root_relative && !Path::new(specifier).is_absolute() {
            // Windows: '/x' is drive-relative — anchor it at the referrer's root
            // so behavior matches POSIX ('/' = filesystem root of the referrer).
            let mut root: PathBuf = referrer
                .components()
                .take_while(|c| {
                    matches!(
                        c,
                        std::path::Component::Prefix(_) | std::path::Component::RootDir
                    )
                })
                .collect();
            root.push(specifier.trim_start_matches('/'));
            root
        } else {
            PathBuf::from(specifier)
        };

        let (found, candidates) = crate::probe_candidates(self, &raw);
        found.ok_or_else(|| {
            Diagnostic::new(
                "OAM-MOD0001",
                Severity::Error,
                Origin::Resolve,
                format!(
                    "cannot resolve '{specifier}' from {} (tried {})",
                    referrer.display(),
                    candidates
                        .iter()
                        .map(|c| c.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
        })
    }
}

/// An import specifier node resolves as a URL -- a relative one (`./`,
/// `../`, `/`, resolved against the importer's URL) or a `file:` URL -- with
/// the WHATWG URL parser's input clean-up applied: leading and trailing C0
/// controls and spaces dropped and every tab, LF and CR removed. Measured on
/// node v22.22.2: `import("./esm.mjs ")`, `import("./es\tm.mjs")` and
/// `import(" file:///.../esm.mjs")` all load `esm.mjs`, while
/// `import(" ./esm.mjs")` (not relative, so a bare name) and a bare
/// specifier are left alone. Before the resolver probed the namespaced path
/// a trailing space reached Win32, which dropped it.
fn url_specifier_input(specifier: &str) -> std::borrow::Cow<'_, str> {
    let c0_or_space = |c: char| c <= ' ';
    let leading_trimmed = specifier.trim_start_matches(c0_or_space);
    let url = if leading_trimmed
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
    {
        leading_trimmed
    } else if specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier.starts_with('/')
    {
        specifier
    } else {
        return std::borrow::Cow::Borrowed(specifier);
    };
    let url = url.trim_end_matches(c0_or_space);
    if url.contains(['\t', '\n', '\r']) {
        std::borrow::Cow::Owned(url.replace(['\t', '\n', '\r'], ""))
    } else {
        std::borrow::Cow::Borrowed(url)
    }
}

// ── Thread-local default Resolver ────────────────────────────────────────
//
// The free functions in `oam_loader` (the existing public API) need a
// `&Resolver`. We keep them working without forcing every caller to
// construct one by routing them through a per-thread default. Each thread
// gets its own default `Resolver` lazily, so a long-lived daemon with many
// worker threads won't see one thread's `clear_caches()` wipe another's
// work-in-progress -- each thread's default is isolated.
//
// The thread-local OWNS its `Resolver` (behind an `Rc`, so a caller can hold
// it across a resolve without borrowing the thread-local slot). It is dropped
// with the thread: a worker thread resolves imports through this default too,
// and worker threads come and go, so a leaked per-thread resolver -- with its
// negative-probe and tsconfig maps -- would be lost memory on every worker
// exit.

thread_local! {
    static DEFAULT: std::rc::Rc<Resolver> = std::rc::Rc::new(Resolver::for_default());
}

impl Resolver {
    /// The thread-local default's constructor: a `Resolver::new()` that
    /// follows the process-wide [`LAYOUT_EPOCH`] (see [`default_fs_layout_changed`]).
    fn for_default() -> Resolver {
        Resolver {
            follows_global_layout: true,
            layout_seen: AtomicU64::new(LAYOUT_EPOCH.load(Ordering::SeqCst)),
            ..Resolver::new()
        }
    }
}

/// The current thread's default `Resolver` (a cheap handle to it; the
/// resolver itself lives until the thread exits). Free functions call this
/// to preserve backward-compatible behavior. Long-lived consumers (CLI
/// tools, daemons) should construct their own `Resolver` and pass it
/// explicitly via the `*_with` variants.
pub fn default_resolver() -> std::rc::Rc<Resolver> {
    DEFAULT.with(std::rc::Rc::clone)
}

/// Drop every cache entry on the current thread's default `Resolver`.
/// `oam install` calls this so a same-process `oam run` after `oam install`
/// sees the freshly-installed files instead of a stale "not found".
///
/// **Scope note**: this is thread-local. The default `Resolver` is one per
/// thread, so this clear affects ONLY the calling thread. A worker thread
/// that resolves AFTER another thread's install has its own `Resolver`
/// and its own (possibly stale) cache. For a multi-threaded embedder
/// (server worker pool, daemon), construct one shared `Resolver` and call
/// `clear_caches()` on it after layout-mutating operations -- do not rely
/// on the thread-local default for cross-thread cache invalidation. For
/// the single-thread CLI use case (`oam install` exits the process, then
/// a fresh `oam run` is a new process) this scope is sufficient.
pub fn default_clear_caches() {
    default_resolver().clear_caches();
}

/// The filesystem layout changed (an fs op renamed, symlinked, linked,
/// unlinked, removed or made a directory): bump [`LAYOUT_EPOCH`] so every
/// thread's default `Resolver` drops its realpath and package-scope memos on
/// its next lookup, whichever thread ran the op (`spawn_fs_layout_op` calls
/// this once the op's work is done, success or not -- a partial rm is still
/// a change). Cheaper than [`default_clear_caches`], and it leaves the
/// tsconfig and negative-probe caches alone. An explicit `Resolver`
/// (`Resolver::new()`) does not follow the epoch; its owner clears it with
/// [`Resolver::clear_caches`], as the [`default_clear_caches`] scope note
/// says.
pub fn default_fs_layout_changed() {
    LAYOUT_EPOCH.fetch_add(1, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_specifier_gets_the_url_parsers_input_clean_up() {
        for (input, cleaned) in [
            ("./esm.mjs ", "./esm.mjs"),
            ("./esm.mjs\t", "./esm.mjs"),
            ("./es\tm.mjs", "./esm.mjs"),
            ("./es\nm.mjs", "./esm.mjs"),
            ("./esm.mjs\u{1}", "./esm.mjs"),
            ("../x.mjs  ", "../x.mjs"),
            ("/x.mjs ", "/x.mjs"),
            (" file:///C:/x.mjs ", "file:///C:/x.mjs"),
            ("./esm.mjs.", "./esm.mjs."),
            (" ./esm.mjs", " ./esm.mjs"),
            ("pkg ", "pkg "),
        ] {
            assert_eq!(url_specifier_input(input), cleaned, "{input:?}");
        }
        assert!(matches!(
            url_specifier_input("./esm.mjs"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    /// The negative probe cache is a shortcut, never the reason a resolve
    /// fails: a module written after a failed `import()` is found by the next
    /// one (node stats every time), with no `clear_caches` in between.
    #[test]
    fn a_file_created_after_a_failed_resolve_is_found_by_the_next_one() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oam-resolver-negcache-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("entry.mjs");
        std::fs::write(&entry, "").unwrap();
        let resolver = Resolver::new();

        for specifier in ["./gen.mjs", "./late"] {
            let err = resolver
                .resolve_import(specifier, &entry)
                .expect_err("nothing there yet");
            assert_eq!(err.code, "OAM-MOD0001", "{specifier}: {err:?}");
        }
        let gen_path = dir.join("gen.mjs");
        assert_eq!(resolver.probe_file(&gen_path), FileProbe::CachedMissing);

        std::fs::write(&gen_path, "export default 1;\n").unwrap();
        std::fs::write(dir.join("late.js"), "export default 2;\n").unwrap();
        let found = resolver
            .resolve_import("./gen.mjs", &entry)
            .expect("the file written after the failed resolve is found");
        assert!(found.ends_with("gen.mjs"), "got {found:?}");
        // An extensionless specifier: the candidate that now exists is found
        // among several cached misses.
        let late = resolver
            .resolve_import("./late", &entry)
            .expect("late.js is found");
        assert!(late.ends_with("late.js"), "got {late:?}");
        // And the cache caught up with the filesystem.
        assert_eq!(resolver.probe_file(&gen_path), FileProbe::File);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_caches_is_not_undone_by_a_stale_backfill() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oam-resolver-genguard-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let resolver = Resolver::new();

        // A walk snapshots the generation, then a clear intervenes before its
        // back-fill lands (the race, driven by hand so it is deterministic).
        let stale_generation = resolver
            .tsconfig_dirs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        resolver.clear_caches();
        resolver.backfill_tsconfig_dirs(stale_generation, vec![dir.clone()], &None);
        assert!(
            resolver
                .tsconfig_dirs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .map
                .is_empty(),
            "a back-fill from before the clear must be dropped"
        );

        // The reason it matters: a tsconfig.json written just before the
        // clear is FOUND by the next lookup. Had the stale None landed, this
        // directory would answer None forever.
        std::fs::write(dir.join("tsconfig.json"), "{}").unwrap();
        assert_eq!(
            resolver.nearest_tsconfig_from_dir(dir.clone()),
            Some(dir.join("tsconfig.json"))
        );

        // A current-generation back-fill still lands (the cache still caches).
        let current = resolver
            .tsconfig_dirs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        let sub = dir.join("sub");
        resolver.backfill_tsconfig_dirs(current, vec![sub.clone()], &None);
        assert!(
            resolver
                .tsconfig_dirs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .map
                .contains_key(&sub)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The realpath memo answers the canonical path, is dropped by
    /// `clear_caches`, and never caches a miss (a file created after a failed
    /// canonicalize is still found).
    #[test]
    fn realpath_memo_hits_misses_and_clears() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oam-resolver-realpath-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mod.js");
        let resolver = Resolver::new();

        assert_eq!(
            resolver.canonicalize(&file),
            None,
            "a missing file is a miss, not cached"
        );
        std::fs::write(&file, "export default 1;\n").unwrap();
        let real = resolver.canonicalize(&file).expect("now it exists");
        assert_eq!(real, crate::pathutil::canonicalize_stripped(&file).unwrap());
        assert_eq!(
            resolver.canonicalize(&file),
            Some(real.clone()),
            "second lookup is a hit"
        );
        resolver.clear_caches();
        assert!(
            resolver
                .realpaths
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "clear_caches drops the realpath memo"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The package_scope memo records a FOUND manifest for every directory it
    /// walked, shares the answer with a sibling file's scope, drops it on
    /// `clear_caches`, and does not cache a `None` (a package.json added
    /// later in the run is still found).
    #[test]
    fn package_scope_memo_shares_a_found_manifest_and_never_caches_none() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("oam-resolver-scope-{}-{nanos}", std::process::id()));
        let nested = dir.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        let resolver = Resolver::new();
        let file = nested.join("mod.js");

        assert_eq!(
            resolver.package_scope(&file),
            None,
            "no manifest anywhere above"
        );
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        assert_eq!(
            resolver.package_scope(&file),
            Some(dir.join("package.json")),
            "the None was not cached; the new manifest is found"
        );
        // The walk memoized every directory it passed, including the start.
        let cache = resolver
            .package_scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for d in [&nested, &dir.join("a"), &dir] {
            assert_eq!(cache.get(d), Some(&dir.join("package.json")), "{d:?}");
        }
        drop(cache);
        // A sibling file under the same scope answers from the memo.
        let sibling = dir.join("a").join("other.js");
        assert_eq!(
            resolver.package_scope(&sibling),
            Some(dir.join("package.json"))
        );
        resolver.clear_caches();
        assert!(
            resolver
                .package_scopes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "clear_caches drops the package_scope memo"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `fs_layout_changed` drops both layout memos at once: a file renamed
    /// away is a miss again at its old path, and a package.json removed is no
    /// longer the scope of the files under it. An announced change reaches a
    /// default resolver without a direct clear; an explicit one is untouched.
    #[test]
    fn fs_layout_changed_drops_the_realpath_and_package_scope_memos() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oam-resolver-layout-{}-{nanos}",
            std::process::id()
        ));
        let nested = dir.join("pkg").join("src");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.join("pkg").join("package.json"), "{}").unwrap();
        let file = nested.join("mod.js");
        std::fs::write(&file, "export default 1;\n").unwrap();
        let resolver = Resolver::new();

        assert!(resolver.canonicalize(&file).is_some());
        assert_eq!(
            resolver.package_scope(&file),
            Some(dir.join("pkg").join("package.json"))
        );
        // The layout moves under the memo without anyone clearing it.
        std::fs::rename(&file, nested.join("moved.js")).unwrap();
        std::fs::remove_file(dir.join("pkg").join("package.json")).unwrap();
        assert!(
            resolver.canonicalize(&file).is_some(),
            "the memo still answers for the old path until invalidated"
        );
        assert_eq!(
            resolver.package_scope(&file),
            Some(dir.join("pkg").join("package.json")),
            "and still names the removed manifest until invalidated"
        );

        resolver.fs_layout_changed();
        assert_eq!(
            resolver.canonicalize(&file),
            None,
            "after invalidation the renamed-away path is a miss again"
        );
        assert_eq!(
            resolver.package_scope(&file),
            None,
            "and the removed manifest is no longer the scope"
        );
        assert!(resolver.canonicalize(&nested.join("moved.js")).is_some());

        // An announce alone (what an fs op does) reaches a default resolver
        // without a direct clear; an explicit `Resolver::new()` is its
        // owner's to clear and keeps its memo.
        let explicit = Resolver::new();
        let default_like = Resolver::for_default();
        assert!(explicit.canonicalize(&nested.join("moved.js")).is_some());
        assert!(
            default_like
                .canonicalize(&nested.join("moved.js"))
                .is_some()
        );
        std::fs::rename(nested.join("moved.js"), &file).unwrap();
        default_fs_layout_changed();
        assert_eq!(
            default_like.canonicalize(&nested.join("moved.js")),
            None,
            "an announced layout change invalidates a default resolver without a direct call"
        );
        assert!(default_like.canonicalize(&file).is_some());
        assert!(
            explicit.canonicalize(&nested.join("moved.js")).is_some(),
            "an explicit Resolver is not touched by the announce"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
