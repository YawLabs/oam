//! oam_engine: the V8 embedding boundary.
//!
//! This is the ONLY crate in the workspace permitted to expose `v8` types in
//! its public API surface (enforced by review; a lint gate arrives with CI).
//! Everything above this crate speaks oam types, so the 4-week V8 bump stays
//! a one-crate affair.
//!
//! Scope: platform init, isolate + context lifecycle (each context restored
//! from the build-time startup snapshot), script and module execution, the
//! native ops and the event-loop pump that settles them, the bytecode cache,
//! worker isolates, the inspector, and exception -> diagnostic formatting.
//!
//! rusty_v8 v150 uses the pinned-scope API: scopes are created via the
//! `v8::scope!` / `v8::scope_with_context!` / `v8::tc_scope!` macros, which
//! pin a `ScopeStorage` on the stack and bind `&mut PinScope`.

use anyhow::{Result, anyhow};
use std::sync::Once;

mod buffer_ops;
mod cjs;
mod code_cache;
mod crash;
mod crypto_mac;
mod crypto_ops;
pub mod fork;
mod inspector;
mod js;
mod modules;
/// The N-API C-ABI layer. Feature-gated (default ON): a build that can never
/// load a `.node` addon should ship neither this module's `unsafe` FFI surface
/// nor the 132-symbol ABI `oam_cli/build.rs` exports from the executable for
/// addons to resolve against. See crates/oam_engine/Cargo.toml `[features]`.
#[cfg(feature = "napi")]
pub mod napi;
mod node_ops;
mod ops;
pub mod permissions;
mod platform;
pub mod replay;
mod timers;
mod urlpattern_ops;
mod vm_context;
mod vm_module;
mod worker;
pub use crash::install_panic_hook;
pub use modules::ModuleHost;
// Re-exported so the CLI can register its `-e` artifact without taking a direct
// oam_core dependency; the hard-exit paths that drain it live in this crate.
// Also re-exported for the CLI: `--max-http-header-size` and
// `--insecure-http-parser` set process-wide state there.
pub use oam_core::http_head;
// Re-exported for the CLI, which applies OAM_PRIORITY / OAM_ECOQOS at startup.
pub use oam_core::priority;
pub use oam_core::{
    disable_stdio_inheritance, exit_process, register_exit_cleanup, register_exit_hook,
    register_process_state_hook, run_exit_cleanup, run_exit_hooks, run_process_state_hooks,
    snapshot_inherited_fds, snapshot_inherited_umask,
};
pub use permissions::{BoolOrList, Permissions, PermissionsOptions};
pub use replay::ReplayMode;

static V8_INIT: Once = Once::new();

/// Index of the runtime context inside the startup snapshot. Must match
/// `RUNTIME_CONTEXT_INDEX` in build.rs.
pub(crate) const RUNTIME_CONTEXT_INDEX: usize = 0;

/// The node version oam claims, as a plain `x.y.z`, from `.node-version`
/// (baked in by `build.rs` as `OAM_NODE_VERSION`).
///
/// This is what `process.versions.node` reports, and it is what the package
/// resolver checks a dependency's `engines.node` against: a package that
/// excludes the node oam emulates should not be preferred over one that
/// accepts it. A `&str` because every consumer either parses it (semver) or
/// prints it.
pub const NODE_VERSION: &str = env!("OAM_NODE_VERSION");

/// Build-time startup snapshot: js/bootstrap.js pre-parsed, pre-evaluated,
/// compiled code retained. Every runtime materializes its context from this
/// blob (`Context::from_snapshot` at [`RUNTIME_CONTEXT_INDEX`]); natives are
/// installed after restore (the blob holds pure JS only — see build.rs).
static OAM_SNAPSHOT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/oam_snapshot.bin"));

/// Initialize the V8 platform exactly once per process.
pub fn init_platform() {
    init_platform_with_flags(&[]);
}

/// Builds the module host a WORKER thread uses for an ESM entry. The host
/// lives in oam_cli (filesystem + oxc + oam_loader rules) and workers are
/// spawned inside the engine, so the embedder registers a constructor here
/// rather than the engine duplicating it. Only the fn pointer crosses
/// threads; the host itself is built on the worker.
pub type WorkerHostFactory = fn() -> Box<dyn ModuleHost>;
static WORKER_HOST_FACTORY: std::sync::OnceLock<WorkerHostFactory> = std::sync::OnceLock::new();

/// Process-level flag state (`--no-warnings` and friends) as the JS snippet
/// that installs it. Workers are OS threads in this process with their own
/// isolates, so they need it re-run per isolate to inherit -- Node's worker
/// flags are inherited the same way.
static INHERITED_FLAGS_JS: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_inherited_flags_js(js: String) {
    let _ = INHERITED_FLAGS_JS.set(js);
}

pub(crate) fn inherited_flags_js() -> Option<&'static str> {
    INHERITED_FLAGS_JS.get().map(String::as_str)
}

/// The options a worker_threads Worker resolved its flags to, kept opaque to
/// the engine: the CLI owns their type. A Worker that worker creates with
/// neither `env` nor `execArgv` inherits them (#370).
pub type WorkerFlagsOptions = std::sync::Arc<dyn std::any::Any + Send + Sync>;

/// Builds a worker_threads Worker's flags prelude: `(creator, inherit,
/// exec_argv, env)`, where `creator` is the options of the worker that
/// creates it (`None` for the main thread), `inherit` is a Worker given
/// neither `env` nor `execArgv`, `exec_argv` the options it runs with, and
/// `env` looks a name up in the environment it starts with. It returns the
/// prelude and the options the new worker resolved to. The CLI owns flag
/// parsing, so it registers this; without one a worker takes
/// [`inherited_flags_js`].
pub type WorkerFlagsBuilder = fn(
    Option<&WorkerFlagsOptions>,
    bool,
    &[String],
    &dyn Fn(&str) -> Option<String>,
) -> (String, WorkerFlagsOptions);

/// Isolate slot: the options this worker thread resolved its flags to, for
/// the workers it creates.
pub(crate) struct CreatorFlags(pub(crate) WorkerFlagsOptions);
static WORKER_FLAGS_BUILDER: std::sync::OnceLock<WorkerFlagsBuilder> = std::sync::OnceLock::new();

pub fn set_worker_flags_builder(builder: WorkerFlagsBuilder) {
    let _ = WORKER_FLAGS_BUILDER.set(builder);
}

pub(crate) fn worker_flags_builder() -> Option<WorkerFlagsBuilder> {
    WORKER_FLAGS_BUILDER.get().copied()
}

pub fn set_worker_host_factory(factory: WorkerHostFactory) {
    let _ = WORKER_HOST_FACTORY.set(factory);
}

pub(crate) fn worker_host() -> Option<Box<dyn ModuleHost>> {
    WORKER_HOST_FACTORY.get().map(|f| f())
}

/// `--v8-pool-size=N` from argv or NODE_OPTIONS, recorded by the embedder
/// before the platform is initialized. Wins over `OAM_V8_POOL_SIZE`.
static V8_POOL_SIZE_FLAG: std::sync::OnceLock<i64> = std::sync::OnceLock::new();

/// Records `--v8-pool-size`'s value for `init_platform_with_flags`. Must run
/// before the first `JsRuntime` (or `init_platform*` call): the pool is sized
/// once, when V8 is initialized, and a later call has no effect.
pub fn set_v8_pool_size(value: &str) {
    let _ = V8_POOL_SIZE_FLAG.set(parse_pool_size(value));
}

/// Where a `--max-old-space-size` cap came from, so the OOM banner can say.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MaxOldSpaceSource {
    /// The command line.
    Argv,
    /// The `NODE_OPTIONS` environment variable.
    NodeOptions,
}

/// `--max-old-space-size=N` from argv or NODE_OPTIONS, in megabytes, recorded
/// by the embedder before the first isolate. Wins over `OAM_MAX_HEAP_MB`.
///
/// Held here rather than written into `OAM_MAX_HEAP_MB`: an exported variable
/// would reach `process.env` and every child process's environment, so a
/// child oam would take the parent's flag as its own cap and the banner would
/// credit a variable nobody set. node hands an argv flag on only through
/// `execArgv` (a `fork()`), and so does oam; a flag from NODE_OPTIONS reaches
/// a child through NODE_OPTIONS itself, in both.
static MAX_OLD_SPACE_FLAG: std::sync::OnceLock<(usize, MaxOldSpaceSource)> =
    std::sync::OnceLock::new();

/// Records `--max-old-space-size`'s cap (megabytes, positive) and where it
/// was given. Must run before the first `JsRuntime`; only the first call
/// counts.
pub fn set_max_old_space_size(mb: usize, source: MaxOldSpaceSource) {
    let _ = MAX_OLD_SPACE_FLAG.set((mb, source));
}

/// node parses `--v8-pool-size` as a C integer: leading digits (with an
/// optional sign) count and anything unparsable reads as 0, which -- like any
/// value below 1 -- means "size it from the core count".
fn parse_pool_size(value: &str) -> i64 {
    let v = value.trim();
    let (sign, digits) = match v.as_bytes().first() {
        Some(b'-') => (-1, &v[1..]),
        Some(b'+') => (1, &v[1..]),
        _ => (1, v),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse::<i64>().map_or(0, |n| sign * n)
}

/// `OAM_V8_POOL_SIZE`: unlike the node flag, only a whole integer counts.
/// node reads `--v8-pool-size=abc` as 0, "one per core", but a typo in an
/// environment knob meant to shrink the pool should not grow it to the
/// per-core maximum, so anything else is ignored (None: the default) -- as
/// `OAM_MAX_HEAP_MB` ignores a value it cannot use. Empty is unset.
fn parse_pool_size_env(value: &str) -> Option<i64> {
    value.trim().parse::<i64>().ok()
}

/// How many V8 platform worker threads to start. These run concurrent GC
/// marking/sweeping and background compilation for EVERY isolate in the
/// process, so they are a per-process cost paid by each short-lived `oam`
/// spawn too.
///
/// - No request: node's default, 4, capped at one per core but one (and at
///   least 1). One thread per core was the old default; with many runtimes
///   on one box that multiplied into hundreds of mostly idle threads that
///   all wake for each process's GC.
/// - A request below 1 (node's `--v8-pool-size=0`): node's "estimate it from
///   the machine", one per core but one, as `NewDefaultPlatform` does.
/// - Otherwise the request itself. Always clamped to 1..=16; V8 needs one
///   worker, and past 16 it gains nothing.
fn v8_pool_size(requested: Option<i64>, cores: usize) -> u32 {
    let per_core = cores.saturating_sub(1).max(1) as i64;
    let n = match requested {
        None => per_core.min(4),
        Some(n) if n < 1 => per_core,
        Some(n) => n,
    };
    n.clamp(1, 16) as u32
}

/// V8 flags must be set BEFORE `V8::initialize`, so the embedder passes any
/// node-style flags that map to V8 ones (currently `--expose-gc`) here.
///
/// Small typed arrays are NOT kept on the V8 heap, and no flag here can
/// change that. node builds V8 with `v8_typed_array_max_size_in_heap = 64`,
/// so `new Uint8Array(32)` is a bump allocation; the v8 crate's prebuilt
/// library sets it to 0 (its `.gn`), so every typed array gets an
/// off-heap backing store from the array-buffer allocator. The limit is a
/// compile-time constant (`JSTypedArray::kMaxSizeInHeap`, from the
/// `V8_TYPED_ARRAY_MAX_SIZE_IN_HEAP` define), not a runtime flag: V8's
/// flag-definitions.h has no such flag, and node itself rejects
/// `--typed-array-max-size-in-heap` as a bad option. Measured on a debug
/// build (100k iterations): `new Uint8Array(32)` ~30-55 ms against node's
/// ~4-6 ms (about 10x), while `new ArrayBuffer(32)`, off-heap in both, is
/// ~30-90 ms in each, so the gap is that one build setting, not oam's
/// allocator. `Buffer.alloc(n)` for n <= 64 has the same gap for the same
/// reason (js/node_compat.js `Buffer.alloc` is `new Buffer(size)`, a fresh
/// typed array); `Buffer.allocUnsafe` slices the pool and runs at parity. Only
/// building V8 from source with the gn arg changed would close it; were
/// that done, the backing-store sites in napi.rs and node_ops.rs already
/// reach a view's bytes through `ArrayBufferView::buffer` (which
/// externalizes an on-heap array, fixing its address) and hold a
/// `BackingStore` before reading the pointer; a bare `ArrayBuffer` is
/// always off-heap, and the other readers copy (`copy_contents`).
pub fn init_platform_with_flags(v8_flags: &[&str]) {
    V8_INIT.call_once(|| {
        if !v8_flags.is_empty() {
            v8::V8::set_flags_from_string(&v8_flags.join(" "));
        }
        // V8's default platform, with its foreground tasks handed to the
        // isolate's own event loop (platform.rs) instead of a queue nothing
        // pumps. The worker pool is sized by `v8_pool_size` (node's default
        // of 4, `--v8-pool-size`, `OAM_V8_POOL_SIZE`).
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let requested = V8_POOL_SIZE_FLAG.get().copied().or_else(|| {
            let raw = std::env::var("OAM_V8_POOL_SIZE").ok()?;
            let parsed = parse_pool_size_env(&raw);
            if parsed.is_none() && !raw.trim().is_empty() {
                eprintln!(
                    "oam: ignoring OAM_V8_POOL_SIZE={raw:?}: expected an integer \
                     (0 or below sizes the pool from the core count)"
                );
            }
            parsed
        });
        let workers = v8_pool_size(requested, cores);
        let platform =
            v8::new_custom_platform(workers, false, false, platform::OamPlatform).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

/// A single JavaScript execution environment: one isolate, one context.
pub struct JsRuntime {
    /// Optional V8 Inspector (CDP debugger). Declared FIRST so it drops
    /// before `isolate` — its V8Inspector/session Drop call back into V8 and
    /// need a live isolate.
    inspector: Option<inspector::InspectorState>,
    isolate: v8::OwnedIsolate,
    context: v8::Global<v8::Context>,
    /// The isolate's V8 foreground-task queues. Declared AFTER `isolate` so
    /// the registry entry outlives the isolate's disposal (see platform.rs).
    platform_tasks: platform::Registration,
}

/// process.argv as declared by the embedder ([exe, script, ...script-args]).
/// Lives in an isolate slot because the reading native is zero-capture.
pub(crate) struct ProcessArgv(pub Vec<String>);

/// Default V8 heap cap when `OAM_MAX_HEAP_MB` is unset.
///
/// Node's own default for `--max-old-space-size` is not a constant: V8 derives
/// it from the host's physical memory, but clamps the result to a fixed
/// `kDefaultMaxHeapSize` of 4 GiB on 64-bit hosts. oam SHIPPED that same 4 GiB
/// (measured: both runtimes reported `heap_size_limit` 4395630592 bytes, the
/// 4 GiB old generation plus V8's young/other generations), which was the right
/// target while matching Node was the goal.
///
/// This is a deliberate divergence now. The workloads oam is built for --
/// bundlers, transpilers, code generators, anything holding a whole project's
/// module graph or AST in memory -- are exactly the ones that meet node's 4 GiB
/// ceiling, and 8 GiB is reachable: measured 4865 MB of live JS objects at an
/// 8192 cap, past the 4 GiB old generation. (Pointer compression is off in this
/// build -- nothing in the workspace enables `oam_v8`'s
/// `v8_enable_pointer_compression` feature -- so V8's ~4 GiB
/// pointer-compression cage limit does not apply.)
///
/// A higher cap is not free, and the cost is what the paragraph below names: V8
/// *reserves* address space it does not commit (measured: startup RSS is flat at
/// ~35 MB at the 4096, 8192 and 16384 caps), so an idle process pays nothing --
/// but a program that genuinely fills the heap can now grow RSS toward 8 GiB,
/// and on a host with less RAM (or a container whose limit the cgroup rule
/// below declines) the kernel's OOM killer ends it before the heap reaches the
/// cap, with no `OAM-RT-OOM` banner. The cap is per ISOLATE, so N workers
/// multiply it: set `OAM_MAX_HEAP_MB` to a per-isolate figure that fits when
/// running many at once.
///
/// Without a cap, a single runaway sync op -- a glob over a large tree, an unbuffered
/// file read, a parser that pins its inputs -- can grow the heap past 1.4 GiB
/// and trip V8's "Ineffective mark-compacts near heap limit" path, which has
/// no graceful exit and aborts the process (see crash.rs::v8_oom_handler).
/// Capping at startup converts that into the deterministic `near_heap_limit_oom`
/// exit instead. `OAM_MAX_HEAP_MB` itself has no upper bound -- any positive
/// number is taken as given (see `resolve_heap_cap`) -- so the cap is moved
/// again from here with one variable, in either direction.
const DEFAULT_HEAP_MB: usize = 8192;

/// Provenance of the active heap cap, surfaced in the OOM banner. The cap is
/// captured at `JsRuntime::new()` (one thread per isolate), so the banner
/// reads the source from a thread-local rather than re-reading the env var --
/// re-reading at OOM time would lie if the user `export`ed the var between
/// startup and the OOM, because the cap itself was already baked into V8's
/// resource constraints.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum HeapCapSource {
    /// User set `OAM_MAX_HEAP_MB` to a positive number.
    User,
    /// `--max-old-space-size` on the command line.
    Argv,
    /// `--max-old-space-size` in `NODE_OPTIONS`.
    NodeOptions,
    /// Built-in default (env var unset, empty, or holding something
    /// that is not a positive number -- "0" included -- which is warned about
    /// and ignored).
    Default,
    /// Derived from this process's cgroup memory limit, because the env var
    /// was unset and we are running under a container limit smaller than the
    /// built-in default.
    Cgroup,
}

thread_local! {
    /// Provenance for the current isolate's heap cap. Set in `JsRuntime::new`
    /// immediately before `add_near_heap_limit_callback` so V8's callback
    /// (which runs on the same thread as the isolate that registered it)
    /// picks up the right label. V8 never invokes the callback from another
    /// thread, so the thread-local is the right scope: a worker thread that
    /// creates its own isolate writes its own value before any OOM there.
    /// `Cell` because the OOM callback may run later on the same thread and
    /// observe a stale label if we replaced `static` with a non-`Copy` type.
    static HEAP_CAP_SOURCE: std::cell::Cell<HeapCapSource> = const { std::cell::Cell::new(HeapCapSource::Default) };
    /// The cap the user asked for when it was below [`MIN_HEAP_MB`] and
    /// raised to it, for the OOM banner. Set beside [`HEAP_CAP_SOURCE`].
    static HEAP_CAP_RAISED_FROM: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Resolved heap-cap configuration: the cap in MiB, and there always is one.
/// The [`source`] tag is the provenance, used by the OOM banner so it
/// attributes the cap to the user-set env var or the built-in default
/// truthfully -- re-reading the env at OOM time would lie if the user mutated
/// it after startup.
struct HeapCap {
    mb: usize,
    source: HeapCapSource,
    /// The cap asked for, when it was below [`MIN_HEAP_MB`] and `mb` is that
    /// minimum instead.
    raised_from: Option<usize>,
}

/// The smallest heap cap oam runs with, in MiB. A smaller one asked for by
/// `--max-old-space-size` or `OAM_MAX_HEAP_MB` is raised to it (#479).
///
/// The cap pins V8's old generation, and the startup snapshot deserializes
/// into it before any user code runs. Below about 7 MB that fails inside V8
/// ("Fatal JavaScript out of memory: GC during deserialization", exit 3, a
/// native stack trace), where neither the near-heap-limit callback nor any
/// other part of oam can step in. At 7 MB oam boots and reaches the cap at
/// once (`OAM-RT-OOM`, exit 134); at 8 MB a one-line script runs, but a small
/// program (an http server answering one fetch) reaches the cap. Measured on
/// 0.20.0 (Windows ARM64): a booted oam holds 6.7 MB of live heap, 7.4 MB
/// with the common builtins loaded, where node v22.22.2 holds 3.1 and 4.0.
/// 16 MB is about twice the boot heap.
///
/// node does not refuse a small value either: `node --max-old-space-size=4`
/// runs (its startup heap fits in 4 MB of old space, and its young generation
/// adds about 48 MB; at 1 to 3 MB node dies of its own heap OOM). Raising the
/// cap rather than refusing it keeps every value node starts with startable,
/// and the OOM banner says when it happened.
const MIN_HEAP_MB: usize = 16;

/// Share of a container's memory limit the V8 heap may occupy.
///
/// The heap is not the process. Outside it sit the binary and its V8 snapshot,
/// thread stacks (tokio's pool plus every worker isolate), ArrayBuffer backing
/// stores, the transpile and bytecode caches' buffers, and V8's own off-heap
/// bookkeeping. Handing the whole limit to the heap guarantees the kernel kills
/// the process before V8 ever notices it is near its ceiling -- which is the
/// exact failure this code exists to prevent, just at a different threshold.
///
/// 75% leaves that headroom while staying well clear of the "cap so small the
/// runtime cannot boot" end. It is a heuristic, not a measurement, and it is
/// stated here rather than buried as a literal so the next person can argue
/// with it on the right grounds.
///
/// The share is PER ISOLATE, and so not a bound on the process: the cap is
/// resolved for every isolate (`JsRuntime::new_inner`: the main thread, each
/// Worker, each `oam.fork()` isolate, each pre-warmed one) and each gets the
/// whole of it. The headroom argument above holds for a program with one busy
/// isolate. One whose workers fill their heaps too can hold N x 75% of the
/// limit and be killed by the kernel with no banner; it has to set
/// `--max-old-space-size` or `OAM_MAX_HEAP_MB` to a per-isolate figure that
/// fits (the user-facing note is docs/node-divergences.md section 5a). Sharing
/// one budget across isolates is not implemented.
const CGROUP_HEAP_FRACTION: u64 = 75;

/// Floor for a cgroup-derived cap, in MiB. Below this the runtime cannot
/// reliably finish booting (snapshot deserialization plus the node: builtins
/// need room before user code runs), and an unbootable process is a worse
/// answer than one that risks the kernel's OOM killer. A limit this small is
/// a misconfiguration, so we decline to derive from it and fall through to the
/// default rather than pretending we can honour it.
const CGROUP_HEAP_FLOOR_MB: usize = 128;

/// This process's cgroup memory limit, converted to a V8 heap cap in MiB.
///
/// `None` when there is no limit to read: not Linux, not in a container, the
/// cgroup files absent or unreadable, the limit unset ("max"), or a limit so
/// large or so small that deriving from it is not useful. Every one of those
/// falls back to [`DEFAULT_HEAP_MB`], so this can only ever tighten the cap on
/// a machine that genuinely declared one -- it never loosens it.
///
/// Both cgroup generations are read because both are still deployed: v2's
/// unified `memory.max` (the default on current distributions and on GKE
/// nodes) and v1's `memory/memory.limit_in_bytes`. v1 reports "unlimited" as a
/// huge sentinel rather than a word, so an absurd value is treated as absent.
///
/// The files read are this process's OWN cgroup's, from `/proc/self/cgroup`,
/// and every ancestor's up to the mount root (see [`cgroup_limit_files`]):
/// the root alone is the process's cgroup only inside a private cgroup
/// namespace, while under `--cgroupns=host`, a systemd unit's `MemoryMax=`
/// or a nested cgroup the limit sits further down the tree.
fn cgroup_heap_mb() -> Option<usize> {
    heap_mb_from_limit_bytes(current_cgroup_limit_bytes()?)
}

/// The active container memory limit in bytes, or `None` where the concept
/// does not apply.
///
/// The platform split lives HERE rather than around the policy above, so the
/// fraction/floor rules stay compiled and unit-tested on every host. Gating the
/// policy instead left it dead code on Windows and macOS, which `-D warnings`
/// correctly rejects and which would have meant the rules were only ever
/// verified on one leg of the matrix.
#[cfg(target_os = "linux")]
fn current_cgroup_limit_bytes() -> Option<u64> {
    // An unreadable /proc/self/cgroup leaves only the mount roots to read.
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let (v2, v1) = cgroup_limit_files(&own);
    // v2 first: on a hybrid host both trees can exist, and the unified
    // hierarchy is the one actually enforcing the limit there. Within one
    // tree the tightest limit on the way up is the one the kernel enforces.
    let tightest = |files: &[String]| {
        files
            .iter()
            .filter_map(|f| read_cgroup_limit_bytes(f))
            .min()
    };
    tightest(&v2).or_else(|| tightest(&v1))
}

/// The cgroup limit files that bound a process whose `/proc/self/cgroup`
/// reads `proc_self_cgroup`, as (v2 `memory.max` files, v1
/// `memory.limit_in_bytes` files), each list from the process's own cgroup up
/// to and including the mount root.
///
/// Inside a private cgroup namespace (docker's and Kubernetes' default on v2)
/// the process's path is `/` and the lists hold just the roots. A cgroup v1
/// container mounts its own cgroup at the root while `/proc/self/cgroup`
/// still names the host-side path; the deeper files then do not exist and the
/// root one is read, as before. A path with a `..` component (a cgroup
/// outside the namespace's root) names nothing under the mount, so only the
/// root is listed for it.
///
/// Not `cfg(linux)`, for the reason given at [`parse_cgroup_limit`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cgroup_limit_files(proc_self_cgroup: &str) -> (Vec<String>, Vec<String>) {
    let mut v2_path = "/";
    let mut v1_path = "/";
    for line in proc_self_cgroup.lines() {
        // hierarchy-ID:controller-list:cgroup-path
        let mut fields = line.splitn(3, ':');
        let (Some(id), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if id == "0" && controllers.is_empty() {
            v2_path = path;
        } else if controllers.split(',').any(|c| c == "memory") {
            v1_path = path;
        }
    }
    let up_from = |path: &str, mount: &str, file: &str| -> Vec<String> {
        let parts: Vec<&str> = if path.split('/').any(|c| c == "..") {
            Vec::new()
        } else {
            path.split('/').filter(|c| !c.is_empty()).collect()
        };
        (0..=parts.len())
            .rev()
            .map(|depth| {
                let mut file_path = mount.to_string();
                for part in &parts[..depth] {
                    file_path.push('/');
                    file_path.push_str(part);
                }
                file_path.push('/');
                file_path.push_str(file);
                file_path
            })
            .collect()
    };
    (
        up_from(v2_path, "/sys/fs/cgroup", "memory.max"),
        up_from(v1_path, "/sys/fs/cgroup/memory", "memory.limit_in_bytes"),
    )
}

/// Container memory limit (bytes) -> heap cap (MiB), or `None` to decline.
///
/// Split from the file reading so the policy -- the fraction, the floor, and
/// the "a limit above our own default tells us nothing" rule -- is testable
/// without a cgroup filesystem. Every host that runs the test suite would
/// otherwise exercise only whichever branch its own machine happens to be in.
fn heap_mb_from_limit_bytes(bytes: u64) -> Option<usize> {
    let mb = (bytes / (1024 * 1024)) * CGROUP_HEAP_FRACTION / 100;
    let mb = usize::try_from(mb).ok()?;

    // Act only inside the band the policy declares: at or above the built-in
    // default there is nothing to learn -- that is already the ceiling we would
    // choose, and claiming the cgroup decided it would mislabel the OOM banner
    // -- and below the floor the runtime cannot finish booting.
    if !(CGROUP_HEAP_FLOOR_MB..DEFAULT_HEAP_MB).contains(&mb) {
        return None;
    }
    Some(mb)
}

#[cfg(not(target_os = "linux"))]
fn current_cgroup_limit_bytes() -> Option<u64> {
    // cgroups are a Linux kernel feature. Docker Desktop on macOS and Windows
    // runs containers inside a Linux VM, so a container built from this binary
    // still gets the branch above -- it is the LINUX build that runs there.
    None
}

/// One cgroup limit file -> bytes. `None` for absent, unreadable, "max", or
/// anything that does not parse: every caller treats a missing limit as "no
/// container limit", and a malformed file is exactly that from our side.
#[cfg(target_os = "linux")]
fn read_cgroup_limit_bytes(path: &str) -> Option<u64> {
    parse_cgroup_limit(&std::fs::read_to_string(path).ok()?)
}

/// The CONTENTS of a cgroup limit file -> bytes.
///
/// Split from the read, and deliberately not `cfg(linux)`, so the parsing is
/// compiled and tested on every host. Gated, it existed only on the platform
/// oam is DEPLOYED to and on no platform where the tests actually run -- the
/// one function here with real input variety, and the one nothing could reach.
///
/// The allow is scoped to exactly the platforms where the non-test caller does
/// not exist. It is reachable everywhere -- the tests below call it on every
/// host, which is the entire point of the split -- but off Linux nothing in the
/// shipping binary does, and `-D warnings` is right to say so.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_cgroup_limit(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    // v2 spells "no limit" as the literal `max`; v1 spells it as a sentinel so
    // large it exceeds any real machine (commonly 2^63-1 rounded to a page).
    if raw == "max" {
        return None;
    }
    let bytes: u64 = raw.parse().ok()?;
    // 2^53 bytes is 8 PiB -- past any real limit and into sentinel territory.
    if bytes == 0 || bytes > (1 << 53) {
        return None;
    }
    Some(bytes)
}

/// What `OAM_MAX_HEAP_MB` asks for, before any default is applied.
#[derive(Debug, PartialEq, Eq)]
enum HeapCapRequest {
    /// Unset, empty or all whitespace: nothing was asked for.
    Unset,
    /// A positive whole number of megabytes.
    Mb(usize),
    /// Anything else: `0`, a negative number, a word, a number too large for
    /// a `usize`.
    Invalid,
}

/// Read the VALUE of `OAM_MAX_HEAP_MB`. Split from the environment read so
/// every row of the table is testable without touching process-wide state.
fn parse_heap_cap_request(raw: Option<&str>) -> HeapCapRequest {
    let raw = raw.map(str::trim).unwrap_or("");
    if raw.is_empty() {
        return HeapCapRequest::Unset;
    }
    match raw.parse::<usize>() {
        Ok(mb) if mb > 0 => HeapCapRequest::Mb(mb),
        _ => HeapCapRequest::Invalid,
    }
}

/// Resolve `OAM_MAX_HEAP_MB` into a hard V8 heap cap, in megabytes.
///
/// Node parity: this is oam's `--max-old-space-size` analogue. Resolution:
///   * unset or empty -> the container-derived cap when there is one, else
///     [`DEFAULT_HEAP_MB`] (8 GiB; see that constant for why oam diverges
///     from node's 4 GiB here).
///   * `n > 0` -> n MB cap, raised to [`MIN_HEAP_MB`] when smaller: a cap
///     under about 7 MB does not reach the OOM callback at all, it aborts
///     inside V8 while the startup snapshot deserializes.
///   * `0`, a negative or a non-numeric value -> the same cap as unset, plus
///     one warning on stderr naming the value.
///
/// There is deliberately no "no cap" outcome. Leaving V8's resource
/// constraints alone does not make the heap unbounded: V8 then applies its own
/// static limit (about 1.5 GiB on a 16 GiB machine), which is SMALLER than the
/// default here, and with no cap of ours the near-heap-limit callback had
/// nothing to be registered against, so the process died of a raw V8 abort
/// with no `OAM-RT-OOM` banner. `0` used to select exactly that: the reader
/// who set it meaning "unlimited" got about a third of the default heap and
/// lost the one message that says which knob to turn.
///
/// A `--max-old-space-size` the embedder recorded (`set_max_old_space_size`)
/// comes first, as node's flag does; the variable is then not read at all.
/// The flag's value gets the same [`MIN_HEAP_MB`] floor.
fn resolve_heap_cap() -> HeapCap {
    resolve_heap_cap_from(
        MAX_OLD_SPACE_FLAG.get().copied(),
        std::env::var("OAM_MAX_HEAP_MB").ok(),
    )
}

/// [`resolve_heap_cap`] on given inputs: the recorded flag and the raw
/// `OAM_MAX_HEAP_MB`.
fn resolve_heap_cap_from(flag: Option<(usize, MaxOldSpaceSource)>, raw: Option<String>) -> HeapCap {
    let mut cap = requested_heap_cap(flag, raw);
    if cap.mb < MIN_HEAP_MB {
        cap.raised_from = Some(cap.mb);
        cap.mb = MIN_HEAP_MB;
    }
    cap
}

/// The cap [`resolve_heap_cap_from`] starts from, before [`MIN_HEAP_MB`].
fn requested_heap_cap(flag: Option<(usize, MaxOldSpaceSource)>, raw: Option<String>) -> HeapCap {
    if let Some((mb, from)) = flag {
        return HeapCap {
            mb,
            source: match from {
                MaxOldSpaceSource::Argv => HeapCapSource::Argv,
                MaxOldSpaceSource::NodeOptions => HeapCapSource::NodeOptions,
            },
            raised_from: None,
        };
    }
    let fallback = || {
        // Nothing usable asked for. Prefer what the CONTAINER says over the
        // built-in default: a 512Mi pod running a heap that believes it
        // has 4 GiB does not OOM through V8's callback, it gets killed by
        // the kernel -- exit 137, no banner, no crash file, no ODIF, and
        // nothing in the logs tying the death to memory. Reading the
        // cgroup turns that back into the deterministic, attributable exit
        // the OOM path already knows how to render.
        //
        // Node does not do this (its --max-old-space-size default ignores
        // cgroups), which is exactly why every Node-on-Kubernetes runbook
        // carries a hand-set flag. Doing it by default is a real difference
        // in oam's favour, not parity work.
        match cgroup_heap_mb() {
            Some(mb) => HeapCap {
                mb,
                source: HeapCapSource::Cgroup,
                raised_from: None,
            },
            None => HeapCap {
                mb: DEFAULT_HEAP_MB,
                source: HeapCapSource::Default,
                raised_from: None,
            },
        }
    };
    match parse_heap_cap_request(raw.as_deref()) {
        HeapCapRequest::Unset => fallback(),
        HeapCapRequest::Mb(mb) => HeapCap {
            mb,
            source: HeapCapSource::User,
            raised_from: None,
        },
        HeapCapRequest::Invalid => {
            let cap = fallback();
            warn_invalid_heap_cap(raw.as_deref().unwrap_or(""), cap.mb);
            cap
        }
    }
}

/// Say, once per process, that `OAM_MAX_HEAP_MB` held something unusable.
///
/// Once, because every isolate resolves the cap for itself (workers, `oam
/// serve` workers, the fork pre-warm pool) and one bad value is one mistake.
/// On stderr, which keeps an MCP sidecar's stdout protocol channel clean.
fn warn_invalid_heap_cap(raw: &str, used_mb: usize) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    eprintln!(
        "oam: warning: OAM_MAX_HEAP_MB={raw:?} is not a positive whole number of megabytes; \
         ignoring it and keeping the {used_mb} MB heap cap"
    );
}

/// The OOM banner's words for where the cap came from.
fn heap_cap_source_label(source: HeapCapSource) -> &'static str {
    match source {
        HeapCapSource::User => "set by OAM_MAX_HEAP_MB",
        HeapCapSource::Argv => "set by --max-old-space-size",
        HeapCapSource::NodeOptions => "set by NODE_OPTIONS --max-old-space-size",
        HeapCapSource::Default => "default 8 GiB (node defaults to 4 GiB)",
        // Names the mechanism AND the override, because this is the one source
        // the operator did not choose: someone meeting this banner for the
        // first time is looking at a pod that just died and needs to know both
        // where the number came from and how to move it. Both knobs are named:
        // the node flag (argv or NODE_OPTIONS) and the variable set the same cap.
        HeapCapSource::Cgroup => {
            "derived from the container memory limit; \
             raise it with --max-old-space-size or OAM_MAX_HEAP_MB"
        }
    }
}

/// V8 `NearHeapLimitCallback`: fires when the heap approaches the
/// `OAM_MAX_HEAP_MB` cap. Prints a clean, ODIF-shaped fatal error and exits
/// deterministically instead of letting V8 raise `FatalProcessOutOfMemory`
/// (a raw abort / Windows crash dialog / core dump).
///
/// Zero-capture so it registers without a closure: the cap is recovered from
/// the heap-limit V8 passes in. The banner goes to stderr (keeping an MCP
/// sidecar's stdout protocol channel clean) and is always the pretty ODIF
/// form -- never JSON -- because this runs inside the GC callback where the
/// CLI's `--json` renderer is unreachable; Node's OOM message is likewise
/// always plain text. Exit code 134 echoes Node's Unix OOM exit
/// (128 + SIGABRT) as a recognizable "heap OOM" signal, delivered uniformly
/// on every platform as a clean exit (no signal, no core dump). It never
/// returns, so V8's fatal path is preempted entirely.
///
/// # Safety
/// A raw V8 `NearHeapLimitCallback` -- only V8 invokes it, with the exact
/// C ABI signature; `_data` is the null pointer we registered and the heap-limit
/// args are plain usizes (nothing is dereferenced). It exits the process and
/// never returns to V8.
unsafe extern "C" fn near_heap_limit_oom(
    _data: *mut std::ffi::c_void,
    current_heap_limit: usize,
    _initial_heap_limit: usize,
) -> usize {
    use std::io::Write as _;
    let mb = current_heap_limit / (1024 * 1024);
    // Provenance comes from a thread-local set by `JsRuntime::new`, NOT from
    // re-reading OAM_MAX_HEAP_MB. The cap is captured into V8's resource
    // constraints at isolate creation, so re-reading the env here would lie
    // if the user mutated it after startup. The callback only fires on the
    // same thread that registered it (V8 invariant), so the thread-local is
    // the right scope.
    let source = heap_cap_source_label(HEAP_CAP_SOURCE.with(|s| s.get()));
    let banner = match HEAP_CAP_RAISED_FROM.with(|r| r.get()) {
        Some(asked) => format!(
            "error[OAM-RT-OOM]: JavaScript heap out of memory -- reached the {mb} MB cap \
             ({source} to {asked} MB, raised to oam's {MIN_HEAP_MB} MB minimum)\n"
        ),
        None => format!(
            "error[OAM-RT-OOM]: JavaScript heap out of memory -- reached the {mb} MB cap ({source})\n"
        ),
    };
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(banner.as_bytes());
    let _ = lock.flush();
    oam_core::exit_process(134);
}

/// Which kind of isolate [`JsRuntime::new_inner`] builds. Both the fork pool
/// and the N-API addon-unload policy follow from it, so neither can be set
/// for one without the other.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum RuntimeRole {
    /// The process's own runtime: it gets the `oam.fork()` pre-warm pool and
    /// never unloads addon libraries.
    TopLevel,
    /// A worker's, a fork's or a pre-warmed isolate: no pool of its own, and
    /// its addon libraries are given back when it ends.
    Child,
}

impl JsRuntime {
    pub fn new() -> Self {
        Self::new_with_permissions(None)
    }

    /// Create a new runtime with the given permission restrictions.
    /// `None` -> all permissions granted (same as `new()`).
    pub fn new_with_permissions(opts: Option<permissions::PermissionsOptions>) -> Self {
        // Top-level runtime: install the oam.fork() pre-warm pool.
        Self::new_inner(
            std::sync::Arc::new(permissions::Permissions::from_opts(opts)),
            RuntimeRole::TopLevel,
            None,
        )
    }

    /// A worker / fork isolate that INHERITS the spawning isolate's
    /// permissions.
    ///
    /// Without this a child ran all-granted no matter what the parent was
    /// launched with, so `new Worker(...)` (and `oam.fork()`) was a one-line
    /// escape from `--permission`: the child could read, write and spawn
    /// freely. Every path that creates a child isolate must use this and pass
    /// the parent's set down.
    pub(crate) fn new_worker_runtime_with(
        permissions: std::sync::Arc<permissions::Permissions>,
    ) -> Self {
        Self::new_inner(permissions, RuntimeRole::Child, None)
    }

    /// A worker_threads isolate: [`Self::new_worker_runtime_with`], plus the
    /// environment its process.env starts as (the Worker's `env` option),
    /// set before the runtime globals are installed.
    pub(crate) fn new_worker_thread_runtime(
        permissions: std::sync::Arc<permissions::Permissions>,
        env: Option<worker::WorkerEnv>,
    ) -> Self {
        Self::new_inner(permissions, RuntimeRole::Child, env)
    }

    fn new_inner(
        permissions: std::sync::Arc<permissions::Permissions>,
        role: RuntimeRole,
        worker_env: Option<worker::WorkerEnv>,
    ) -> Self {
        init_platform();
        // NODE_EXTRA_CA_CERTS is read once per process at boot, as node does
        // in its crypto initialisation: the warning for a bundle that will
        // not load prints before any script runs, even one that never uses
        // TLS. CoreRuntime::new() (built lazily on the first core-runtime op)
        // calls this too, for embedders that construct one directly; the
        // OnceLock makes it one env lookup and one read per process.
        oam_core::tls::extra_ca_certs();
        // OAM_MAX_HEAP_MB: hard cap on the V8 heap (Node's --max-old-space-size
        // analogue). Applied at isolate creation so EVERY isolate -- top-level,
        // `oam serve` workers, and fork-prewarm threads -- inherits the cap;
        // a runaway MCP sidecar can't grow the heap unbounded. The default
        // (4 GiB) is set by `resolve_heap_cap`, which always yields a cap.
        // Each isolate gets the WHOLE cap: it bounds one heap, not the sum
        // of them (see `CGROUP_HEAP_FRACTION` for what that means under a
        // container limit).
        let heap_cap = resolve_heap_cap();
        // Publish the cap's provenance to the OOM callback before registering
        // it. V8 invokes the callback on the same thread that owns the
        // isolate, so the thread-local is the right scope -- a worker thread
        // building its own isolate writes its own value here.
        HEAP_CAP_SOURCE.with(|s| s.set(heap_cap.source));
        HEAP_CAP_RAISED_FROM.with(|r| r.set(heap_cap.raised_from));
        let mut params =
            v8::CreateParams::default().snapshot_blob(v8::StartupData::from(OAM_SNAPSHOT));
        // initial = 0 lets V8 grow from its small default; max is the hard
        // ceiling. Saturate so an absurd MB value can't overflow usize.
        let max_bytes = heap_cap.mb.saturating_mul(1024 * 1024);
        params = params.heap_limits(0, max_bytes);
        // configure_defaults_from_heap_size splits `max` across the young
        // AND old generations, so the effective old-space ceiling (what the
        // near-heap-limit callback trips on) ends up well above the cap and a
        // small cap never fires. Pin the old generation directly to the
        // requested cap -- this is the knob Node's --max-old-space-size maps
        // to -- so OAM_MAX_HEAP_MB=64 actually caps around 64 MB.
        params = params.set_max_old_generation_size_in_bytes(max_bytes);
        let (mut isolate, platform_tasks) = platform::new_isolate(params);
        // EXPLICIT microtask policy (docs/design/nexttick-engine.md): under
        // the default auto policy V8 flushes the microtask queue itself
        // whenever the API call depth reaches zero -- BEFORE the host can
        // drain process.nextTick -- so already-queued promise jobs would run
        // ahead of ticks. The engine owns every checkpoint via
        // modules::run_ticks_and_microtasks (Node's tick-point loop).
        //
        // SOUNDNESS, not only ordering: napi.rs depends on this policy.
        // napi_create_function, napi_wrap, napi_add_finalizer and the
        // ref_entry_mut callers hold a `&mut NapiEnv` across V8 API calls
        // (Function::New, Object::GetPrivate, handle creation) on the
        // grounds that those run no JavaScript. In v8 150.0.0 none of
        // them arms V8's call-completed hook, but that is a V8 internal;
        // this policy is the half of the argument the runtime owns. Under
        // the auto policy a hook-arming call (CallDepthScope<true> ->
        // FireCallCompletedCallback) runs a microtask checkpoint when it
        // leaves API call depth zero, and a promise reaction could
        // re-enter the addon under that borrow. The same goes for installing a call-completed callback or
        // a custom microtask queue that performs checkpoints. Do not change
        // any of these without reworking those borrows; napi::load_addon
        // debug-asserts the policy.
        isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
        // Preempt V8's FatalProcessOutOfMemory with a clean, deterministic
        // exit + ODIF banner (see near_heap_limit_oom). Unconditional: there
        // is always a cap, so there is always a limit to be near.
        isolate.add_near_heap_limit_callback(near_heap_limit_oom, std::ptr::null_mut());
        isolate.set_promise_reject_callback(modules::promise_reject_callback);
        isolate.add_message_listener(modules::message_listener);
        isolate.set_host_initialize_import_meta_object_callback(modules::import_meta_callback);
        isolate.set_host_import_module_dynamically_callback(modules::dynamic_import_callback);
        // Crash reporter: a V8 heap/process OOM is terminal (the isolate cannot
        // continue), so print the shared banner + crash file, then abort. This
        // is the ONLY crash-reporter path that aborts -- the panic hook only
        // prints, so catch_unwind boundaries still recover.
        isolate.set_oom_error_handler(crash::v8_oom_handler);
        isolate.set_slot(timers::TimerQueue::default());
        // CoreRuntime is NOT created here: it is built lazily on the first
        // core-runtime op (ensure_core_runtime_in_scope, through the
        // core_runtime! macros and the few direct slot readers).
        // reset_run_slots removes any previous run's, so a later run on this
        // JsRuntime starts fresh. A script that never touches a core-runtime
        // op never builds the multi-thread Tokio runtime (2 worker threads),
        // the TLS provider, the fetch transport (proxy env parse) at all.
        // NODE_EXTRA_CA_CERTS is still read at boot in new_inner, as node
        // does. The REPL's ensure_core_runtime() is a no-op when the slot is
        // already set and builds it otherwise.
        isolate.set_slot(ops::PendingOps::default());
        isolate.set_slot(crypto_ops::CryptoState::default());
        #[cfg(feature = "napi")]
        // A top-level runtime never unloads its addon libraries, as node's
        // main thread never does; a worker's or a fork's gives them back
        // when it ends (napi::AddonRegistry).
        isolate.set_slot(napi::AddonRegistry::new(role == RuntimeRole::Child));
        isolate.set_slot(replay::ReplayState::default());
        // Fork pool: up to 2 pre-warmed isolates for oam.fork() cold-start
        // speedup. The pool lives in an isolate slot so the zero-capture
        // op_fork_spawn callback can reach it without captures.
        //
        // Constructing the pool here is cheap: warming is LAZY, so the prewarm
        // isolates are only spawned on the first oam.fork() (see ForkPool).
        // A program that never forks pays nothing -- no extra isolates, no
        // snapshot deserialization, lower idle RSS.
        //
        // Only the TOP-LEVEL runtime gets a pool. Worker / fork-prewarm
        // isolates are `RuntimeRole::Child` so they do NOT install one --
        // otherwise a prewarm thread's `JsRuntime::new()` could install a pool
        // that warms more prewarm threads, recursing until the stack overflows
        // and the process aborts.
        if role == RuntimeRole::TopLevel {
            // The pool's pre-warmed isolates run user code via oam.fork(), so
            // they inherit this runtime's permissions too.
            isolate.set_slot(fork::ForkPool::new(2, permissions.clone()));
        }
        // Permissions slot: all-granted by default so existing code needs
        // no changes.  Restricted runtimes pass Some(PermissionsOptions{..}).
        isolate.set_slot(permissions);
        if let Some(env) = worker_env {
            isolate.set_slot(env);
        }
        let context = {
            v8::scope!(let scope, &mut isolate);
            // Deserializes the snapshot's runtime context: bootstrap.js is
            // already evaluated in here — no JS parsing at startup. The
            // snapshot's DEFAULT context is a pristine one reserved for
            // `node:vm`, so this has to name its index rather than take the
            // default (see build.rs).
            let context =
                v8::Context::from_snapshot(scope, RUNTIME_CONTEXT_INDEX, Default::default())
                    .expect("snapshot carries the runtime context");
            let global = v8::Global::new(scope, context);
            let scope = &mut v8::ContextScope::new(scope, context);
            // install_console is intentionally omitted: the M0 console it
            // installs (v8::Object + 5 v8::Function bindings) is immediately
            // overwritten by installRuntimeGlobals() which installs the
            // util.inspect-powered console. Skipping it avoids ~0.5-1ms of
            // dead-code V8 object allocation.
            timers::install(scope, context);
            ops::install(scope, context);
            node_ops::install(scope, context);
            cjs::install(scope, context);
            // Runtime-data globals (process, performance) + the
            // util.inspect-powered console, defined by node_compat.js in
            // the snapshot and instantiated here against live natives.
            install_runtime_globals(scope, context);
            // import()'s loader (js/esm_loader.js), bound to its ops before
            // any user code can touch the intrinsics it captures.
            modules::install_dynamic_import(scope, context);
            global
        };
        Self {
            inspector: None,
            isolate,
            context,
            platform_tasks,
        }
    }

    /// Attach the V8 Inspector (Chrome DevTools Protocol) on `addr`. Returns
    /// the `ws://` URL a debugger connects to. With `break_on_start`
    /// (`--inspect-brk`), the next run waits for a debugger to attach and
    /// breaks on the first statement. Call once, before executing the entry.
    pub fn attach_inspector(
        &mut self,
        addr: std::net::SocketAddr,
        break_on_start: bool,
    ) -> Result<String> {
        let (state, ws_url) =
            inspector::attach(&mut self.isolate, &self.context, addr, break_on_start)?;
        // The slot lets pump_event_loop reach the transport without the
        // runtime; the field keeps the V8 inspector alive for the run.
        self.isolate
            .set_slot(inspector::InspectorSlot(state.shared()));
        self.inspector = Some(state);
        Ok(ws_url)
    }

    /// Declare process.argv ([exe, script, ...script-args]) for this run.
    /// Call before executing the entry — process.argv reads it lazily.
    pub fn set_process_argv(&mut self, argv: Vec<String>) {
        self.isolate.set_slot(ProcessArgv(argv));
    }

    /// Build the CoreRuntime if it has not been set yet (the REPL path calls
    /// this before its first tick/eval). Every other path builds it lazily
    /// on the first core-runtime op instead, so a run that never uses one
    /// never builds it; `reset_run_slots()` removes a previous run's runtime
    /// so the next run starts fresh. Panics when the tokio runtime cannot be
    /// built.
    pub fn ensure_core_runtime(&mut self) {
        ensure_core_runtime_in_isolate(&mut self.isolate).expect("tokio runtime builds");
    }

    /// Activate record or replay mode. Call before executing the entry (after
    /// `new()` but before `execute_module` / `execute_cjs`). In off mode this
    /// is a no-op: the default `ReplayState` slot is already `Off`.
    ///
    /// `Err` when a replay trace cannot be read or parsed; the runtime is
    /// then left in off mode and the caller must not run the program, which
    /// would otherwise run live.
    pub fn set_replay_mode(&mut self, mode: replay::ReplayMode) -> std::result::Result<(), String> {
        self.isolate.set_slot(replay::ReplayState::from_mode(mode)?);
        Ok(())
    }

    /// Suppress 'beforeExit' emission for this runtime. The `oam test` path
    /// calls this before evaluating the test file: its module-eval pump
    /// shares the run path's drain seam, and emitting there would fire
    /// beforeExit after registration but BEFORE the tests execute
    /// (Node --test emits only after the tests).
    pub fn suppress_before_exit(&mut self) {
        self.isolate.set_slot(modules::SuppressBeforeExit);
    }

    /// Install JS-side monkey-patches for `Math.random`, `Date.now`, and
    /// `performance.now` that route through the record/replay native ops. Must
    /// be called AFTER `set_replay_mode` and BEFORE executing any user code.
    ///
    /// The clock reads of the no-argument `new Date()` and of `Date()` called
    /// as a function go through the patched `Date.now`, so they are recorded
    /// and replayed as `Date.now` reads: `Date` is replaced by a `Proxy` over
    /// the original that substitutes `Date.now()` for a zero-argument call and
    /// forwards everything else, so `Date.prototype`, the statics,
    /// `instanceof` and `class extends Date` behave as before.
    ///
    /// `Err` when the patch script throws; the caller must not run the
    /// program then, as with [`Self::set_replay_mode`]: it would record an
    /// incomplete trace, or replay with some sources live.
    pub fn apply_replay_patches(&mut self) -> std::result::Result<(), String> {
        let mode = self
            .isolate
            .get_slot::<replay::ReplayState>()
            .map(|s| s.mode_str())
            .unwrap_or("off");
        if mode == "off" {
            return Ok(());
        }
        let js = format!(
            r#"(function() {{
  var mode = "{}";
  if (mode === "record") {{
    var _origRandom = Math.random.bind(Math);
    Math.random = function random() {{
      var v = _origRandom();
      __oam.recordRng(v);
      return v;
    }};
    var _origDateNow = Date.now.bind(Date);
    Date.now = function now() {{
      var v = _origDateNow();
      __oam.recordDateNow(v);
      return v;
    }};
    if (typeof performance !== "undefined" && performance.now) {{
      var _origPerfNow = performance.now.bind(performance);
      performance.now = function now() {{
        var v = _origPerfNow();
        __oam.recordPerfNow(v);
        return v;
      }};
    }}
  }} else if (mode === "replay") {{
    var _origRandom = Math.random.bind(Math);
    Math.random = function random() {{
      return __oam.replayRng(_origRandom());
    }};
    var _origDateNow = Date.now.bind(Date);
    Date.now = function now() {{
      return __oam.replayDateNow(_origDateNow());
    }};
    if (typeof performance !== "undefined" && performance.now) {{
      var _origPerfNow = performance.now.bind(performance);
      performance.now = function now() {{
        return __oam.replayPerfNow(_origPerfNow());
      }};
    }}
  }}
  // `new Date()` and `Date()` read V8's clock directly, not through
  // Date.now; route their zero-argument reads through the patched one.
  var _OrigDate = Date;
  var _patchedNow = Date.now;
  var _dateToString = _OrigDate.prototype.toString;
  var _DateShim = new Proxy(_OrigDate, {{
    construct: function (target, args, newTarget) {{
      return Reflect.construct(target, args.length === 0 ? [_patchedNow()] : args, newTarget);
    }},
    apply: function () {{
      return _dateToString.call(new _OrigDate(_patchedNow()));
    }}
  }});
  _OrigDate.prototype.constructor = _DateShim;
  globalThis.Date = _DateShim;
}})();"#,
            mode
        );
        self.execute_script("__oam_replay_patch.js", &js)
            .map(|_| ())
            .map_err(|e| format!("record/replay patches failed to install: {e}"))
    }

    /// Read `process.exitCode` after a completed run -- Node honors it at
    /// natural exit, and CI consuming exit codes depends on that.
    pub fn process_exit_code(&mut self) -> Option<i32> {
        // Reading `exitCode` can run program code (an accessor, a `valueOf`),
        // and no host is borrowed here for it to load modules through.
        self.clear_active_host();
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        let context = scope.get_current_context();
        let global = context.global(scope);
        // The internal reference, not globalThis.process -- userland may have
        // replaced the latter (test-timers-process-tampering).
        let ref_key = v8::String::new(scope, "__oamProcessRef")?;
        let process = global
            .get(scope, ref_key.into())
            .filter(|v| v.is_object())
            .or_else(|| {
                let process_key = v8::String::new(scope, "process")?;
                global.get(scope, process_key.into())
            })?;
        let process = v8::Local::<v8::Object>::try_from(process).ok()?;
        let key = v8::String::new(scope, "exitCode")?;
        let value = process.get(scope, key.into())?;
        if value.is_null_or_undefined() {
            return None;
        }
        value.int32_value(scope)
    }

    /// Run process 'exit' listeners (Node natural-termination semantics): sets
    /// `process._exiting` and emits `'exit'` synchronously, exactly once (the JS
    /// side guards re-entry). Call after the event loop drains, before reading
    /// the final exit code. A throwing listener is an uncaught exception, as
    /// in node: reported to stderr unless an 'uncaughtException' listener
    /// takes it, and the exit code is the `process.exitCode` already set or
    /// else 1; `process.exit()` inside a handler still terminates via the
    /// native path.
    pub fn emit_process_exit(&mut self) {
        self.emit_process_exit_after(AfterScript::Microtasks);
    }

    /// [`Self::emit_process_exit`] with what runs after the emit: on a
    /// natural exit node drains the promise jobs the 'exit' listeners queue
    /// (`Microtasks`); past a fatal exception it runs nothing (`Nothing`).
    pub fn emit_process_exit_after(&mut self, after: AfterScript) {
        // Mirrors the JS-side emitProcessExit used by process.exit();
        // process._exiting is the shared once-guard. What a listener's throw
        // does, and what runs after the emit, is node's
        // (`modules::emit_exit_event`): `Nothing` is the fatal path.
        if self
            .isolate
            .get_slot::<oam_core::worker::WorkerContext>()
            .is_some()
        {
            self.emit_worker_process_exit(after);
            return;
        }
        self.clear_active_host();
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        v8::tc_scope!(let tc, scope);
        crate::modules::emit_exit_event(tc, after != AfterScript::Nothing);
        // A process.send() an 'exit' listener made on a channel not yet
        // connected: nothing runs after this to connect it, so it is sent
        // now (process.exit() gets there through its exit hook).
        oam_core::fork_ipc::send_unsent();
    }

    /// A worker's 'exit' emit, as before the main thread's took node's
    /// uncaught-exception semantics: a listener's throw is printed and
    /// sets exitCode 1, and a throw from a promise job the listeners queue
    /// does not change the code (node's worker exits 0 for it, conformance
    /// case 474). The main thread's path reports at exit straight to OS
    /// stderr, which a worker must not do: its errors go to the parent.
    /// The worker's error shape is #399 items 3 and 4.
    fn emit_worker_process_exit(&mut self, after: AfterScript) {
        // IIFE so the locals stay function-scoped: a top-level `var` in a
        // classic script would land on globalThis. Everything that touches
        // the program's `process` sits inside the try with the emit, so a
        // throwing accessor is reported through the worker's console like a
        // listener's throw.
        let result = self.execute_script_draining(
            "<process-exit>",
            "(function () { \
               var p = globalThis.__oamProcessRef || globalThis.process; \
               if (!p) return; \
               try { \
                 if (p._exiting) return; \
                 p._exiting = true; \
                 var c = typeof p.exitCode === 'number' ? p.exitCode : 0; \
                 p.emit('exit', c); \
               } catch (e) { \
                 try { p.exitCode = 1; } catch (_) {} \
                 try { console.error(globalThis.__oamFormatFatal(e)); } catch (_) {} \
               } \
             })();",
            after,
        );
        // What is left to fail is the host's own fixed literal compiling, and
        // `after` is never the tick drain that returns failures (callers pass
        // `Microtasks` or `Nothing`). Nothing is printed for it: OS stderr is
        // the main thread's channel, not a worker's.
        debug_assert!(
            result.is_ok(),
            "worker 'exit' emit script failed: {result:?}"
        );
    }

    /// Apply `--trace-uncaught` once the flags snippet that defines it
    /// (`__oamTraceUncaught`) has run on this isolate: V8 captures the
    /// stack of every uncaught throw from then on, and the fatal report
    /// prints it as node's `Thrown at:` instead of the flag's hint. A no-op
    /// without the flag. Call before any user code runs.
    pub fn sync_trace_uncaught(&mut self) {
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        crate::modules::sync_trace_uncaught(scope);
    }

    /// Run the environment's startup check (`__oamCheckStartupOptions`, the
    /// node:dns flag's validation node runs as initializeDns): `Err` is the
    /// fatal report node prints for an option it refuses there -- the source
    /// frame, the error, its `{ code }`, the version trailer -- for the
    /// caller to print before it exits 1.
    pub fn check_startup_options(&mut self) -> std::result::Result<(), String> {
        self.clear_active_host();
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        v8::tc_scope!(let tc, scope);
        let context = tc.get_current_context();
        let global = context.global(tc);
        let Some(key) = v8::String::new(tc, "__oamCheckStartupOptions") else {
            return Ok(());
        };
        let Some(check) = global
            .get(tc, key.into())
            .and_then(|f| v8::Local::<v8::Function>::try_from(f).ok())
        else {
            return Ok(());
        };
        let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
        if check.call(tc, recv, &[]).is_some() && !tc.has_caught() {
            return Ok(());
        }
        Err(crate::modules::startup_report(tc, "<startup>"))
    }

    /// Compile and run `source` as a classic script. Returns the stringified
    /// completion value. Exceptions come back as `Err` with script:line info.
    /// A tick point follows, as after any JS the host runs.
    pub fn execute_script(&mut self, name: &str, source: &str) -> Result<String> {
        self.execute_script_draining(name, source, AfterScript::TicksAndMicrotasks)
    }

    /// [`Self::execute_script`] with what runs after it chosen: the host's own
    /// scripts on the way out run no ticks (node, past a fatal exception or
    /// the 'exit' emit, never reaches the tick queue again), and read or set
    /// a value with nothing to drain at all.
    pub fn execute_script_draining(
        &mut self,
        name: &str,
        source: &str,
        after: AfterScript,
    ) -> Result<String> {
        // Plain classic scripts can still call import() -- V8 routes any
        // import() through the host_import callback set on the isolate.
        // Clear any host pointer parked by a prior execute_module so we
        // reject cleanly instead of dereffing a stale ptr.
        self.clear_active_host();
        let result = {
            v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
            v8::tc_scope!(let tc, scope);

            let source_v8 = v8::String::new(tc, source)
                .ok_or_else(|| anyhow!("source too long for V8 string"))?;
            let name_v8: v8::Local<v8::Value> = v8::String::new(tc, name)
                .ok_or_else(|| anyhow!("script name too long for V8 string"))?
                .into();
            let origin =
                v8::ScriptOrigin::new(tc, name_v8, 0, 0, false, 0, None, false, false, false, None);

            let Some(script) = v8::Script::compile(tc, source_v8, Some(&origin)) else {
                return Err(exception_to_error(tc, name));
            };
            let Some(value) = script.run(tc) else {
                return Err(exception_to_error(tc, name));
            };
            let result_str = value
                .to_string(tc)
                .map(|s| s.to_rust_string_lossy(tc))
                .unwrap_or_default();
            match after {
                AfterScript::TicksAndMicrotasks => {
                    if let Some(failures) = crate::modules::run_ticks_and_microtasks(tc) {
                        let text = failures
                            .iter()
                            .map(|d| d.message.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        return Err(anyhow!("{text}"));
                    }
                }
                AfterScript::Microtasks => tc.perform_microtask_checkpoint(),
                AfterScript::Nothing => {}
            }
            if tc.has_caught() {
                return Err(exception_to_error(tc, name));
            }
            result_str
        };
        Ok(result)
    }

    /// Produce a V8 bytecode blob for `source` compiled as a CommonJS module
    /// (the shape the `require()` path uses), WITHOUT executing it. Compiled
    /// eagerly so the blob carries every inner function's bytecode (see
    /// `cjs::produce_cjs_code_cache`). Spins up a throwaway runtime for the
    /// isolate+context. Used by `oam compile` to embed bytecode so a compiled
    /// binary's first run skips parse+compile.
    ///
    /// `Ok(None)` when V8 declines to produce a cache -- the caller falls back
    /// to a JS-only binary. `Err(message)` when the source does not compile as
    /// CommonJS at all (a syntax error, an ESM `import`/`export`, TypeScript
    /// syntax): the message is V8's own, prefixed `name:line`, so the user
    /// sees exactly what `oam compile` saw instead of a binary that dies on
    /// its first run. `name` is only used in that message.
    pub fn precompile_cjs_source(name: &str, source: &str) -> Result<Option<Vec<u8>>, String> {
        let mut rt = Self::new();
        v8::scope_with_context!(let scope, &mut rt.isolate, &rt.context);
        v8::tc_scope!(let tc, scope);
        let blob = crate::cjs::produce_cjs_code_cache(tc, source, true);
        if blob.is_none() && tc.has_caught() {
            return Err(exception_to_error(tc, name).to_string());
        }
        Ok(blob)
    }
}

/// Seed embedded CJS bytecode (from `oam compile`) into the in-process code
/// cache so the next load of the same source consumes it without touching disk
/// -- a compiled binary then skips parse+compile on its first run even in a
/// read-only / ephemeral environment. The source is shebang-stripped to match
/// the loader's cache key. Pairs with [`JsRuntime::precompile_cjs_source`].
pub fn seed_cjs_bytecode(source: &str, blob: Vec<u8>) {
    let key = crate::cjs::strip_shebang(source.to_string());
    crate::code_cache::seed(&key, crate::code_cache::Kind::Function, blob);
}

/// The canonical identity the module loader assigns to a file path: absolute,
/// symlinks and Windows 8.3 short names resolved, verbatim (`\\?\`) prefix
/// stripped. This is the string the loader hands a CJS module as `__filename`
/// / `module.filename`, so a host that wants `process.argv[1]` to compare equal
/// to `__filename` (an embedded entry checking whether it is the main module)
/// must build argv from the same function rather than the spelled path -- on
/// an 8.3 `TEMP` (`C:\Users\RUNNER~1\...`) or a symlinked `/tmp` the two
/// spellings differ. Falls back to the lexical absolute form when the file
/// cannot be canonicalized.
pub fn module_key(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    crate::modules::module_key(path)
}

pub use crate::code_cache::CodeCacheStats;

/// Location, entry count and total size of the V8 bytecode cache this process
/// would use (`oam cache info`).
pub fn code_cache_stats() -> CodeCacheStats {
    crate::code_cache::stats()
}

/// The V8 bytecode cache directory a flagless run with this environment
/// would use (`NODE_COMPILE_CACHE`'s per-build subdirectory wins, then
/// `OAM_CACHE_DIR`, then the platform cache dir, then the system temp dir).
/// Cheap: no directory walk, and nothing is created. Initializes the V8
/// platform when `NODE_COMPILE_CACHE` is set (the subdirectory names V8's
/// version tag).
pub fn code_cache_dir() -> std::path::PathBuf {
    crate::code_cache::dir()
}

/// Delete the V8 bytecode cache directory (`oam cache clean`). Safe at any
/// time -- the cache is a pure optimization and the next run repopulates it.
/// A missing directory is success.
pub fn code_cache_clean() -> std::io::Result<()> {
    crate::code_cache::clean()
}

impl Default for JsRuntime {
    fn default() -> Self {
        Self::new()
    }
}

// Every helper in this block is N-API-only, so the whole block follows the
// feature.
#[cfg(all(test, feature = "napi"))]
impl JsRuntime {
    /// Load a `.node` addon directly — used by the lifecycle drop-counter
    /// test only.  Returns `true` if the addon registered without a pending
    /// exception.
    pub(crate) fn load_test_addon(&mut self, path: &std::path::Path) -> bool {
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        napi::load_addon(scope, path).is_some()
    }

    /// Run `f` with a live `napi_env` and one valid `napi_value`, exactly as a
    /// native entry would: a real `PinScope` installed on the env for the
    /// duration, and torn down afterwards. Lets crate tests exercise the C
    /// entry points directly, without a `.node` (see
    /// `rejected_create_reference_pushes_nothing` for why an addon cannot be
    /// used from this crate's test binary).
    #[cfg(test)]
    pub(crate) fn with_napi_env<R>(
        &mut self,
        f: impl FnOnce(*mut napi::NapiEnv, napi::NapiValue) -> R,
    ) -> R {
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        napi::with_test_env(scope, f)
    }
}

impl Drop for JsRuntime {
    fn drop(&mut self) {
        // Tear the V8 inspector down explicitly, with the isolate entered and
        // the context unregistered, while the isolate is still alive. Field
        // drop order alone is not enough: the session/inspector C++
        // destructors require the isolate to be current.
        if let Some(inspector) = self.inspector.take() {
            v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
            let context = scope.get_current_context();
            inspector.teardown(context);
        }
        // Addon envs release their weak handles, and run the finalizers they
        // still owe, while the isolate is alive: by the time the registry
        // slot drops, rusty_v8 has marked the isolate disposed and a weak
        // handle can no longer be released (napi::teardown). The finalizers
        // get a scope with the context entered, as a native entry would give
        // them; a runtime that never loaded an addon skips all of it.
        #[cfg(feature = "napi")]
        {
            if napi::has_envs(&self.isolate) {
                v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
                napi::teardown(scope);
            }
        }
        // Destroy the V8 tasks still queued while the isolate is alive and
        // this is its thread; posts from here on are refused.
        self.platform_tasks.close();
    }
}

/// Point the isolate's V8 foreground-task wakes at its current CoreRuntime's
/// op channel -- the one its event loop blocks on. Call after every
/// CoreRuntime install.
pub(crate) fn attach_loop_waker(isolate: &mut v8::Isolate) {
    let Some(waker) = isolate
        .get_slot::<oam_core::CoreRuntime>()
        .map(oam_core::CoreRuntime::loop_waker)
    else {
        return;
    };
    if let Some(tasks) = isolate.get_slot::<platform::PlatformTasks>() {
        tasks.0.set_waker(waker);
    }
}

/// Make sure `scope`'s isolate has a `CoreRuntime`, building one (and
/// pointing the V8 foreground-task waker at it) on first use. The
/// `core_runtime!` / `core_runtime_mut!` macros and the direct slot readers
/// in ops.rs / node_ops.rs call this, so a run that never uses a
/// core-runtime op never builds the tokio runtime, the TLS provider or the
/// fetch transport.
pub(crate) fn ensure_core_runtime_in_scope(
    scope: &mut v8::PinScope<'_, '_>,
) -> std::result::Result<(), String> {
    if scope.get_slot::<oam_core::CoreRuntime>().is_some() {
        return Ok(());
    }
    scope.set_slot(oam_core::CoreRuntime::new()?);
    attach_loop_waker(scope);
    Ok(())
}

/// [`ensure_core_runtime_in_scope`] for an embedder handle outside any V8
/// scope (behind [`JsRuntime::ensure_core_runtime`]).
pub(crate) fn ensure_core_runtime_in_isolate(
    isolate: &mut v8::Isolate,
) -> std::result::Result<(), String> {
    if isolate.get_slot::<oam_core::CoreRuntime>().is_some() {
        return Ok(());
    }
    isolate.set_slot(oam_core::CoreRuntime::new()?);
    attach_loop_waker(isolate);
    Ok(())
}

/// Throw the plain `internal: io runtime failed to start: ...` Error an op
/// reports when the lazy CoreRuntime build fails. A no-op pending exception
/// the caller must check (`return;` / `return None;`) as with the other
/// throw helpers.
pub(crate) fn throw_runtime_start_error(scope: &mut v8::PinScope<'_, '_>, detail: &str) {
    let msg = v8::String::new(
        scope,
        &format!("internal: io runtime failed to start: {detail}"),
    )
    .unwrap();
    let exc = v8::Exception::error(scope, msg);
    scope.throw_exception(exc);
}

pub(crate) fn exception_to_error(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    name: &str,
) -> anyhow::Error {
    let Some(message) = tc.message() else {
        return anyhow!("{name}: unknown exception");
    };
    let text = message.get(tc).to_rust_string_lossy(tc);
    let mut line = message.get_line_number(tc).unwrap_or(0);
    // Transpiled files: V8's position is codegen output; remap to the line
    // the user wrote. The registry only holds entries for transpiled
    // modules, so plain JS never remaps.
    if line > 0
        && let Some(resource) = message.get_script_resource_name(tc)
    {
        let file = resource.to_rust_string_lossy(tc);
        let column = message.get_start_column() as u32;
        if let Some((src_line, _)) = oam_loader::sourcemap::lookup(&file, line as u32, column) {
            line = src_line as usize;
        }
    }
    anyhow!("{name}:{line}: {text}")
}

/// Call `__oamNode.installRuntimeGlobals()` (snapshot JS): installs
/// process/performance and upgrades console to the util.inspect formatter.
fn install_runtime_globals(scope: &mut v8::PinScope<'_, '_>, context: v8::Local<v8::Context>) {
    let global = context.global(scope);
    let registry_key = v8::String::new(scope, "__oamNode").unwrap();
    let registry = global
        .get(scope, registry_key.into())
        .expect("__oamNode in snapshot");
    let registry = v8::Local::<v8::Object>::try_from(registry).expect("__oamNode is an object");
    let install_key = v8::String::new(scope, "installRuntimeGlobals").unwrap();
    let install = registry
        .get(scope, install_key.into())
        .expect("installRuntimeGlobals defined");
    let install =
        v8::Local::<v8::Function>::try_from(install).expect("installRuntimeGlobals is a function");
    let recv: v8::Local<v8::Value> = registry.into();
    install
        .call(scope, recv, &[])
        .expect("runtime globals install cleanly");

    // Node's exit path holds an internal reference to the real process
    // object, so `globalThis.process = {}` (which userland does -- see
    // test-timers-process-tampering) cannot break shutdown. Stash the same
    // reference here. Non-enumerable so Node's leaked-globals check ignores it.
    let process_key = v8::String::new(scope, "process").unwrap();
    if let Some(process) = context.global(scope).get(scope, process_key.into()) {
        let global = context.global(scope);
        let ref_key = v8::String::new(scope, "__oamProcessRef").unwrap();
        let mut desc = v8::PropertyDescriptor::new_from_value(process);
        desc.set_enumerable(false);
        desc.set_configurable(true);
        global.define_property(scope, ref_key.into(), &desc);
    }
}

// M0 console (install_console + format_args + console_log_stdout/stderr)
// removed: installRuntimeGlobals() unconditionally overwrites
// globalThis.console with the util.inspect-powered version, so the M0
// bindings were dead code from JsRuntime::new's first call. Removing
// them saves ~0.5-1ms of V8 object allocation per runtime creation.

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "napi")]
    use napi::{NAPI_ENV_DROP_COUNT, NAPI_ENV_KEPT_COUNT, NAPI_REF_PUSH_COUNT};

    // The heap-cap tests below hand `resolve_heap_cap_from` the value
    // OAM_MAX_HEAP_MB would hold instead of setting the variable. They used
    // to set it behind a lock only they took, while every other test in this
    // binary that builds a runtime reads it, unlocked, on its own thread
    // (`JsRuntime::new` -> `resolve_heap_cap`): a value set for one test was
    // the heap cap of whichever runtime test started in that window.

    #[test]
    fn v8_pool_defaults_to_node_four_capped_by_cores() {
        assert_eq!(v8_pool_size(None, 12), 4);
        assert_eq!(v8_pool_size(None, 4), 3);
        assert_eq!(v8_pool_size(None, 2), 1);
        assert_eq!(v8_pool_size(None, 1), 1);
        assert_eq!(v8_pool_size(None, 0), 1);
    }

    #[test]
    fn v8_pool_request_wins_and_below_one_means_per_core() {
        assert_eq!(v8_pool_size(Some(1), 12), 1);
        assert_eq!(v8_pool_size(Some(8), 4), 8);
        assert_eq!(v8_pool_size(Some(64), 12), 16);
        assert_eq!(v8_pool_size(Some(0), 12), 11);
        assert_eq!(v8_pool_size(Some(-3), 12), 11);
        assert_eq!(v8_pool_size(Some(0), 1), 1);
    }

    #[test]
    fn v8_pool_size_env_takes_whole_integers_only() {
        assert_eq!(parse_pool_size_env("2"), Some(2));
        assert_eq!(parse_pool_size_env(" 1 "), Some(1));
        assert_eq!(parse_pool_size_env("0"), Some(0));
        assert_eq!(parse_pool_size_env("-3"), Some(-3));
        // Unlike the flag, garbage is the default, not the per-core pool.
        assert_eq!(parse_pool_size_env(""), None);
        assert_eq!(parse_pool_size_env("abc"), None);
        assert_eq!(parse_pool_size_env("7abc"), None);
        assert_eq!(parse_pool_size_env("1e3"), None);
        assert_eq!(v8_pool_size(parse_pool_size_env("abc"), 12), 4);
    }

    #[test]
    fn v8_pool_size_parses_like_node() {
        assert_eq!(parse_pool_size("2"), 2);
        assert_eq!(parse_pool_size(" 3 "), 3);
        assert_eq!(parse_pool_size("+5"), 5);
        assert_eq!(parse_pool_size("-1"), -1);
        assert_eq!(parse_pool_size("7abc"), 7);
        assert_eq!(parse_pool_size("abc"), 0);
        assert_eq!(parse_pool_size(""), 0);
        assert_eq!(parse_pool_size("99999999999999999999999"), 0);
    }

    #[test]
    fn heap_cap_defaults_to_8gib_when_unset() {
        let cap = resolve_heap_cap_from(None, None);
        // Written as a two-branch assertion on purpose. This test used to
        // demand 4 GiB unconditionally, which was correct only because nothing
        // consulted the container limit; run inside a memory-limited container
        // (the CI leg's own future, and any `docker run -m`) the honest answer
        // is the derived cap, and a test that failed there would be reporting
        // the feature working as if it were a regression.
        match cap.source {
            HeapCapSource::Default => assert_eq!(
                cap.mb, 8192,
                "unset OAM_MAX_HEAP_MB with no container limit must default to \
                 8 GiB: oam ships a deliberately higher default than node's \
                 4 GiB for the memory-hungry build/generate workloads, and \
                 there is always SOME cap -- the pre-default behavior (no cap) \
                 is what caused the 1.4 GiB mark-compact OOMs in the crash log",
            ),
            HeapCapSource::Cgroup => {
                let mb = cap.mb;
                assert!(
                    (CGROUP_HEAP_FLOOR_MB..DEFAULT_HEAP_MB).contains(&mb),
                    "a cgroup-derived cap must sit inside the band the policy \
                     declares it will act on, got {mb} MB",
                );
            }
            other => panic!("nothing was set; source cannot be {other:?}"),
        }
    }

    #[test]
    fn cgroup_limit_files_walk_from_the_process_cgroup_to_the_root() {
        let roots = (
            vec!["/sys/fs/cgroup/memory.max".to_string()],
            vec!["/sys/fs/cgroup/memory/memory.limit_in_bytes".to_string()],
        );
        // A private namespace, and an unreadable /proc/self/cgroup: roots only.
        assert_eq!(cgroup_limit_files("0::/\n"), roots);
        assert_eq!(cgroup_limit_files(""), roots);
        // A path outside the namespace's root names nothing under the mount.
        assert_eq!(cgroup_limit_files("0::/../../user.slice\n"), roots);
        // A systemd unit (or `--cgroupns=host`): its own cgroup first, then
        // each ancestor, then the root.
        let (v2, v1) = cgroup_limit_files("0::/system.slice/oam.service\n");
        assert_eq!(
            v2,
            [
                "/sys/fs/cgroup/system.slice/oam.service/memory.max",
                "/sys/fs/cgroup/system.slice/memory.max",
                "/sys/fs/cgroup/memory.max",
            ]
        );
        assert_eq!(v1, roots.1);
        // v1: the memory controller's line, alone or in a combined list.
        for line in ["4:memory:/docker/abc", "4:cpu,memory:/docker/abc"] {
            let (v2, v1) = cgroup_limit_files(&format!("5:cpu,cpuacct:/elsewhere\n{line}\n0::/\n"));
            assert_eq!(v2, roots.0, "{line}");
            assert_eq!(
                v1,
                [
                    "/sys/fs/cgroup/memory/docker/abc/memory.limit_in_bytes",
                    "/sys/fs/cgroup/memory/docker/memory.limit_in_bytes",
                    "/sys/fs/cgroup/memory/memory.limit_in_bytes",
                ],
                "{line}"
            );
        }
    }

    #[test]
    fn a_cap_below_the_minimum_is_raised_to_it_and_remembers_what_was_asked() {
        // #479: below about 7 MB V8 aborts while the snapshot deserializes.
        // Every source a user can set is raised, and only below the minimum.
        for from in [MaxOldSpaceSource::Argv, MaxOldSpaceSource::NodeOptions] {
            for (asked, mb, raised_from) in [
                (1, MIN_HEAP_MB, Some(1)),
                (5, MIN_HEAP_MB, Some(5)),
                (MIN_HEAP_MB - 1, MIN_HEAP_MB, Some(MIN_HEAP_MB - 1)),
                (MIN_HEAP_MB, MIN_HEAP_MB, None),
                (MIN_HEAP_MB + 1, MIN_HEAP_MB + 1, None),
            ] {
                let cap = resolve_heap_cap_from(Some((asked, from)), None);
                assert_eq!(
                    (cap.mb, cap.raised_from),
                    (mb, raised_from),
                    "--max-old-space-size={asked} from {from:?}"
                );
            }
        }
        for (raw, mb, raised_from) in [
            ("5", MIN_HEAP_MB, Some(5)),
            (" 05 ", MIN_HEAP_MB, Some(5)),
            ("16", 16, None),
            ("64", 64, None),
        ] {
            let cap = resolve_heap_cap_from(None, Some(raw.into()));
            assert_eq!(
                (cap.mb, cap.source, cap.raised_from),
                (mb, HeapCapSource::User, raised_from),
                "OAM_MAX_HEAP_MB={raw:?}"
            );
        }
    }

    #[test]
    fn a_max_old_space_size_flag_wins_and_is_credited_to_where_it_was_given() {
        // The flag is taken over any variable, a bad one included (it is not
        // read), and the banner names the flag's own source.
        for (from, label) in [
            (MaxOldSpaceSource::Argv, "set by --max-old-space-size"),
            (
                MaxOldSpaceSource::NodeOptions,
                "set by NODE_OPTIONS --max-old-space-size",
            ),
        ] {
            for raw in [None, Some("64"), Some("abc")] {
                let cap = resolve_heap_cap_from(Some((96, from)), raw.map(String::from));
                assert_eq!(cap.mb, 96, "{from:?} over OAM_MAX_HEAP_MB={raw:?}");
                assert_eq!(heap_cap_source_label(cap.source), label, "{raw:?}");
            }
        }
        // No flag: the variable, credited to itself.
        let cap = resolve_heap_cap_from(None, Some("64".into()));
        assert_eq!(cap.mb, 64);
        assert_eq!(heap_cap_source_label(cap.source), "set by OAM_MAX_HEAP_MB");
    }

    #[test]
    fn the_cgroup_label_names_both_knobs() {
        // A container-derived cap names both ways to raise it.
        assert_eq!(
            heap_cap_source_label(HeapCapSource::Cgroup),
            "derived from the container memory limit; \
             raise it with --max-old-space-size or OAM_MAX_HEAP_MB",
        );
    }

    #[test]
    fn cgroup_limit_file_contents_parse_the_way_the_kernel_writes_them() {
        // A real v2 file is a decimal followed by a newline.
        assert_eq!(
            parse_cgroup_limit(
                "536870912
"
            ),
            Some(536_870_912)
        );
        assert_eq!(parse_cgroup_limit("  536870912  "), Some(536_870_912));
        // v2's "no limit" is a word, not a number, and must not parse as one.
        assert_eq!(
            parse_cgroup_limit(
                "max
"
            ),
            None
        );
        // v1 has no such word: it writes a sentinel bigger than any real
        // machine. Treating that as a limit would cap the heap at petabytes and
        // claim a container said so.
        assert_eq!(parse_cgroup_limit("9223372036854771712"), None);
        assert_eq!(parse_cgroup_limit(&u64::MAX.to_string()), None);
        // Zero is not a limit anyone can honour, and it is what an empty or
        // partially-written file reads as.
        assert_eq!(parse_cgroup_limit("0"), None);
        // Anything unparseable is "no limit", never a panic: this runs during
        // isolate creation, where a malformed file must not take the process
        // down.
        assert_eq!(parse_cgroup_limit(""), None);
        assert_eq!(parse_cgroup_limit("   "), None);
        assert_eq!(parse_cgroup_limit("not-a-number"), None);
        assert_eq!(parse_cgroup_limit("-1"), None);
        assert_eq!(parse_cgroup_limit("12.5"), None);
        assert_eq!(parse_cgroup_limit("1e9"), None);
    }

    #[test]
    fn a_parsed_container_limit_reaches_the_heap_policy() {
        // The two halves joined: the bytes a 512Mi file holds, through the
        // policy, land on the cap the OOM banner would report.
        assert_eq!(
            parse_cgroup_limit(
                "536870912
"
            )
            .and_then(heap_mb_from_limit_bytes),
            Some(384),
        );
        // ...and "no limit" declines all the way through rather than becoming 0.
        assert_eq!(
            parse_cgroup_limit("max").and_then(heap_mb_from_limit_bytes),
            None
        );
    }

    #[test]
    fn cgroup_limit_becomes_a_fraction_of_itself() {
        // 512Mi, the pod size that motivated this: 75% of 512 is 384.
        assert_eq!(
            heap_mb_from_limit_bytes(512 * 1024 * 1024),
            Some(384),
            "a 512Mi container must yield a heap cap below its own limit, or \
             the kernel OOM-kills the process before V8's callback can render \
             the banner",
        );
    }

    #[test]
    fn cgroup_limit_at_or_above_the_default_is_declined() {
        // Nothing to act on: our own default is already this tight or tighter,
        // and claiming the cgroup decided it would mislabel the OOM banner.
        assert_eq!(heap_mb_from_limit_bytes(64 * 1024 * 1024 * 1024), None);
        assert_eq!(
            heap_mb_from_limit_bytes(u64::MAX),
            None,
            "must not overflow or wrap on a v1 unlimited sentinel",
        );
    }

    #[test]
    fn cgroup_limit_below_the_boot_floor_is_declined() {
        // 64Mi: 75% is 48 MB, under the floor. The runtime cannot finish
        // booting in that, and an unbootable process is a worse answer than
        // one that risks the kernel's OOM killer.
        assert_eq!(heap_mb_from_limit_bytes(64 * 1024 * 1024), None);
    }

    #[test]
    fn heap_cap_request_table() {
        // Every row of the table in #223, without touching the environment.
        use HeapCapRequest::*;
        for (raw, want) in [
            (None, Unset),
            (Some(""), Unset),
            (Some("   "), Unset),
            (Some("64"), Mb(64)),
            (Some(" 64 "), Mb(64)),
            (Some("8192"), Mb(8192)),
            (Some("0"), Invalid),
            (Some(" 0"), Invalid),
            (Some("-1"), Invalid),
            (Some("abc"), Invalid),
            (Some("64mb"), Invalid),
            (Some("12.5"), Invalid),
            (Some("unlimited"), Invalid),
            // Past usize: not a size anyone can mean.
            (Some("99999999999999999999999999"), Invalid),
        ] {
            assert_eq!(parse_heap_cap_request(raw), want, "OAM_MAX_HEAP_MB={raw:?}");
        }
    }

    /// The cap an unset variable yields on THIS host (4 GiB, or the
    /// container-derived one) and whether it is attributed to the user, for
    /// the rows that must equal it.
    fn unset_heap_cap() -> (usize, bool) {
        let cap = resolve_heap_cap_from(None, None);
        (cap.mb, matches!(cap.source, HeapCapSource::User))
    }

    #[test]
    fn heap_cap_zero_falls_back_to_default() {
        let unset = unset_heap_cap();
        let cap = resolve_heap_cap_from(None, Some("0".into()));
        assert_eq!(
            (cap.mb, matches!(cap.source, HeapCapSource::User)),
            unset,
            "OAM_MAX_HEAP_MB=0 must keep the default cap: with no cap of ours \
             V8 applies its own ~1.5 GiB limit, smaller than the default, and \
             the OAM-RT-OOM banner is lost with the callback",
        );
    }

    #[test]
    fn heap_cap_empty_string_falls_back_to_default() {
        let unset = unset_heap_cap();
        let cap = resolve_heap_cap_from(None, Some(String::new()));
        assert_eq!(
            (cap.mb, matches!(cap.source, HeapCapSource::User)),
            unset,
            "an empty OAM_MAX_HEAP_MB is treated the same as unset",
        );
    }

    #[test]
    fn heap_cap_honors_explicit_value() {
        let cap = resolve_heap_cap_from(None, Some("256".into()));
        assert_eq!(cap.mb, 256);
        assert!(
            matches!(cap.source, HeapCapSource::User),
            "explicit positive value -> User source so the OOM banner attributes \
             the cap to OAM_MAX_HEAP_MB truthfully",
        );
    }

    #[test]
    fn heap_cap_garbage_value_falls_back_to_default() {
        let unset = unset_heap_cap();
        for raw in ["not-a-number", "-1", " 0"] {
            let cap = resolve_heap_cap_from(None, Some(raw.into()));
            assert_eq!(
                (cap.mb, matches!(cap.source, HeapCapSource::User)),
                unset,
                "OAM_MAX_HEAP_MB={raw:?} is a typo, not a request: it must \
                 neither pin the heap to a tiny ceiling nor remove the cap, \
                 and the banner must not say the user set it",
            );
        }
    }

    #[test]
    fn executes_script_and_returns_value() {
        let mut rt = JsRuntime::new();
        let result = rt.execute_script("test.js", "1 + 2").unwrap();
        assert_eq!(result, "3");
    }

    #[test]
    fn exceptions_surface_with_script_name_and_line() {
        let mut rt = JsRuntime::new();
        let err = rt
            .execute_script("boom.js", "\nthrow new Error('kaboom')")
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("boom.js:2"), "got: {msg}");
        assert!(msg.contains("kaboom"), "got: {msg}");
    }

    #[test]
    fn microtasks_run_after_script() {
        let mut rt = JsRuntime::new();
        let result = rt
            .execute_script(
                "micro.js",
                "globalThis.x = 0; Promise.resolve().then(() => { globalThis.x = 1; }); x",
            )
            .unwrap();
        assert_eq!(result, "0");
        let after = rt.execute_script("micro2.js", "globalThis.x").unwrap();
        assert_eq!(after, "1");
    }

    #[test]
    fn console_log_is_installed() {
        // The full console installRuntimeGlobals defines (js/node_compat.js),
        // not the five-method M0 one this test was written for: `table` and
        // a `dirxml` distinct from `log` exist only there. Nothing is written
        // to the test binary's stdout.
        let mut rt = JsRuntime::new();
        let result = rt
            .execute_script(
                "log.js",
                "[typeof console.log, console.log.name, typeof console.table, \
                  typeof console.dirxml, console.dirxml !== console.log].join(' ')",
            )
            .unwrap();
        assert_eq!(result, "function log function function true");
    }

    // `new Date()` and `Date()` read V8's clock without going through
    // Date.now; unpatched, the replayed run sees the live clock, which the
    // sleep below puts at least 50 ms past the recorded one.
    #[test]
    fn replay_reproduces_new_date_and_date_called_as_a_function() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let trace = std::env::temp_dir().join(format!(
            "oam-replay-new-date-{}-{nanos}.jsonl",
            std::process::id()
        ));
        let probe = "class Stamp extends Date {} \
                     var s = new Stamp(); \
                     [new Date().getTime(), Date(), s.getTime(), s instanceof Stamp, \
                      s instanceof Date, new Date(0).getTime(), \
                      new Date().constructor === Date, Date.UTC(1970, 0, 1)].join('|')";
        let run = |mode: ReplayMode| {
            let mut rt = JsRuntime::new();
            rt.set_replay_mode(mode).unwrap();
            rt.apply_replay_patches().unwrap();
            rt.execute_script("date.js", probe).unwrap()
        };
        let recorded = run(ReplayMode::Record(trace.clone()));
        std::thread::sleep(std::time::Duration::from_millis(50));
        let replayed = run(ReplayMode::Replay(trace.clone()));
        let _ = std::fs::remove_file(&trace);
        assert_eq!(replayed, recorded);
        assert!(
            recorded.ends_with("|true|true|0|true|0"),
            "Date keeps its prototype, statics and subclassing: {recorded}"
        );
    }

    #[test]
    fn bootstrap_comes_from_the_snapshot() {
        // fetch is defined by bootstrap.js, which is only ever evaluated at
        // BUILD time into the snapshot — its presence proves the context
        // deserialized from the blob.
        let mut rt = JsRuntime::new();
        let result = rt.execute_script("snap.js", "typeof fetch").unwrap();
        assert_eq!(result, "function");
        // And a second runtime restores independently.
        let mut rt2 = JsRuntime::new();
        assert_eq!(
            rt2.execute_script("snap2.js", "typeof fetch").unwrap(),
            "function"
        );
    }

    /// The cargo profile dir (`<target dir>/[<triple>/]<profile>`) holding a
    /// test binary at `exe`, recognised from the two layouts cargo puts test
    /// binaries in (see `built_test_addon`):
    ///
    /// - cargo 1.99 and earlier: `<profile>/deps/<exe>`
    /// - cargo 1.100 and later: `<profile>/build/<pkg>/<hash>/out/<exe>`
    ///
    /// Anything else is `None`. Pure path arithmetic: nothing is read from
    /// disk, and the directory names are matched exactly (case-sensitive).
    fn cargo_profile_dir(exe: &std::path::Path) -> Option<&std::path::Path> {
        let dir = exe.parent()?;
        if dir.file_name()? == "deps" {
            return dir.parent();
        }
        if dir.file_name()? != "out" {
            return None;
        }
        let build = dir.parent()?.parent()?.parent()?;
        if build.file_name()? != "build" {
            return None;
        }
        build.parent()
    }

    #[test]
    fn cargo_profile_dir_recognises_the_old_deps_layout() {
        use std::path::Path;
        let cases = [
            ("/t/debug/deps/oam_engine-0123abcd", "/t/debug"),
            ("/t/release/deps/oam_engine-0123abcd.exe", "/t/release"),
            (
                "/t/aarch64-pc-windows-msvc/debug/deps/oam_engine-0123abcd.exe",
                "/t/aarch64-pc-windows-msvc/debug",
            ),
            // The profile name is not checked: a custom profile works too.
            ("/t/ci-profile/deps/oam_engine-0123abcd", "/t/ci-profile"),
        ];
        for (exe, profile) in cases {
            assert_eq!(
                cargo_profile_dir(Path::new(exe)),
                Some(Path::new(profile)),
                "{exe}"
            );
        }
    }

    #[test]
    fn cargo_profile_dir_recognises_the_new_build_out_layout() {
        use std::path::Path;
        let cases = [
            (
                "/t/debug/build/oam_engine/0123abcd/out/oam_engine-0123abcd",
                "/t/debug",
            ),
            (
                "/t/release/build/oam_engine/0123abcd/out/oam_engine-0123abcd.exe",
                "/t/release",
            ),
            (
                "/t/x86_64-unknown-linux-gnu/debug/build/oam_engine/0123abcd/out/oam_engine-0123abcd",
                "/t/x86_64-unknown-linux-gnu/debug",
            ),
        ];
        for (exe, profile) in cases {
            assert_eq!(
                cargo_profile_dir(Path::new(exe)),
                Some(Path::new(profile)),
                "{exe}"
            );
        }
    }

    #[test]
    fn cargo_profile_dir_rejects_near_misses() {
        use std::path::Path;
        let misses = [
            // `out/` straight under the profile, not under build/<pkg>/<hash>.
            "/t/debug/out/oam_engine-0123abcd",
            // `out/` one level short: build/<pkg>/out (no <hash>).
            "/t/debug/build/oam_engine/out/oam_engine-0123abcd",
            // `out/` one level too deep: build/<pkg>/<hash>/<extra>/out.
            "/t/debug/build/oam_engine/0123abcd/extra/out/oam_engine-0123abcd",
            // The three levels above `out/` end in something other than `build`.
            "/t/debug/notbuild/oam_engine/0123abcd/out/oam_engine-0123abcd",
            // A file NAMED deps / out is not a deps / out directory.
            "/t/debug/deps",
            "/t/debug/build/oam_engine/0123abcd/out",
            // Exact, case-sensitive matches only.
            "/t/debug/Deps/oam_engine-0123abcd",
            "/t/debug/build/oam_engine/0123abcd/OUT/oam_engine-0123abcd",
            "/t/debug/Build/oam_engine/0123abcd/out/oam_engine-0123abcd",
            // A binary somewhere else entirely (e.g. `cargo install`ed, or copied out).
            "/usr/local/bin/oam_engine-0123abcd",
            // Too short to have a parent chain at all.
            "/out/oam_engine-0123abcd",
            "/build/out/oam_engine-0123abcd",
            "oam_engine-0123abcd",
            "/",
            "",
        ];
        for exe in misses {
            assert_eq!(cargo_profile_dir(Path::new(exe)), None, "{exe:?}");
        }
    }

    /// The degenerate edges at the filesystem root, pinned as they behave
    /// rather than as anyone would lay out a target dir: the arms take the
    /// parent of `deps` / `build` as-is, so a `deps` or `build` at the root
    /// yields the root (or the empty relative path) as the profile dir. The
    /// addon presence check in `built_test_addon` is what then fails.
    #[test]
    fn cargo_profile_dir_at_the_root_yields_the_root() {
        use std::path::Path;
        assert_eq!(
            cargo_profile_dir(Path::new("/deps/x")),
            Some(Path::new("/"))
        );
        assert_eq!(cargo_profile_dir(Path::new("deps/x")), Some(Path::new("")));
        assert_eq!(
            cargo_profile_dir(Path::new("/build/p/h/out/x")),
            Some(Path::new("/"))
        );
        assert_eq!(
            cargo_profile_dir(Path::new("build/p/h/out/x")),
            Some(Path::new(""))
        );
    }

    /// Windows paths: `\` separators, a drive prefix, and the `/` that
    /// Windows also accepts mixed in. `\` is not a separator elsewhere, so
    /// this only runs on Windows.
    #[cfg(windows)]
    #[test]
    fn cargo_profile_dir_handles_windows_separators() {
        use std::path::Path;
        let cases = [
            (
                r"C:\t\debug\deps\oam_engine-0123abcd.exe",
                Some(r"C:\t\debug"),
            ),
            (
                r"C:\t\aarch64-pc-windows-msvc\release\build\oam_engine\0123abcd\out\oam_engine-0123abcd.exe",
                Some(r"C:\t\aarch64-pc-windows-msvc\release"),
            ),
            (
                r"C:\t\debug/build\oam_engine/0123abcd\out/oam_engine-0123abcd.exe",
                Some(r"C:\t\debug"),
            ),
            (
                r"\\?\C:\t\debug\deps\oam_engine-0123abcd.exe",
                Some(r"\\?\C:\t\debug"),
            ),
            (r"C:\t\debug\out\oam_engine-0123abcd.exe", None),
            (r"C:\deps\oam_engine-0123abcd.exe", Some(r"C:\")),
            (r"C:\out\oam_engine-0123abcd.exe", None),
        ];
        for (exe, profile) in cases {
            assert_eq!(
                cargo_profile_dir(Path::new(exe)),
                profile.map(Path::new),
                "{exe}"
            );
        }
    }

    /// Resolve the built test-addon cdylib, failing loudly if it is MISSING or
    /// STALE.
    ///
    /// This used to soft-skip on a missing artifact, which meant the lifecycle
    /// assertion below silently asserted NOTHING in exactly the case that most
    /// needs it: a scoped `cargo test -p oam_engine`, which does not build a
    /// sibling cdylib crate. A stale artifact was not detected at all. Both now
    /// fail with the command that fixes them.
    ///
    /// Mirrors `built_test_addon` in crates/oam_cli/tests/e2e.rs -- the two
    /// cannot share code (separate crates, and this one is behind cfg(test)),
    /// so they are kept deliberately identical in behaviour.
    #[cfg(feature = "napi")]
    fn built_test_addon() -> std::path::PathBuf {
        let addon_file = if cfg!(windows) {
            "oam_napi_test_addon.dll"
        } else if cfg!(target_os = "macos") {
            "liboam_napi_test_addon.dylib"
        } else {
            "liboam_napi_test_addon.so"
        };
        let crate_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        // Beside this test binary's profile dir, wherever cargo put it: a
        // literal `target/debug` is wrong under CARGO_TARGET_DIR, `--target`
        // and `--release`, where it either finds nothing or finds an addon some
        // other build left behind. A unit-test binary has no CARGO_BIN_EXE_*
        // (that is what the e2e twin uses), so the profile dir is recovered
        // from the running executable's own path. A cdylib is uplifted to
        // `<target dir>/[<triple>/]<profile>/` under every cargo, but where the
        // test binary sits changed in cargo 1.100 (cargo#17354, the new
        // intermediate build layout):
        //   <= 1.99: `<profile>/deps/<name>-<hash>`
        //   >= 1.100: `<profile>/build/<pkg>/<hash>/out/<name>-<hash>`
        // Both are recognised because a target dir built by <= 1.99 keeps the
        // old layout until it is removed. There is deliberately no literal
        // `target/debug` fallback: when it was one, the 1.100 layout fell
        // through to it silently and the lifecycle test loaded whatever addon
        // the repo's default target dir happened to hold. An unrecognised
        // layout fails below with the path it was looking at instead.
        // A separate cargo build-dir (`build.build-dir` /
        // CARGO_BUILD_BUILD_DIR) is not supported: the test binary then sits
        // under the build-dir, but the cdylib is uplifted to the target-dir,
        // so the profile dir recovered here holds no addon and the presence
        // check below fails.
        let exe = std::env::current_exe().expect("the test binary knows its own path");
        resolve_test_addon(&exe, addon_file, &crate_root).unwrap_or_else(|why| panic!("{why}"))
    }

    /// The decision behind `built_test_addon`, with its environment passed
    /// in: the running test binary's path `exe`, the platform's addon file
    /// name, and this crate's root (the addon crate is its sibling,
    /// `<crate_root>/../oam_napi_test_addon`). `Ok` is the addon to load;
    /// `Err` is the diagnostic `built_test_addon` panics with, one per way a
    /// tree can be misbuilt:
    ///
    /// - `exe` sits in no layout `cargo_profile_dir` recognises;
    /// - the profile dir holds no addon file;
    /// - a `.rs` source of the addon crate (its build.rs included) or its
    ///   Cargo.toml is strictly newer than the built addon.
    ///
    /// Split out so each arm is unit-tested against a laid-out temp dir: in
    /// the suite proper they fire only on a misbuilt tree.
    fn resolve_test_addon(
        exe: &std::path::Path,
        addon_file: &str,
        crate_root: &std::path::Path,
    ) -> std::result::Result<std::path::PathBuf, String> {
        let Some(profile_dir) = cargo_profile_dir(exe) else {
            return Err(format!(
                "cannot find the cargo profile dir from the test binary at {} -- expected \
                 `<profile>/deps/<name>-<hash>` (cargo <= 1.99) or \
                 `<profile>/build/<pkg>/<hash>/out/<name>-<hash>` (cargo >= 1.100); run it \
                 through `cargo test`",
                exe.display()
            ));
        };
        let built = profile_dir.join(addon_file);
        if !built.is_file() {
            return Err(format!(
                "test addon not built at {} -- run `cargo build -p oam_napi_test_addon` with the \
                 same profile, target and target dir as this test run first (a separate cargo \
                 build-dir, `build.build-dir` / CARGO_BUILD_BUILD_DIR, is not supported: the \
                 cdylib is uplifted to the target-dir, not the build-dir)",
                built.display()
            ));
        }
        let Ok(built_at) = std::fs::metadata(&built).and_then(|m| m.modified()) else {
            // No mtime (exotic filesystem): the presence check above still stands.
            return Ok(built);
        };

        // build.rs sits at the crate root, outside the src/ walk; a crate
        // without one is skipped below like any source with no mtime.
        let addon_root = crate_root.join("../oam_napi_test_addon");
        let mut sources = vec![addon_root.join("Cargo.toml"), addon_root.join("build.rs")];
        let mut dirs = vec![addon_root.join("src")];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    sources.push(path);
                }
            }
        }

        let mut newest: Option<(std::path::PathBuf, std::time::SystemTime)> = None;
        for source in sources {
            let Ok(at) = std::fs::metadata(&source).and_then(|m| m.modified()) else {
                continue;
            };
            if newest.as_ref().is_none_or(|(_, best)| at > *best) {
                newest = Some((source, at));
            }
        }

        if let Some((path, source_at)) = newest
            && source_at > built_at
        {
            return Err(format!(
                "test addon at {} is STALE -- {} is newer.\n`cargo test -p oam_engine` does not rebuild a sibling cdylib crate; run `cargo build -p oam_napi_test_addon` (or `cargo test --workspace`) first.",
                built.display(),
                path.display()
            ));
        }
        Ok(built)
    }

    /// The addon file name the `resolve_test_addon` tests lay out. Any name
    /// works: the resolver takes it as given.
    const RESOLVE_ADDON: &str = "oam_napi_test_addon.dll";

    /// A fixed, plausible mtime for fixture sources; addons are stamped
    /// relative to it.
    fn t0_plus(secs: u64) -> std::time::SystemTime {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + secs)
    }

    fn stamp(path: &std::path::Path, at: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    /// A laid-out tree for `resolve_test_addon`: `<root>/crates/oam_engine`
    /// (the crate root) beside `<root>/crates/oam_napi_test_addon` holding
    /// Cargo.toml, src/lib.rs and a nested src/sub/m.rs, every source
    /// stamped at `t0_plus(0)`. No profile dir is made: each test lays out
    /// the one it needs. A leftover tree from an earlier run is removed
    /// first. Returns (root, crate_root).
    fn resolve_fixture(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "oam-resolve-test-addon-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let crate_root = root.join("crates").join("oam_engine");
        let addon_crate = root.join("crates").join("oam_napi_test_addon");
        std::fs::create_dir_all(&crate_root).unwrap();
        std::fs::create_dir_all(addon_crate.join("src").join("sub")).unwrap();
        for file in [
            addon_crate.join("Cargo.toml"),
            addon_crate.join("src").join("lib.rs"),
            addon_crate.join("src").join("sub").join("m.rs"),
        ] {
            std::fs::write(&file, "").unwrap();
            stamp(&file, t0_plus(0));
        }
        (root, crate_root)
    }

    /// Writes an empty addon at `<dir>/RESOLVE_ADDON` stamped `at` and
    /// returns its path.
    fn place_addon(dir: &std::path::Path, at: std::time::SystemTime) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let addon = dir.join(RESOLVE_ADDON);
        std::fs::write(&addon, "").unwrap();
        stamp(&addon, at);
        addon
    }

    /// `<profile>/build/oam_engine/0123abcd/out/oam_engine-0123abcd.exe`:
    /// the cargo >= 1.100 test-binary location.
    fn new_layout_exe(profile: &std::path::Path) -> std::path::PathBuf {
        profile
            .join("build")
            .join("oam_engine")
            .join("0123abcd")
            .join("out")
            .join("oam_engine-0123abcd.exe")
    }

    #[test]
    fn resolve_test_addon_rejects_an_unrecognised_layout() {
        let (root, crate_root) = resolve_fixture("layout");
        // An addon right beside the binary does not rescue a binary that
        // sits in no cargo layout: the profile dir is never guessed.
        let bin = root.join("target").join("debug").join("bin");
        place_addon(&bin, t0_plus(10));
        let exe = bin.join("oam_engine-0123abcd.exe");
        let err = resolve_test_addon(&exe, RESOLVE_ADDON, &crate_root).unwrap_err();
        assert_eq!(
            err,
            format!(
                "cannot find the cargo profile dir from the test binary at {} -- expected \
                 `<profile>/deps/<name>-<hash>` (cargo <= 1.99) or \
                 `<profile>/build/<pkg>/<hash>/out/<name>-<hash>` (cargo >= 1.100); run it \
                 through `cargo test`",
                exe.display()
            )
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_test_addon_reports_a_profile_dir_without_the_addon() {
        let (root, crate_root) = resolve_fixture("missing");
        let profile = root.join("target").join("debug");
        let deps = profile.join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        let addon = profile.join(RESOLVE_ADDON);
        let expected = format!(
            "test addon not built at {} -- run `cargo build -p oam_napi_test_addon` with the \
             same profile, target and target dir as this test run first (a separate cargo \
             build-dir, `build.build-dir` / CARGO_BUILD_BUILD_DIR, is not supported: the \
             cdylib is uplifted to the target-dir, not the build-dir)",
            addon.display()
        );
        for exe in [
            deps.join("oam_engine-0123abcd.exe"),
            new_layout_exe(&profile),
        ] {
            assert_eq!(
                resolve_test_addon(&exe, RESOLVE_ADDON, &crate_root).unwrap_err(),
                expected,
                "{}",
                exe.display()
            );
        }
        let exe = deps.join("oam_engine-0123abcd.exe");
        // Only the profile dir counts: an addon in deps/ (beside the binary)
        // is not the uplifted one.
        place_addon(&deps, t0_plus(10));
        assert_eq!(
            resolve_test_addon(&exe, RESOLVE_ADDON, &crate_root).unwrap_err(),
            expected
        );
        // A directory under the addon's name is not a built addon.
        std::fs::create_dir_all(&addon).unwrap();
        assert_eq!(
            resolve_test_addon(&exe, RESOLVE_ADDON, &crate_root).unwrap_err(),
            expected
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_test_addon_reports_a_stale_addon_naming_the_newest_source() {
        let (root, crate_root) = resolve_fixture("stale");
        let profile = root.join("target").join("debug");
        let exe = new_layout_exe(&profile);
        let addon = place_addon(&profile, t0_plus(10));
        let addon_crate = crate_root.join("../oam_napi_test_addon");
        let stale = |source: &std::path::Path| {
            format!(
                "test addon at {} is STALE -- {} is newer.\n`cargo test -p oam_engine` does not rebuild a sibling cdylib crate; run `cargo build -p oam_napi_test_addon` (or `cargo test --workspace`) first.",
                addon.display(),
                source.display()
            )
        };

        // A nested source is found by the directory walk.
        let nested = addon_crate.join("src").join("sub").join("m.rs");
        stamp(&nested, t0_plus(20));
        assert_eq!(
            resolve_test_addon(&exe, RESOLVE_ADDON, &crate_root).unwrap_err(),
            stale(&nested)
        );

        // With several newer sources, the NEWEST is the one named.
        let manifest = addon_crate.join("Cargo.toml");
        stamp(&manifest, t0_plus(30));
        assert_eq!(
            resolve_test_addon(&exe, RESOLVE_ADDON, &crate_root).unwrap_err(),
            stale(&manifest)
        );

        // The build script is a source too, though it sits outside src/.
        let build_script = addon_crate.join("build.rs");
        std::fs::write(&build_script, "").unwrap();
        stamp(&build_script, t0_plus(40));
        assert_eq!(
            resolve_test_addon(&exe, RESOLVE_ADDON, &crate_root).unwrap_err(),
            stale(&build_script)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_test_addon_returns_a_fresh_addon_from_either_layout() {
        let (root, crate_root) = resolve_fixture("fresh");
        let profile = root.join("target").join("debug");
        let addon = place_addon(&profile, t0_plus(10));
        let addon_crate = crate_root.join("../oam_napi_test_addon");
        // A newer file under src/ that is not a `.rs` source does not make
        // it stale.
        let notes = addon_crate.join("src").join("notes.md");
        std::fs::write(&notes, "").unwrap();
        stamp(&notes, t0_plus(99));
        // A source stamped exactly at the addon's mtime is not newer.
        stamp(&addon_crate.join("src").join("lib.rs"), t0_plus(10));

        for exe in [
            profile.join("deps").join("oam_engine-0123abcd.exe"),
            new_layout_exe(&profile),
        ] {
            assert_eq!(
                resolve_test_addon(&exe, RESOLVE_ADDON, &crate_root),
                Ok(addon.clone()),
                "{}",
                exe.display()
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A rejected `napi_create_reference` must create NOTHING.
    ///
    /// It used to push the entry and only then discover the null out-pointer,
    /// orphaning a reference no handle could ever reach. The e2e suite sees the
    /// returned STATUS but not the orphan -- nothing exposes `env.refs` across
    /// the JS boundary -- so the push count is asserted here, in-process.
    ///
    /// This calls the C entry point directly rather than going through the test
    /// addon: `crates/oam_cli/build.rs` re-exports the napi_* symbols with
    /// `rustc-link-arg-bins`, which covers `oam.exe` but NOT this crate's test
    /// binary, so an addon loaded here never resolves the host table.
    #[cfg(feature = "napi")]
    #[test]
    fn rejected_create_reference_pushes_nothing() {
        let mut rt = JsRuntime::new();
        rt.with_napi_env(|env, value| {
            NAPI_REF_PUSH_COUNT.with(|c| c.set(0));

            // Null out-parameter: rejected, and must leave nothing behind.
            // SAFETY: `env` and `value` come from with_napi_env, which installs a
            // live PinScope for the duration of this closure -- exactly the state
            // a native entry guarantees. The null out-pointer is the input under
            // test; the entry point is required to reject it, not write through it.
            let status =
                unsafe { napi::napi_create_reference(env, value, 1, std::ptr::null_mut()) };
            assert_eq!(
                status,
                napi::NAPI_INVALID_ARG,
                "null out-pointer must be refused"
            );
            assert_eq!(
                NAPI_REF_PUSH_COUNT.with(|c| c.get()),
                0,
                "a refused create_reference must not push an entry"
            );

            // Control: the same call with a real out-pointer does push, so the
            // assertion above is about the rejection, not about the counter
            // being inert.
            let mut handle: *mut std::ffi::c_void = std::ptr::null_mut();
            // SAFETY: same live env/scope as above; `handle` is a live local
            // backing the out-pointer.
            let status = unsafe { napi::napi_create_reference(env, value, 1, &mut handle) };
            assert_eq!(
                status,
                napi::NAPI_OK,
                "a valid create_reference must succeed"
            );
            assert_eq!(
                NAPI_REF_PUSH_COUNT.with(|c| c.get()),
                1,
                "a valid create_reference must push exactly one entry"
            );
        });
    }

    /// A private copy of the built test addon, so that the image one test
    /// maps is not the image another test keeps mapped: whether an unload
    /// really unmaps the library is exactly what these tests are about, and
    /// the tests of one binary share a process.
    ///
    /// The copy sits beside the built addon under a fixed name, so a later
    /// run replaces it instead of leaving one more behind (the top-level
    /// test's copy stays loaded until the process ends and cannot be
    /// removed by the test itself).
    ///
    /// NOTE: the test addon must already be built (`cargo build
    /// -p oam_napi_test_addon`). A `--workspace` run builds every member
    /// first; a scoped `cargo test -p oam_engine` does NOT, which is what
    /// `built_test_addon` reports on.
    #[cfg(feature = "napi")]
    fn private_test_addon(name: &str) -> std::path::PathBuf {
        let built = built_test_addon();
        let copy = built.with_file_name(format!("oam-napi-lifecycle-{name}.node"));
        std::fs::copy(&built, &copy).expect("copy the built test addon");
        copy
    }

    /// (envs freed, envs kept as tombstones) by registries dropped on this
    /// thread since the counters were last reset.
    #[cfg(feature = "napi")]
    fn env_counts() -> (usize, usize) {
        (
            NAPI_ENV_DROP_COUNT.with(|c| c.get()),
            NAPI_ENV_KEPT_COUNT.with(|c| c.get()),
        )
    }

    #[cfg(feature = "napi")]
    fn reset_env_counts() {
        NAPI_ENV_DROP_COUNT.with(|c| c.set(0));
        NAPI_ENV_KEPT_COUNT.with(|c| c.set(0));
    }

    #[cfg(feature = "napi")]
    fn worker_runtime() -> JsRuntime {
        JsRuntime::new_worker_runtime_with(std::sync::Arc::new(
            permissions::Permissions::from_opts(None),
        ))
    }

    /// A worker's runtime gives its addon library back when it drops, and
    /// frees the addon's env only once that library is no longer mapped.
    ///
    /// Every env is accounted for on every platform: freed, or kept as a
    /// tombstone. Which of the two depends on whether the platform unmaps
    /// the image -- Windows and Linux with glibc do (measured: all freed);
    /// a platform that keeps the library mapped (musl; macOS, for a library
    /// with thread-local variables) keeps the tombstones instead, and that
    /// is the correct outcome there.
    #[cfg(feature = "napi")]
    #[test]
    fn a_worker_runtime_frees_an_addon_env_once_its_library_is_unmapped() {
        let addon_path = private_test_addon("worker");
        reset_env_counts();

        const ITERATIONS: usize = 100;
        for _ in 0..ITERATIONS {
            let mut rt = worker_runtime();
            let loaded = rt.load_test_addon(&addon_path);
            assert!(loaded, "test addon must load without exception");
            // rt drops here: teardown, then the registry unloads the library
            // and frees the env if the image is gone.
        }

        let (freed, kept) = env_counts();
        assert_eq!(
            freed + kept,
            ITERATIONS,
            "every env is either freed or kept: freed {freed}, kept {kept}"
        );
        if cfg!(any(windows, all(target_os = "linux", target_env = "gnu"))) {
            assert_eq!(
                freed, ITERATIONS,
                "closing the last handle unmaps the addon here, so every env is freed"
            );
        }
    }

    /// A top-level runtime never unloads an addon library and never frees
    /// the env it handed that library, however many runtimes come and go:
    /// the library's code can run until the process ends, and may present
    /// the env again.
    ///
    /// The worker that loads the same file afterwards shows the other half
    /// on every platform: its unload cannot unmap an image something else
    /// still holds, so its env is kept as well.
    #[cfg(feature = "napi")]
    #[test]
    fn a_top_level_runtime_keeps_its_addon_library_and_env() {
        let addon_path = private_test_addon("top-level");
        reset_env_counts();

        {
            let mut rt = JsRuntime::new();
            assert!(rt.load_test_addon(&addon_path), "test addon must load");
        }
        assert_eq!(
            env_counts(),
            (0, 1),
            "a top-level runtime's env is kept, not freed"
        );

        {
            let mut rt = worker_runtime();
            assert!(rt.load_test_addon(&addon_path), "test addon must load");
        }
        assert_eq!(
            env_counts(),
            (0, 2),
            "the library is still mapped (the top-level runtime never unloaded it), so the worker's env is kept too"
        );
    }

    /// The statuses of `napi_add_env_cleanup_hook` /
    /// `napi_remove_env_cleanup_hook`. That registered hooks RUN, in reverse
    /// order and before the addon's finalizers and its unload, is the e2e
    /// suite's `napi_teardown_*` tests: only a real addon has a library to
    /// unload.
    #[cfg(feature = "napi")]
    #[test]
    fn cleanup_hook_registration_statuses() {
        extern "C" fn noop(_arg: *mut std::ffi::c_void) {}
        let hook: unsafe extern "C" fn(*mut std::ffi::c_void) = noop;
        let first = std::ptr::without_provenance_mut::<std::ffi::c_void>(1);
        let second = std::ptr::without_provenance_mut::<std::ffi::c_void>(2);

        let mut rt = JsRuntime::new();
        let statuses = rt.with_napi_env(|env, _value| {
            // SAFETY: `env` is the live env `with_napi_env` hands the closure;
            // `hook` is a real function that ignores its argument, and it is
            // never called -- this env is not in a registry, so no teardown
            // runs its hooks.
            unsafe {
                [
                    napi::napi_add_env_cleanup_hook(env, Some(hook), first),
                    napi::napi_add_env_cleanup_hook(env, Some(hook), second),
                    // The same pair again: refused.
                    napi::napi_add_env_cleanup_hook(env, Some(hook), first),
                    napi::napi_add_env_cleanup_hook(env, None, first),
                    napi::napi_remove_env_cleanup_hook(env, Some(hook), first),
                    // Removed, so the pair can be registered again.
                    napi::napi_add_env_cleanup_hook(env, Some(hook), first),
                    // A pair that is not registered is left alone.
                    napi::napi_remove_env_cleanup_hook(env, Some(hook), std::ptr::null_mut()),
                    napi::napi_remove_env_cleanup_hook(env, None, first),
                    napi::napi_add_env_cleanup_hook(std::ptr::null_mut(), Some(hook), first),
                ]
            }
        });
        assert_eq!(
            statuses,
            [
                napi::NAPI_OK,
                napi::NAPI_OK,
                napi::NAPI_INVALID_ARG,
                napi::NAPI_INVALID_ARG,
                napi::NAPI_OK,
                napi::NAPI_OK,
                napi::NAPI_OK,
                napi::NAPI_INVALID_ARG,
                napi::NAPI_INVALID_ARG,
            ]
        );
    }

    // ---------------------------------------- permission gate integration tests

    /// Helper: build a temp file path that does not exist (for "denied" tests
    /// we never need to read it; for "allowed" tests we create it first). The
    /// name carries this process's id, as `resolve_fixture`'s does: two test
    /// runs sharing a temp dir (parallel worktrees) otherwise write, read and
    /// remove each other's files.
    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("oam-perm-test-{}-{name}", std::process::id()))
    }

    /// Returns the JSON-escaped form of `path` (forward slashes on all
    /// platforms).
    fn js_path(path: &std::path::Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    // ---- soundness: fsReadSync bounds check must not wrap
    //
    // Regression for the overflow-bypassable bounds check in op_fs_read_sync.
    // `offset` comes from an unvalidated JS number; its saturating f64->usize
    // cast reaches usize::MAX, and the old `byte_offset + n <= len` check did
    // unchecked adds, so `usize::MAX + 1` wrapped to 0, passed the check, and
    // did an out-of-bounds copy_nonoverlapping (segfault in release, overflow
    // panic in debug). Reachable from ordinary user JS via `__oam.node`.

    #[test]
    fn fs_read_sync_rejects_wrapping_offset() {
        let path = temp_path("read-oob.bin");
        std::fs::write(&path, b"ABCDEFGH").unwrap();
        let js = js_path(&path);
        let mut rt = JsRuntime::new();
        // fd-based ops resolve their file registry through the CoreRuntime.
        rt.ensure_core_runtime();
        let result = rt
            .execute_script(
                "fs_read_oob.js",
                &format!(
                    r#"
                    const fd = __oam.node.fsOpenSync('{js}', 'r');
                    const buf = new Uint8Array(4);
                    // 1e30 saturates to usize::MAX in the cast; pre-fix this
                    // wrapped the bounds check into a wild OOB write. The span
                    // is now refused before any read, as node's fs.readSync
                    // refuses it (RangeError), so nothing is read and dropped.
                    let wrote;
                    try {{
                        __oam.node.fsReadSync(fd, buf, 1e30, 1, 0);
                        wrote = 'no-throw';
                    }} catch (e) {{
                        wrote = e instanceof RangeError ? 'RangeError' : String(e);
                    }}
                    const untouched = Array.from(buf).every((b) => b === 0);
                    // A normal read must still copy into the buffer.
                    const n = __oam.node.fsReadSync(fd, buf, 0, 4, 0);
                    __oam.node.fsCloseSync(fd);
                    `${{wrote}}:${{untouched}}:${{n}}:${{buf[0]}}`
                    "#
                ),
            )
            .unwrap();
        let _ = std::fs::remove_file(&path);
        // The wrapping span throws a RangeError before reading; untouched=true;
        // n=4 normal read; buf[0]=65 ('A'). The zlibHandleWriteSync guard uses
        // the same checked_add fold.
        assert_eq!(result, "RangeError:true:4:65", "got: {result}");
    }

    // The read length is the SAME class of unvalidated JS number as the offset,
    // and feeds `vec![0u8; length]` a line before the guard -- pre-fix a huge
    // length aborted the process (capacity overflow) before any read happened.
    // The allocation is now clamped to the destination buffer's capacity.

    #[test]
    fn fs_read_sync_rejects_wrapping_length() {
        let path = temp_path("read-len-oob.bin");
        std::fs::write(&path, b"ABCDEFGH").unwrap();
        let js = js_path(&path);
        let mut rt = JsRuntime::new();
        rt.ensure_core_runtime();
        let result = rt
            .execute_script(
                "fs_read_len.js",
                &format!(
                    r#"
                    const fd = __oam.node.fsOpenSync('{js}', 'r');
                    const buf = new Uint8Array(4);
                    // 1e30 saturates to usize::MAX; pre-fix vec![0u8; length]
                    // aborted the process. Clamped to the buffer, this reads <=4.
                    const n = __oam.node.fsReadSync(fd, buf, 0, 1e30, 0);
                    __oam.node.fsCloseSync(fd);
                    `${{n}}:${{buf[0]}}`
                    "#
                ),
            )
            .unwrap();
        let _ = std::fs::remove_file(&path);
        // n=4 (length clamped to the 4-byte buffer), buf[0]=65 ('A').
        assert_eq!(result, "4:65", "got: {result}");
    }

    // zlibHandleWriteSync's out_len is an int32 (a negative value sign-extends
    // to ~usize::MAX) feeding `vec![0u8; out_len]` -- pre-fix that aborted the
    // process before the handle was used. A span (offset + length) that does
    // not lie inside the output view is now refused with a RangeError before
    // any input is consumed -- node's binding refuses the same span (a fatal
    // IsWithinBounds CHECK in node_zlib.cc), so it is not clamped.

    #[test]
    fn zlib_write_sync_rejects_negative_out_len() {
        let mut rt = JsRuntime::new();
        rt.ensure_core_runtime();
        let result = rt
            .execute_script(
                "zlib_out_len.js",
                r#"
                // mode 1 = deflate/compress, level -1 = default.
                const h = __oam.node.zlibHandleCreate(1, -1);
                const out = new Uint8Array(64);
                // outLen arg (-1) casts int32 -> usize::MAX; pre-fix the output
                // vec allocation aborted the process before the handle was used.
                let refused;
                try {
                    __oam.node.zlibHandleWriteSync(
                        h, 4, new Uint8Array([1, 2, 3, 4, 5]), out, 0, -1,
                    );
                    refused = "no-throw";
                } catch (e) {
                    refused = e instanceof RangeError ? "RangeError" : ("other:" + e);
                }
                // A span one byte past the view is refused the same way.
                let past;
                try {
                    __oam.node.zlibHandleWriteSync(
                        h, 4, new Uint8Array([1, 2, 3, 4, 5]), out, 1, 64,
                    );
                    past = "no-throw";
                } catch (e) {
                    past = e instanceof RangeError ? "RangeError" : ("other:" + e);
                }
                // The refusals consumed nothing: the same handle still runs a
                // valid write and returns [availOut, availIn].
                const r = __oam.node.zlibHandleWriteSync(
                    h, 4, new Uint8Array([1, 2, 3, 4, 5]), out, 0, 64,
                );
                refused + ":" + past + ":" +
                    (Array.isArray(r) ? ("ok:" + r.length) : ("bad:" + typeof r))
                "#,
            )
            .unwrap();
        // Both out-of-bounds spans throw a RangeError instead of aborting (or
        // being silently clamped); ok:2 -> the handle is still usable.
        assert_eq!(result, "RangeError:RangeError:ok:2", "got: {result}");
    }

    // ---- read denied
    //
    // Use __oam.node.fsReadFileSync directly (the internal op) rather than
    // going through require('fs'), which needs a module system.

    #[test]
    fn permission_read_denied_throws_err_access_denied() {
        let opts = permissions::PermissionsOptions {
            read: permissions::BoolOrList::Bool(false),
            ..Default::default()
        };
        let mut rt = JsRuntime::new_with_permissions(Some(opts));
        // fsReadFileSync is the raw op; call it directly to avoid require().
        let err = rt
            .execute_script(
                "perm_read_deny.js",
                r#"
                try {
                    __oam.node.fsReadFileSync('/tmp/any-file');
                    'no-throw'
                } catch (e) {
                    e.code
                }
                "#,
            )
            .unwrap();
        assert_eq!(err, "ERR_ACCESS_DENIED", "got: {err}");
    }

    // ---- read allowed for whitelisted prefix

    #[test]
    fn permission_read_allowed_for_permitted_path() {
        let path = temp_path("read-allow.txt");
        std::fs::write(&path, b"hello").expect("write temp file");
        let js = js_path(&path);
        // Only the temp dir is whitelisted.
        let tmp = std::env::temp_dir();
        let tmp_str = tmp.to_string_lossy().replace('\\', "/");
        let opts = permissions::PermissionsOptions {
            read: permissions::BoolOrList::List(vec![tmp_str]),
            ..Default::default()
        };
        let mut rt = JsRuntime::new_with_permissions(Some(opts));
        let result = rt
            .execute_script(
                "perm_read_allow.js",
                &format!(
                    r#"
                    try {{
                        __oam.node.fsReadFileSync('{js}');
                        'ok'
                    }} catch (e) {{
                        'err:' + e.code
                    }}
                    "#
                ),
            )
            .unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(result, "ok", "got: {result}");
    }

    // ---- write denied

    #[test]
    fn permission_write_denied_throws_err_access_denied() {
        let opts = permissions::PermissionsOptions {
            write: permissions::BoolOrList::Bool(false),
            ..Default::default()
        };
        let mut rt = JsRuntime::new_with_permissions(Some(opts));
        let err = rt
            .execute_script(
                "perm_write_deny.js",
                r#"
                try {
                    __oam.node.fsWriteFileSync('/tmp/oam-perm-write-deny.txt', 'x');
                    'no-throw'
                } catch (e) {
                    e.code
                }
                "#,
            )
            .unwrap();
        assert_eq!(err, "ERR_ACCESS_DENIED", "got: {err}");
    }

    // ---- write allowed

    #[test]
    fn permission_write_allowed_for_permitted_path() {
        let path = temp_path("write-allow.txt");
        let _ = std::fs::remove_file(&path);
        let js = js_path(&path);
        let tmp = std::env::temp_dir();
        let tmp_str = tmp.to_string_lossy().replace('\\', "/");
        let opts = permissions::PermissionsOptions {
            write: permissions::BoolOrList::List(vec![tmp_str]),
            ..Default::default()
        };
        let mut rt = JsRuntime::new_with_permissions(Some(opts));
        let result = rt
            .execute_script(
                "perm_write_allow.js",
                &format!(
                    r#"
                    try {{
                        __oam.node.fsWriteFileSync('{js}', 'oam-perm-test');
                        'ok'
                    }} catch (e) {{
                        'err:' + e.code
                    }}
                    "#
                ),
            )
            .unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(result, "ok", "got: {result}");
    }

    // ---- net denied (fetch -- synchronous gate in the __oam.fetch op)
    //
    // The fetch() global is a thin wrapper over __oam.fetch; the permission
    // check inside op_fetch throws synchronously before any promise is
    // created. That uncaught exception surfaces in execute_script as
    // execute_script returning Err, OR as the exception value in a try/catch.

    #[test]
    fn permission_net_denied_fetch_throws_err_access_denied() {
        let opts = permissions::PermissionsOptions {
            net: permissions::BoolOrList::Bool(false),
            ..Default::default()
        };
        let mut rt = JsRuntime::new_with_permissions(Some(opts));
        // Call __oam.fetch directly with a minimal JSON payload so we bypass
        // any JS-level try/catch wrapping in the fetch() global wrapper.
        let err = rt
            .execute_script(
                "perm_net_deny.js",
                r#"
                try {
                    __oam.fetch(JSON.stringify({url: 'http://example.com/'}));
                    'no-throw'
                } catch (e) {
                    e.code
                }
                "#,
            )
            .unwrap();
        assert_eq!(err, "ERR_ACCESS_DENIED", "got: {err}");
    }

    // ---- net allowed

    #[test]
    fn permission_net_listed_host_passes_the_synchronous_gate() {
        // The op really is spawned once the gate passes, so the target is a
        // listener this test owns on loopback: nothing leaves the machine and
        // no name is resolved. It is never accepted from; the fetch is not
        // awaited.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback binds");
        let port = listener.local_addr().expect("bound address").port();
        let opts = permissions::PermissionsOptions {
            net: permissions::BoolOrList::List(vec!["127.0.0.1".to_string()]),
            ..Default::default()
        };
        let mut rt = JsRuntime::new_with_permissions(Some(opts));
        // fetch spawns an async op via CoreRuntime; init it since
        // execute_script doesn't call reset_run_slots.
        rt.ensure_core_runtime();
        // What is checked: the permission gate passes, so the call returns
        // its pending promise instead of throwing synchronously.
        let script = format!(
            r#"
                try {{
                    const p = __oam.fetch(JSON.stringify({{url: 'http://127.0.0.1:{port}/'}}));
                    typeof p        // "object" (Promise)
                }} catch (e) {{
                    'err:' + e.code
                }}
                "#
        );
        let result = rt.execute_script("perm_net_allow.js", &script).unwrap();
        // Drop inflight ops: the future spawned in the test will be cancelled
        // when the runtime drops (shutdown_background).
        assert_eq!(result, "object", "got: {result}");
    }

    // ---- permissions query via oam:permissions JS module

    #[test]
    fn oam_permissions_module_query_returns_correct_state() {
        use crate::modules::ModuleHost;
        use oam_diagnostics::{Diagnostic, Origin, Severity};

        struct InlineHost {
            source: String,
        }
        impl ModuleHost for InlineHost {
            fn resolve(
                &self,
                specifier: &str,
                _referrer: &std::path::Path,
            ) -> Result<std::path::PathBuf, Vec<Diagnostic>> {
                if specifier == "oam:permissions" {
                    return Ok(std::path::PathBuf::from("oam:permissions"));
                }
                Err(vec![Diagnostic::new(
                    "OAM-MOD0001",
                    Severity::Error,
                    Origin::Resolve,
                    format!("cannot resolve {specifier}"),
                )])
            }
            fn load(&self, path: &std::path::Path) -> Result<String, Vec<Diagnostic>> {
                // execute_module normalizes the entry to an absolute path via
                // module_key(); match by file name only so tests don't need to
                // supply an absolute path as the entry.
                if path.file_name().and_then(|n| n.to_str()) == Some("perm_query_test.mjs") {
                    return Ok(self.source.clone());
                }
                Err(vec![Diagnostic::new(
                    "OAM-RT0002",
                    Severity::Error,
                    Origin::Runtime,
                    format!("cannot load {}", path.display()),
                )])
            }
        }

        let opts = permissions::PermissionsOptions {
            read: permissions::BoolOrList::Bool(false),
            net: permissions::BoolOrList::Bool(false),
            write: permissions::BoolOrList::Bool(true),
            // A list, so a scoped query and the unscoped one can disagree.
            env: permissions::BoolOrList::List(vec!["OAM_QUERY_LISTED".to_string()]),
            ..Default::default()
        };
        let mut rt = JsRuntime::new_with_permissions(Some(opts));

        let source = r#"
            import { permissions } from 'oam:permissions';
            const readStatus  = await permissions.query({ name: 'read' });
            const writeStatus = await permissions.query({ name: 'write' });
            const netStatus   = await permissions.query({ name: 'net' });
            if (readStatus.state  !== 'denied')  throw new Error('read should be denied: '  + readStatus.state);
            if (writeStatus.state !== 'granted') throw new Error('write should be granted: ' + writeStatus.state);
            if (netStatus.state   !== 'denied')  throw new Error('net should be denied: '   + netStatus.state);
            // Deno's per-permission scope key is a scoped query, answered by
            // the allow-list rather than by the unscoped state.
            const listed   = await permissions.query({ name: 'env', variable: 'OAM_QUERY_LISTED' });
            const unlisted = await permissions.query({ name: 'env', variable: 'OAM_QUERY_UNLISTED' });
            const viaPath  = await permissions.query({ name: 'env', path: 'OAM_QUERY_UNLISTED' });
            if (listed.state   !== 'granted') throw new Error('listed variable should be granted: '  + listed.state);
            if (unlisted.state !== 'denied')  throw new Error('unlisted variable should be denied: ' + unlisted.state);
            if (viaPath.state  !== 'denied')  throw new Error('path-keyed scope should be denied: '  + viaPath.state);
            globalThis.__perm_ok = true;
        "#
        .to_string();

        let host = InlineHost { source };
        let entry = std::path::Path::new("perm_query_test.mjs");
        rt.execute_module(entry, &host)
            .expect("permissions query module runs without error");

        // Verify the module ran to completion.
        let ok = rt
            .execute_script("check.js", "globalThis.__perm_ok")
            .unwrap();
        assert_eq!(
            ok, "true",
            "permissions query module did not complete: {ok}"
        );
    }

    // ------------------------------------------- lazy CoreRuntime (P4 lever a)

    use oam_diagnostics::{Diagnostic, Origin, Severity};

    /// A one-file inline module host: any entry named `lazy_rt_test.mjs`
    /// loads `source`; nothing else resolves or loads.
    struct LazyHost {
        source: String,
    }
    impl ModuleHost for LazyHost {
        fn resolve(
            &self,
            specifier: &str,
            _referrer: &std::path::Path,
        ) -> std::result::Result<std::path::PathBuf, Vec<Diagnostic>> {
            Err(vec![Diagnostic::new(
                "OAM-MOD0001",
                Severity::Error,
                Origin::Resolve,
                format!("cannot resolve {specifier}"),
            )])
        }
        fn load(&self, path: &std::path::Path) -> std::result::Result<String, Vec<Diagnostic>> {
            if path.file_name().and_then(|n| n.to_str()) == Some("lazy_rt_test.mjs") {
                return Ok(self.source.clone());
            }
            Err(vec![Diagnostic::new(
                "OAM-RT0002",
                Severity::Error,
                Origin::Runtime,
                format!("cannot load {}", path.display()),
            )])
        }
    }

    fn has_core_runtime(rt: &JsRuntime) -> bool {
        rt.isolate.get_slot::<oam_core::CoreRuntime>().is_some()
    }

    fn run_inline_module(rt: &mut JsRuntime, source: &str) -> Result<()> {
        let host = LazyHost {
            source: source.to_string(),
        };
        rt.execute_module(std::path::Path::new("lazy_rt_test.mjs"), &host)
            .map_err(|diags| anyhow!("{diags:?}"))
    }

    /// A script that touches no core-runtime op never builds CoreRuntime --
    /// no tokio runtime, no TLS provider, no fetch transport.
    #[test]
    fn plain_script_leaves_core_runtime_unbuilt() {
        let mut rt = JsRuntime::new();
        assert!(
            !has_core_runtime(&rt),
            "fresh runtime must have no CoreRuntime"
        );
        let result = rt.execute_script("noop.js", "1 + 1").unwrap();
        assert_eq!(result, "2");
        assert!(
            !has_core_runtime(&rt),
            "execute_script('1+1') must not build CoreRuntime"
        );
        // A module run that also does no I/O (reset_run_slots does not build
        // one either).
        run_inline_module(&mut rt, "globalThis.__lazy_ran = 'yes';").unwrap();
        let ran = rt
            .execute_script_draining("read.js", "globalThis.__lazy_ran", AfterScript::Nothing)
            .unwrap();
        assert_eq!(ran, "yes");
        assert!(
            !has_core_runtime(&rt),
            "a module run that touches no core-runtime op must not build CoreRuntime"
        );
    }

    /// An op that goes through the `core_runtime!` macro (here `oam.sleep`,
    /// via `spawn_op` -> `spawn_with` -> `core_runtime_mut!`) builds the
    /// CoreRuntime on first use and completes through the event loop.
    #[test]
    fn first_core_runtime_op_builds_runtime_and_completes() {
        let mut rt = JsRuntime::new();
        assert!(!has_core_runtime(&rt));
        run_inline_module(
            &mut rt,
            r#"
            const v = await oam.sleep(1);
            globalThis.__lazy_slept = typeof v === 'undefined';
            "#,
        )
        .unwrap();
        assert!(
            has_core_runtime(&rt),
            "oam.sleep (core_runtime_mut!) must have built the CoreRuntime"
        );
        let slept = rt
            .execute_script_draining(
                "read.js",
                "String(globalThis.__lazy_slept)",
                AfterScript::Nothing,
            )
            .unwrap();
        assert_eq!(slept, "true");
    }

    /// A timer-only script runs its timer and exits at the deadline while the
    /// CoreRuntime stays unbuilt, and the no-runtime idle wait sleeps to the
    /// deadline instead of busy-spinning (elapsed >= the delay, and far
    /// below a spin's expected wall time bound).
    #[test]
    fn timer_only_script_waits_without_building_core_runtime() {
        let mut rt = JsRuntime::new();
        let started = std::time::Instant::now();
        run_inline_module(
            &mut rt,
            r#"
            globalThis.__lazy_fired = false;
            setTimeout(() => { globalThis.__lazy_fired = true; }, 120);
            "#,
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            !has_core_runtime(&rt),
            "a setTimeout-only script must not build CoreRuntime"
        );
        let fired = rt
            .execute_script_draining(
                "read.js",
                "String(globalThis.__lazy_fired)",
                AfterScript::Nothing,
            )
            .unwrap();
        assert_eq!(fired, "true", "the timer callback must have run");
        assert!(
            elapsed >= std::time::Duration::from_millis(115),
            "returned before the timer was due: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "timer-only wait took far too long ({elapsed:?}); possible spin/missed wake"
        );
    }

    /// Per-run freshness: reset_run_slots drops the previous run's
    /// CoreRuntime, so a second run starts with no runtime (and rebuilds one
    /// lazily only if it uses a core-runtime op).
    #[test]
    fn reset_run_slots_drops_previous_core_runtime() {
        let mut rt = JsRuntime::new();
        rt.ensure_core_runtime();
        assert!(has_core_runtime(&rt));
        rt.reset_run_slots().expect("run slots");
        assert!(
            !has_core_runtime(&rt),
            "reset_run_slots must remove the previous CoreRuntime"
        );
    }

    /// A run that ends with an async core op still in flight (a fetch to a
    /// loopback listener that never answers), then reset_run_slots and a
    /// second run: the slot is empty before run 2's first core op, nothing
    /// from run 1 ever settles into run 2 (no callback, no unhandled
    /// rejection), and run 2's first core op builds a fresh runtime and
    /// completes without waiting on run 1's op.
    #[test]
    fn previous_runs_inflight_op_never_settles_into_a_second_run() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback binds");
        let port = listener.local_addr().expect("bound address").port();
        let mut rt = JsRuntime::new();
        assert!(
            !has_core_runtime(&rt),
            "fresh runtime must have no CoreRuntime"
        );
        // Run 1: the fetch is spawned onto the CoreRuntime's tokio runtime
        // and is still pending (the listener never accepts) when the script
        // returns. AfterScript::Nothing leaves the loop un-run, so the op is
        // in flight at the end of the run.
        let started = rt
            .execute_script_draining(
                "run1.js",
                &format!(
                    r#"
                    globalThis.__run1_settled = false;
                    globalThis.__unhandled = 0;
                    process.on('unhandledRejection', () => {{ globalThis.__unhandled++; }});
                    const p = __oam.fetch(JSON.stringify({{ url: 'http://127.0.0.1:{port}/' }}));
                    globalThis.__run1_op = p;
                    p.then(
                        () => {{ globalThis.__run1_settled = 'resolved'; }},
                        () => {{ globalThis.__run1_settled = 'rejected'; }},
                    );
                    'started'
                    "#
                ),
                AfterScript::Nothing,
            )
            .expect("run 1 starts the fetch");
        assert_eq!(started, "started");
        assert!(
            has_core_runtime(&rt),
            "the fetch must have built run 1's CoreRuntime"
        );
        assert!(
            rt.isolate
                .get_slot::<oam_core::CoreRuntime>()
                .is_some_and(oam_core::CoreRuntime::has_inflight),
            "the stalled fetch must still be in flight when run 1 ends"
        );

        rt.reset_run_slots().expect("run slots");
        assert!(
            !has_core_runtime(&rt),
            "reset_run_slots must drop run 1's CoreRuntime (cancelling its op)"
        );

        // Run 2a: a plain module (no core-runtime op) starts and ends with no
        // runtime, and run 1's op never settled.
        run_inline_module(
            &mut rt,
            "globalThis.__run2_plain = String(globalThis.__run1_settled);",
        )
        .unwrap();
        assert!(
            !has_core_runtime(&rt),
            "a second run that touches no core-runtime op must not build CoreRuntime"
        );
        let plain = rt
            .execute_script_draining("read.js", "globalThis.__run2_plain", AfterScript::Nothing)
            .unwrap();
        assert_eq!(plain, "false", "run 1's op settled into run 2: {plain}");

        // Run 2b: its first core op (oam.sleep) builds a fresh runtime and
        // completes promptly -- run 1's cancelled fetch never arrives.
        let run2_started = std::time::Instant::now();
        run_inline_module(
            &mut rt,
            r#"
            const t0 = Date.now();
            await oam.sleep(1);
            globalThis.__run2_after = String(globalThis.__run1_settled);
            globalThis.__run2_op_ms = Date.now() - t0;
            "#,
        )
        .unwrap();
        let run2_elapsed = run2_started.elapsed();
        assert!(
            has_core_runtime(&rt),
            "run 2's first core op must build a fresh CoreRuntime"
        );
        let after = rt
            .execute_script_draining(
                "read.js",
                "globalThis.__run2_after + ':' + globalThis.__run1_settled + ':' + \
                 globalThis.__unhandled",
                AfterScript::Nothing,
            )
            .unwrap();
        assert_eq!(
            after, "false:false:0",
            "run 1's op must never settle into run 2 (no callback, no unhandled rejection): {after}"
        );
        assert!(
            run2_elapsed < std::time::Duration::from_secs(2),
            "run 2 waited on run 1's work ({run2_elapsed:?})"
        );
        drop(listener);
    }

    /// `__oam.forkSpawn` reaches the CoreRuntime through a direct slot read:
    /// on a fresh runtime (and again on a second run after reset_run_slots)
    /// it builds the runtime lazily and returns a worker id, not a
    /// runtime-not-initialized error.
    #[test]
    fn fork_spawn_builds_core_runtime_lazily_and_again_after_reset() {
        let child = temp_path("lazy-fork-child.cjs");
        std::fs::write(&child, "// lazy CoreRuntime fork child\n").expect("write child");
        let js_child = js_path(&child);
        let mut rt = JsRuntime::new();
        for round in 0..2 {
            assert!(
                !has_core_runtime(&rt),
                "round {round}: must start with no CoreRuntime"
            );
            let result = rt
                .execute_script_draining(
                    "lazy_fork.js",
                    &format!(
                        r#"
                        try {{
                            const id = __oam.forkSpawn('{js_child}', null);
                            'id:' + typeof id + ':' + id
                        }} catch (e) {{
                            'err:' + e.message
                        }}
                        "#
                    ),
                    AfterScript::Nothing,
                )
                .unwrap();
            assert!(
                !result.contains("runtime not initialized"),
                "round {round}: forkSpawn hit the runtime-not-initialized fallback: {result}"
            );
            let id = result.strip_prefix("id:number:").unwrap_or_else(|| {
                panic!("round {round}: forkSpawn must return a handle, got: {result}")
            });
            let id: u64 = id.parse().unwrap_or_else(|_| {
                panic!("round {round}: forkSpawn id is not an integer: {result}")
            });
            assert!(id >= 1, "round {round}: worker ids start at 1, got {id}");
            assert!(
                has_core_runtime(&rt),
                "round {round}: forkSpawn must have built the CoreRuntime"
            );
            rt.reset_run_slots().expect("run slots");
        }
        let _ = std::fs::remove_file(&child);
    }

    /// `tcpConnect`'s ticket spec (`connect_pin_arg`) reaches the CoreRuntime
    /// through a direct slot read: on a fresh runtime it builds the runtime
    /// lazily and then refuses the unknown ticket, not with "runtime not
    /// initialized".
    #[test]
    fn tcp_connect_ticket_spec_builds_core_runtime_lazily() {
        let mut rt = JsRuntime::new();
        assert!(
            !has_core_runtime(&rt),
            "fresh runtime must have no CoreRuntime"
        );
        run_inline_module(
            &mut rt,
            r#"
            try {
                await __oam.node.tcpConnect('localhost', 1, 50, JSON.stringify({ ticket: 1 }));
                globalThis.__ticket_result = 'resolved';
            } catch (e) {
                globalThis.__ticket_result = 'err:' + e.message;
            }
            "#,
        )
        .unwrap();
        assert!(
            has_core_runtime(&rt),
            "the ticket branch of connect_pin_arg must have built the CoreRuntime"
        );
        let result = rt
            .execute_script_draining(
                "read.js",
                "globalThis.__ticket_result",
                AfterScript::Nothing,
            )
            .unwrap();
        assert!(
            result.contains("resolve ticket 1 is gone"),
            "expected the ticket-gone error, got: {result}"
        );
        assert!(
            !result.contains("runtime not initialized"),
            "got the runtime-not-initialized fallback: {result}"
        );
    }

    /// The zstd handle ops reach the CoreRuntime through `zstd_engine`'s
    /// direct slot read: on a fresh runtime each builds the runtime lazily
    /// and then reports the unknown handle as closed, not a
    /// runtime-not-initialized error.
    #[test]
    fn zstd_handle_ops_build_core_runtime_lazily_and_report_closed_handle() {
        let cases = [
            (
                "zstdHandleWriteSync",
                "__oam.node.zstdHandleWriteSync(1, 0, undefined, 0)",
            ),
            (
                "zstdHandleWrite",
                "__oam.node.zstdHandleWrite(1, 0, undefined, 0)",
            ),
            ("zstdHandleReset", "__oam.node.zstdHandleReset(1)"),
        ];
        let mut rt = JsRuntime::new();
        for (name, call) in cases {
            rt.reset_run_slots().expect("run slots");
            assert!(
                !has_core_runtime(&rt),
                "{name}: must start with no CoreRuntime"
            );
            let result = rt
                .execute_script_draining(
                    "zstd_lazy.js",
                    &format!(
                        r#"
                        try {{
                            const v = {call};
                            'no-throw:' + typeof v
                        }} catch (e) {{
                            'err:' + e.message
                        }}
                        "#
                    ),
                    AfterScript::Nothing,
                )
                .unwrap();
            assert!(
                has_core_runtime(&rt),
                "{name}: must have built the CoreRuntime"
            );
            assert_eq!(
                result, "err:zstd handle 1 is closed",
                "{name}: got: {result}"
            );
        }
    }

    /// An async `WebAssembly.compile` at top level with NO timers keeps the
    /// loop alive through the no-CoreRuntime DRAIN_SLICE path (a plain sleep
    /// between polls), settles, and leaves the CoreRuntime unbuilt.
    #[test]
    fn wasm_async_compile_completes_without_building_core_runtime() {
        let mut rt = JsRuntime::new();
        let started = std::time::Instant::now();
        run_inline_module(
            &mut rt,
            r#"
            // The 8-byte wasm header compiles as an empty module.
            const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]);
            const mod = await WebAssembly.compile(bytes);
            globalThis.__wasm_compiled = mod instanceof WebAssembly.Module;
            "#,
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            !has_core_runtime(&rt),
            "a WebAssembly.compile-only script must not build CoreRuntime"
        );
        let compiled = rt
            .execute_script_draining(
                "read.js",
                "String(globalThis.__wasm_compiled)",
                AfterScript::Nothing,
            )
            .unwrap();
        assert_eq!(compiled, "true", "the compile promise must have settled");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "wasm compile took far too long ({elapsed:?}); possible spin/missed wake"
        );
    }

    /// With no CoreRuntime, a timer plus V8 platform work (an
    /// `Atomics.waitAsync` timeout task, posted delayed) takes the chunk-wait
    /// early-wake path: the loop leaves its timer-deadline wait when the
    /// platform task falls due, runs it, and still builds no CoreRuntime.
    #[test]
    fn platform_task_wakes_a_timer_only_chunk_wait_without_building_core_runtime() {
        let mut rt = JsRuntime::new();
        let started = std::time::Instant::now();
        run_inline_module(
            &mut rt,
            r#"
            globalThis.__chunk_waiter = false;
            globalThis.__chunk_timer = false;
            setTimeout(() => { globalThis.__chunk_timer = true; }, 150);
            const sab = new Int32Array(new SharedArrayBuffer(4));
            const { async, value } = Atomics.waitAsync(sab, 0, 0, 40);
            if (!async) throw new Error('waitAsync settled synchronously');
            value.then(() => { globalThis.__chunk_waiter = true; });
            "#,
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            !has_core_runtime(&rt),
            "a timer plus platform work must not build CoreRuntime"
        );
        let flags = rt
            .execute_script_draining(
                "read.js",
                "String(globalThis.__chunk_waiter) + ':' + String(globalThis.__chunk_timer)",
                AfterScript::Nothing,
            )
            .unwrap();
        assert_eq!(
            flags, "true:true",
            "the platform task and the timer must both have run"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(140),
            "returned before the timer was due: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "wait took far too long ({elapsed:?}); possible spin/missed wake"
        );
    }

    /// `tick` on a runtime with no CoreRuntime: a due-soon timer is waited
    /// for by sleeping (not returning at the timer, not spinning), a posted
    /// V8 platform task runs, the timer fires, and the CoreRuntime stays
    /// unbuilt.
    #[test]
    fn tick_without_core_runtime_runs_platform_tasks_and_waits_for_its_timer() {
        let mut rt = JsRuntime::new();
        assert!(
            !has_core_runtime(&rt),
            "fresh runtime must have no CoreRuntime"
        );
        rt.execute_script_draining(
            "arm.js",
            r#"
            globalThis.__tick_fired = false;
            globalThis.__tick_waiter = false;
            setTimeout(() => { globalThis.__tick_fired = true; }, 30);
            globalThis.__sab = new Int32Array(new SharedArrayBuffer(4));
            const { async, value } = Atomics.waitAsync(globalThis.__sab, 0, 0, 10000);
            if (!async) throw new Error('waitAsync settled synchronously');
            value.then(() => { globalThis.__tick_waiter = true; });
            'armed'
            "#,
            AfterScript::Nothing,
        )
        .expect("arm script runs");
        rt.execute_script_draining(
            "notify.js",
            "Atomics.notify(globalThis.__sab, 0); 'notified'",
            AfterScript::Nothing,
        )
        .expect("notify script runs");
        assert!(
            !has_core_runtime(&rt),
            "arming a timer and platform tasks must not build CoreRuntime"
        );

        let started = std::time::Instant::now();
        rt.tick(std::time::Duration::from_millis(200))
            .expect("tick returns");
        let elapsed = started.elapsed();
        assert!(!has_core_runtime(&rt), "tick must not build CoreRuntime");
        let flags = rt
            .execute_script_draining(
                "read.js",
                "String(globalThis.__tick_waiter) + ':' + String(globalThis.__tick_fired)",
                AfterScript::Nothing,
            )
            .unwrap();
        assert_eq!(
            flags, "true:true",
            "the platform task and the timer must both have run"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(180),
            "tick returned before its budget (its idle wait was skipped): {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "tick took far too long ({elapsed:?}); possible spin"
        );
    }

    /// `tick` with no CoreRuntime and a delayed V8 platform task (no JS
    /// timer): the idle sleep wakes at the task's due time (the early-wake
    /// `continue`), the task runs, and the tick still serves its budget
    /// without building the CoreRuntime.
    #[test]
    fn tick_without_core_runtime_early_wakes_for_a_delayed_platform_task() {
        let mut rt = JsRuntime::new();
        rt.execute_script_draining(
            "arm.js",
            r#"
            globalThis.__tick_delayed = false;
            const sab = new Int32Array(new SharedArrayBuffer(4));
            const { async, value } = Atomics.waitAsync(sab, 0, 0, 40);
            if (!async) throw new Error('waitAsync settled synchronously');
            value.then(() => { globalThis.__tick_delayed = true; });
            'armed'
            "#,
            AfterScript::Nothing,
        )
        .expect("arm script runs");
        assert!(
            !has_core_runtime(&rt),
            "arming a platform task must not build CoreRuntime"
        );
        let started = std::time::Instant::now();
        rt.tick(std::time::Duration::from_millis(200))
            .expect("tick returns");
        let elapsed = started.elapsed();
        assert!(!has_core_runtime(&rt), "tick must not build CoreRuntime");
        let ran = rt
            .execute_script_draining(
                "read.js",
                "String(globalThis.__tick_delayed)",
                AfterScript::Nothing,
            )
            .unwrap();
        assert_eq!(
            ran, "true",
            "the delayed platform task must have run during the tick"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(180),
            "tick did not serve its budget: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "tick took far too long ({elapsed:?}); possible spin"
        );
    }
}

/// What [`JsRuntime::execute_script_draining`] runs after the script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterScript {
    /// A tick point: the nextTick queue, then the microtasks, until both are
    /// empty.
    TicksAndMicrotasks,
    /// A microtask checkpoint alone.
    Microtasks,
    /// Nothing.
    Nothing,
}
