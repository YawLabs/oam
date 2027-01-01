//! ES module execution: host-driven graph preload, instantiate, evaluate.
//!
//! Design: the host (CLI/loader) preloads the whole module graph BEFORE
//! instantiation, so rich ODIF errors happen at load time where they can
//! carry codes and context. V8's resolve callback — which cannot fail
//! gracefully — then only looks up edges recorded during preload, so
//! callback-time resolution can never diverge from load-time resolution.
//!
//! The module map lives in an isolate slot because the resolve callback
//! must be a zero-capture function (rusty_v8 maps it to a C callback).
//!
//! Module identity: map keys are canonical paths (`module_key`):
//! `std::fs::canonicalize` of the absolute path, so symlinks, Windows 8.3
//! short names and drive/case aliases of one file all share a key -- the same
//! resolution the loader applies to imported paths. On a case-insensitive
//! filesystem './A.ts' and './a.ts' are therefore ONE module instance where
//! the canonical form folds them (Windows reports the on-disk spelling).
//! Only a path that cannot be canonicalized (a missing file) falls back to
//! the lexically-normalized form ('.'/'..' collapsed — std::path::absolute
//! keeps '..' on POSIX, which would both double-instantiate modules and make
//! '..'-spelled import cycles recurse forever).

use oam_diagnostics::{Diagnostic, Origin, Severity};
use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroI32;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::JsRuntime;

/// What the engine needs from the embedder to load a module graph.
/// Errors are ODIF diagnostics — the engine never invents prose errors
/// for problems the host can describe precisely.
///
/// `Sync` because the graph loader overlaps module preparation: a small
/// worker pool calls `load` for paths the isolate thread has not popped yet
/// (see [`GraphPrefetcher`]), so `load` must tolerate concurrent calls for
/// DIFFERENT paths — the loader never loads one path twice concurrently.
/// `resolve` is only ever called from the isolate thread.
pub trait ModuleHost: Sync {
    /// Resolve `specifier` as written in the module at `referrer`.
    fn resolve(&self, specifier: &str, referrer: &Path) -> Result<PathBuf, Vec<Diagnostic>>;
    /// Read and prepare (e.g. transpile) the module at `path` as JS source.
    fn load(&self, path: &Path) -> Result<String, Vec<Diagnostic>>;
}

/// Raw pointer to the active `ModuleHost`, parked in an isolate slot so the
/// zero-capture import() ops (`op_dyn_resolve`, `op_dyn_load`) and
/// `require()` of an ES module ([`require_esm`]) can resolve and load on
/// demand the same way the static graph does. The pointer is valid
/// ONLY while the `execute_*` call that parked it is on the stack (the host is
/// borrowed for that whole call). The ops run from JS -- the import() hook and
/// the promise jobs js/esm_loader.js queues -- and every microtask checkpoint
/// that can run those jobs is inside an `execute_*` call or on a path that
/// clears the slot first, so an op either finds the live pointer or None. Each
/// op reads the slot when it runs ([`with_active_host`]); none keeps it.
///
/// SAFETY contract -- enforced by EVERY entry point that runs JS on the
/// isolate:
///  - `execute_module` and the CommonJS entry path (`run_cjs_entry`, behind
///    `execute_cjs`) park `Some(host_ptr)` and clear to `None` on return, on
///    every return path: each is a wrapper that clears after its body.
///  - `reset_run_slots` clears to `None` -- every `execute_*` entry calls it
///    first, so a run never starts with an earlier run's pointer.
///  - `tick`, `repl_eval`, `execute_script`, `run_registered_tests`,
///    `process_exit_code` and the 'exit' emit clear to `None` at their head
///    -- they run JS that may call `import()` or `require()` of an ES module
///    but have no host of their own.
///
/// If a new JS-running entry point is added, it MUST clear this slot before
/// running any JS (microtask checkpoints included), or an import() op will
/// deref a stale pointer.
struct ActiveHost(Option<*const (dyn ModuleHost + 'static)>);

#[derive(Default)]
struct ModuleMap {
    /// Which run's map this is, for js/esm_loader.js's job cache.
    generation: u32,
    by_path: HashMap<PathBuf, v8::Global<v8::Module>>,
    /// Identity hashes are NOT unique (V8 documents this); collisions are
    /// disambiguated in the resolve callback by module identity comparison.
    paths_by_hash: HashMap<NonZeroI32, Vec<PathBuf>>,
    /// (referrer path, specifier as written) -> resolved path, recorded at
    /// preload so the V8 resolve callback is a pure lookup.
    edges: HashMap<(PathBuf, String), PathBuf>,
    /// Modules compiled this run whose bytecode-cache lookup missed (or whose
    /// blob V8 rejected), with the key to store under. Drained by
    /// `store_pending_code_cache` AFTER the graph evaluates, so the produced
    /// blob carries the inner functions evaluation compiled -- producing at
    /// compile time captured the top level only.
    pending_code_cache: Vec<(PathBuf, crate::code_cache::CacheKey)>,
    /// Default facades `require()` has built ([`default_facade`]), which
    /// numbers each one's map key.
    facades: usize,
    /// CommonJS dependencies of an ES graph whose body threw while a graph
    /// load ran them, with what the load reported. node runs such a module
    /// once, as part of the graph's evaluation, and the graph stays errored:
    /// every later `import()` or `require()` of it sees that same error. oam
    /// runs the module while the graph loads and drops it from the CommonJS
    /// cache when it throws (a direct `require()` of it runs it again, as
    /// node's does), so the graph load replays this record instead of
    /// running the body a second time.
    failed_cjs: HashMap<PathBuf, (v8::Global<v8::Value>, Diagnostic)>,
}

/// The module graph loads on the stack, innermost last. A load can nest: a
/// CommonJS dependency runs while its graph is loading (oam runs it at load
/// time, where node runs it while the graph evaluates), and a `require()` of
/// an ES module inside it loads a graph of its own. (An `import()` there is
/// only resolved; its promise jobs load the graph later, one module at a
/// time, each a load of its own on this stack -- op_dyn_load.) What
/// `require()` of an ES module needs from the outer loads is which of their
/// modules node would have in evaluation at that point
/// ([`evaluating_in_loads`]), so a load records its entry and the CommonJS
/// dependency it is running.
#[derive(Default)]
struct GraphLoads(Vec<GraphLoad>);

struct GraphLoad {
    entry: PathBuf,
    /// A graph a `require()` loads ([`require_esm`]): node's
    /// getModuleJobForRequire refuses an import in it of a module that is
    /// in evaluation, or of a CommonJS module whose body is running.
    for_require: bool,
    /// The CommonJS dependency whose body is running, if one is.
    executing_cjs: Option<PathBuf>,
    /// [`evaluating_in_loads`] as last computed while this load was the
    /// innermost one. The walk covers every outer load's graph, and a
    /// `require()` graph asks it once per import of an already-compiled
    /// module, so recomputing it each time costs edges x outer graph size.
    /// It stays valid while nothing it read changes: the outer loads are
    /// suspended, so only this load can change it, by compiling a module the
    /// walk visited (that adds its imports) or by running a CommonJS
    /// dependency (whose nested loads can evaluate modules). Both clear it.
    evaluating_memo: Option<EvaluatingInLoads>,
}

/// What [`evaluating_in_loads`] found: the modules node would have in
/// evaluation, and every module the walk read the imports or status of.
struct EvaluatingInLoads {
    evaluating: HashSet<PathBuf>,
    visited: HashSet<PathBuf>,
}

/// How many synchronous `require()`s of an ES module are running
/// ([`require_esm_sync`], from its load to the end of evaluation). node's
/// require() runs no ticks and no promise jobs before it returns, so no
/// load nested anywhere inside one -- a `require()` a CommonJS dependency of
/// the required graph makes -- may drain them, whichever load is innermost.
#[derive(Default)]
struct RequireDepth(usize);

/// Whether a synchronous `require()` of an ES module is on the stack.
fn inside_require(scope: &mut v8::PinScope<'_, '_>) -> bool {
    scope.get_slot::<RequireDepth>().is_some_and(|d| d.0 > 0)
}

/// The import a graph load could not resolve, kept beside the diagnostic so
/// `require()` can raise node's ERR_MODULE_NOT_FOUND for it, which names the
/// importer and the specifier.
#[derive(Default)]
struct UnresolvedDuringLoad(Option<(String, PathBuf)>);

/// The exception a failed graph load caught, as catch_to_diagnostic last
/// saw it. A diagnostic carries only text; `require()` of an ES module
/// rethrows the error itself -- a CommonJS dependency's throw, a syntax
/// error -- as node's does.
#[derive(Default)]
struct CaughtDuringLoad(Option<v8::Global<v8::Value>>);

/// The last CommonJS body a graph load ran that threw (or whose earlier
/// throw a load replayed, `ModuleMap::failed_cjs`): the value and the
/// diagnostic the load failed with. The entry's load reads it to tell that
/// throw -- which node reaches as the rejection of the entry's evaluation
/// (#437) -- from a link or syntax error, which stays a load failure. The
/// diagnostic must be the very one the load returned: a body the program
/// caught the throw of (a `require()` in a try) leaves its record here
/// while the load goes on, and may fail later of something else.
#[derive(Default)]
struct CjsBodyThrew(Option<(v8::Global<v8::Value>, Diagnostic)>);

/// The diagnostic code a load uses for node's ERR_REQUIRE_CYCLE_MODULE, which
/// [`require_esm`] turns back into that error.
const REQUIRE_CYCLE_CODE: &str = "ERR_REQUIRE_CYCLE_MODULE";

/// Unhandled promise rejections, tracked via V8's reject callback so a
/// detached `Promise.reject(...)` cannot exit 0 in silence (Node parity:
/// ERR_UNHANDLED_REJECTION). Lives in an isolate slot for the same
/// zero-capture reason as ModuleMap. Carries the rejection VALUE (not just
/// text) so a process 'unhandledRejection' listener gets the real reason.
#[derive(Default)]
pub(crate) struct RejectionLedger {
    /// The reason VALUE only. Stringifying here would run user
    /// `toString`/`Symbol.toPrimitive` inside V8's reject callback -- which
    /// Node does not do, and which throws outright for a Symbol reason,
    /// leaving a scheduled exception that surfaces at the next check as a
    /// bogus "Cannot convert a Symbol value to a string" at the reject site.
    unhandled: Vec<(v8::Global<v8::Promise>, v8::Global<v8::Value>)>,
}

/// The ES module entry's evaluation promise while the event loop runs it: a
/// tick point stops at the microtask checkpoint that rejects it. node
/// reports an entry's throw from inside the drain that resumed it (a
/// top-level await a timer or an op settled), so the ticks its top level
/// queued before the throw never run (#345). Cleared once the entry has
/// settled, so the tick points after that run in full.
#[derive(Default)]
pub(crate) struct EntryEvaluation(Option<v8::Global<v8::Promise>>);

/// Whether the parked entry evaluation ([`EntryEvaluation`]) has rejected.
fn entry_rejected(scope: &mut v8::PinScope<'_, '_>) -> bool {
    let Some(entry) = scope
        .get_slot::<EntryEvaluation>()
        .and_then(|e| e.0.clone())
    else {
        return false;
    };
    v8::Local::new(scope, &entry).state() == v8::PromiseState::Rejected
}

/// Whether node would run the entry `path` as an ES module, which decides
/// when the ticks its top level queues run (#345): declared by extension or
/// package.json "type" ([`oam_loader::node_declared_module_kind`]), or, for a
/// typeless file, by node's own test of its syntax
/// ([`crate::cjs::contains_module_syntax`]). The source node tests is the
/// file as written -- for TypeScript, the code oam runs, which node's type
/// stripping matches but for an import whose every name is a type (node keeps
/// it as `import {} from ...`; oam drops it).
fn node_runs_as_esm(scope: &mut v8::PinScope<'_, '_>, host: &dyn ModuleHost, path: &Path) -> bool {
    if let Some(kind) = oam_loader::node_declared_module_kind(path) {
        return kind == oam_loader::ModuleKind::Esm;
    }
    // A typeless .js oam has already decided as node does.
    let key = module_key(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(kind) = crate::cjs::detected_kind(scope, &key) {
        return kind == oam_loader::ModuleKind::Esm;
    }
    let typescript = matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "mts" | "cts")
    );
    let source = if typescript {
        host.load(path).ok()
    } else {
        std::fs::read_to_string(path).ok()
    };
    source.is_some_and(|source| {
        crate::cjs::contains_module_syntax(scope, &source, &path.to_string_lossy())
    })
}

/// Park (or, with None, clear) the entry evaluation for [`entry_rejected`].
fn park_entry_evaluation(
    scope: &mut v8::PinScope<'_, '_>,
    promise: Option<v8::Local<'_, v8::Promise>>,
) {
    let parked = promise.map(|p| v8::Global::new(scope, p));
    scope.set_slot(EntryEvaluation(parked));
}

/// Uncaught exceptions V8 reports outside any TryCatch — microtask callbacks
/// are the reachable case: perform_microtask_checkpoint SWALLOWS their
/// exceptions (documented), and without a message listener V8 just printed
/// them to stdout while we exited 0 (review finding). The listener records
/// the VALUE here so a process 'uncaughtException' listener gets the real
/// Error; without a listener the event loop fails the run, like Node.
#[derive(Default)]
pub(crate) struct UncaughtLedger {
    entries: Vec<UncaughtEntry>,
    /// Set by the queueMicrotask wrapper ([`dispatch_microtask_throw`]) just
    /// before its fatal throw reaches [`message_listener`].
    next_fatal: Option<FatalThrow>,
    /// The throw site for a `next_fatal` that a listener threw.
    next_site: ThrowSite,
    /// The listener ended a checkpoint at a fatal throw
    /// ([`host_checkpoint`] lifts the termination).
    terminated: bool,
    /// A throw [`dispatch_uncaught_once`] already ran the ladder for, and
    /// that is on its way out as an ordinary exception (N-API's
    /// `napi_fatal_exception` leaves it pending on the native call).
    dispatched: Option<DispatchedThrow>,
}

/// What [`dispatch_uncaught_once`] recorded for the throw it let go on:
/// the value that propagates and the outcome the ladder gave for it, so
/// the top-level path that meets it answers that outcome rather than
/// running the ladder (and the 'uncaughtExceptionMonitor' listeners) a
/// second time.
#[cfg_attr(not(feature = "napi"), allow(dead_code))]
struct DispatchedThrow {
    value: v8::Global<v8::Value>,
    fatal: FatalThrow,
    site: ThrowSite,
    message: String,
}

/// One throw V8 reported outside any TryCatch.
pub(crate) struct UncaughtEntry {
    value: v8::Global<v8::Value>,
    /// `file:line: message`, the fallback report text.
    text: String,
    /// Already dispatched by the queueMicrotask wrapper, and fatal: the
    /// drain reports it without running the ladder a second time.
    fatal: Option<FatalThrow>,
    /// Where it was thrown: the source frame for a listener's own throw
    /// (its report names the listener's line, as node's does), and the
    /// `--trace-uncaught` stack of the throw V8 reported.
    site: ThrowSite,
}

/// Where a reported throw happened, rendered while V8's Message for it is
/// alive (it is gone once the TryCatch resets): node's source frame
/// (`<file>:<line>`, the line, a caret) and, under `--trace-uncaught`, the
/// `Thrown at:` stack.
#[derive(Default, Clone)]
pub(crate) struct ThrowSite {
    frame: Option<String>,
    thrown_at: Option<String>,
}

/// [`ThrowSite`] of `message`, or an empty one without a Message.
fn throw_site(
    scope: &v8::PinScope<'_, '_>,
    message: Option<v8::Local<'_, v8::Message>>,
) -> ThrowSite {
    match message {
        Some(message) => ThrowSite {
            frame: source_frame(scope, message),
            thrown_at: thrown_at(scope, message),
        },
        None => ThrowSite::default(),
    }
}

/// The fatal report of the exception pending on `tc` (`fatal_report`),
/// with the scope reset: for a throw out of the runtime's own startup -- an
/// option node refuses as the environment starts (initializeDns), which no
/// user code could have caught -- so no 'uncaughtException' listener is
/// asked, as none can be registered yet.
pub(crate) fn startup_report(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    context: &str,
) -> String {
    let Some(exception) = tc.exception() else {
        return crate::exception_to_error(tc, context).to_string();
    };
    let value = v8::Global::new(tc, exception);
    let message = crate::exception_to_error(tc, context).to_string();
    let site = throw_site(tc, tc.message());
    tc.reset();
    let local = v8::Local::new(tc, &value);
    fatal_report(tc, local, site, &message)
}

/// Isolate slot: this thread runs with `--trace-uncaught` (node keeps the
/// flag per environment, so a worker's own `execArgv` decides its own).
struct TraceUncaught;

/// Pick up `--trace-uncaught` from the flags snippet just run on this
/// isolate (`__oamTraceUncaught`, defined by the CLI's flags prelude), and
/// have V8 capture the stack of an uncaught throw from now on, as node's
/// environment does under the flag (`SetCaptureStackTraceForUncaughtExceptions`,
/// 10 frames). Called after every flags snippet -- the main thread's, a
/// worker's, an `oam.fork` pool isolate's -- and before any user code.
pub(crate) fn sync_trace_uncaught(scope: &mut v8::PinScope<'_, '_>) {
    let on = (|| {
        let context = scope.get_current_context();
        let global = context.global(scope);
        let key = v8::String::new(scope, "__oamTraceUncaught")?;
        Some(global.get(scope, key.into())?.is_true())
    })()
    .unwrap_or(false);
    if on && scope.get_slot::<TraceUncaught>().is_none() {
        scope.set_slot(TraceUncaught);
        scope.set_capture_stack_trace_for_uncaught_exceptions(true, 10);
    }
}

fn tracing_uncaught(scope: &v8::PinScope<'_, '_>) -> bool {
    scope.get_slot::<TraceUncaught>().is_some()
}

/// The `Thrown at:` block of node's fatal report under `--trace-uncaught`:
/// the frames V8 captured at the throw, as node's `FormatStackTrace`
/// prints them -- `    at <fn> (<script>:<line>:<col>)`, or without the
/// function name and parentheses when it has none, and an eval frame as
/// `[eval]` and the last one printed. None without the flag, or when V8
/// captured no trace (node then prints no block either); an empty trace is
/// still a block, with no frames, as node's is. Positions in a transpiled
/// file are mapped back to its source, as the report's source frame is.
fn thrown_at(scope: &v8::PinScope<'_, '_>, message: v8::Local<'_, v8::Message>) -> Option<String> {
    if !tracing_uncaught(scope) {
        return None;
    }
    let trace = message.get_stack_trace(scope)?;
    let mut out = String::new();
    for i in 0..trace.get_frame_count() {
        let Some(frame) = trace.get_frame(scope, i) else {
            continue;
        };
        let function = frame
            .get_function_name(scope)
            .map(|name| name.to_rust_string_lossy(scope))
            .unwrap_or_default();
        // The script's own name, as node's FormatStackTrace takes it
        // (GetScriptName): a `//# sourceURL=` comment renames the report's
        // source frame but not these lines, and an eval's name is empty.
        let script = frame
            .get_script_name(scope)
            .map(|name| name.to_rust_string_lossy(scope))
            .unwrap_or_default();
        let (mut line, mut column) = (frame.get_line_number(), frame.get_column());
        if line > 0
            && column > 0
            && let Some((src_line, src_col)) =
                oam_loader::sourcemap::lookup(&script, line as u32, column as u32 - 1)
        {
            (line, column) = (src_line as usize, src_col as usize + 1);
        }
        if frame.is_eval() {
            if frame.get_script_id() == 0 {
                out.push_str(&format!("    at [eval]:{line}:{column}\n"));
            } else {
                out.push_str(&format!("    at [eval] ({script}:{line}:{column})\n"));
            }
            break;
        }
        if function.is_empty() {
            out.push_str(&format!("    at {script}:{line}:{column}\n"));
        } else {
            out.push_str(&format!("    at {function} ({script}:{line}:{column})\n"));
        }
    }
    Some(out)
}

/// Why a microtask throw the wrapper already dispatched is fatal.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FatalThrow {
    /// Nothing consumed it.
    NoConsumer,
    /// An 'uncaughtException' (or monitor) listener threw; node exits 7.
    ListenerThrew,
}

/// `natives.dispatchMicrotaskThrow(err)`, from the queueMicrotask wrapper's
/// catch: run the uncaught ladder on a microtask's throw. Ok(true): a
/// listener took it. Ok(false): nothing did; the wrapper rethrows `err`,
/// noted here as an already-dispatched fatal (#398). Err(thrown): a
/// listener threw; the caller throws that, noted the same way, with its
/// throw-site frame kept here -- by the time V8 reports a microtask's throw
/// it has rebuilt the Message from the error's stack, which points at
/// `new Error` rather than the `throw` node's report shows.
pub(crate) fn dispatch_microtask_throw(
    scope: &mut v8::PinScope<'_, '_>,
    err: v8::Local<'_, v8::Value>,
) -> Result<bool, v8::Global<v8::Value>> {
    v8::tc_scope!(let tc, scope);
    let (fatal, site, outcome) = match dispatch_uncaught(tc, err) {
        Uncaught::Handled => return Ok(true),
        Uncaught::Fatal => (FatalThrow::NoConsumer, ThrowSite::default(), Ok(false)),
        Uncaught::HandlerThrew { value, site, .. } => (FatalThrow::ListenerThrew, site, Err(value)),
    };
    if let Some(ledger) = tc.get_slot_mut::<UncaughtLedger>() {
        ledger.next_fatal = Some(fatal);
        ledger.next_site = site;
    }
    outcome
}

/// A microtask checkpoint the host runs with no JS on the stack. A fatal
/// microtask throw ends it where it happens: node exits at the throw, so no
/// later promise job of the same drain runs (#398). The message listener
/// terminates execution for that; this lifts the termination again, so the
/// report and the 'exit' listeners can run. The fatal entry stays on the
/// ledger for the caller's drain ([`drain_uncaught`]).
pub(crate) fn host_checkpoint(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) {
    tc.perform_microtask_checkpoint();
    lift_fatal_termination(tc);
}

/// Undo the termination [`message_listener`] requested for a fatal throw.
fn lift_fatal_termination(tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>) {
    let terminated = tc
        .get_slot_mut::<UncaughtLedger>()
        .is_some_and(|ledger| std::mem::take(&mut ledger.terminated));
    if terminated {
        tc.cancel_terminate_execution();
        tc.reset();
    }
}

/// Whether the ledger holds a fatal throw the wrapper already dispatched.
fn fatal_pending(scope: &mut v8::PinScope<'_, '_>) -> bool {
    scope
        .get_slot::<UncaughtLedger>()
        .is_some_and(|ledger| ledger.entries.iter().any(|entry| entry.fatal.is_some()))
}

/// What the run's first fatal error was: the value thrown (or rejected, for
/// an unhandled rejection: `from_promise`). The diagnostics carry the
/// rendered report; a worker hands its parent the value itself, as node's
/// does (#399).
#[derive(Default)]
pub(crate) struct FatalThrown(pub(crate) Option<(v8::Global<v8::Value>, bool)>);

/// Note `value` as the run's fatal error, unless one is noted already (node
/// reports the first).
fn note_fatal_thrown(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    from_promise: bool,
) {
    if scope
        .get_slot::<FatalThrown>()
        .is_some_and(|noted| noted.0.is_some())
    {
        return;
    }
    let value = v8::Global::new(scope, value);
    scope.set_slot(FatalThrown(Some((value, from_promise))));
}

/// V8 message listener. Zero capture, raw C ABI.
///
/// # Safety
/// Only V8 invokes this, as the isolate message listener, with the exact
/// C ABI signature; `message`/`exception` are V8 Locals valid for the call and
/// touched only under the callback scope opened below.
pub(crate) unsafe extern "C" fn message_listener(
    message: v8::Local<v8::Message>,
    exception: v8::Local<v8::Value>,
) {
    v8::callback_scope!(unsafe scope, message);
    let text = message.get(scope).to_rust_string_lossy(scope);
    let mut line = message.get_line_number(scope).unwrap_or(0);
    let file = message
        .get_script_resource_name(scope)
        .and_then(|name| name.to_string(scope))
        .map(|name| name.to_rust_string_lossy(scope))
        .unwrap_or_else(|| "<unknown>".to_string());
    // Transpiled files: remap the codegen line to the source line before
    // the position is frozen into the report string.
    if line > 0
        && let Some((src_line, _)) =
            oam_loader::sourcemap::lookup(&file, line as u32, message.get_start_column() as u32)
    {
        line = src_line as usize;
    }
    let value = v8::Global::new(scope, exception);
    let (fatal, mut site) = scope
        .get_slot_mut::<UncaughtLedger>()
        .map(|ledger| {
            (
                ledger.next_fatal.take(),
                std::mem::take(&mut ledger.next_site),
            )
        })
        .unwrap_or_default();
    // A listener's own throw keeps the stack captured at it; any other
    // throw's is this Message's.
    if site.thrown_at.is_none() {
        site.thrown_at = thrown_at(scope, message);
    }
    // End the checkpoint at a fatal throw, when the host runs it with no JS
    // on the stack ([`host_checkpoint`] lifts the termination): the next
    // microtask stops at its first instruction and V8 drops the rest of the
    // queue. With JS on the stack (a checkpoint inside a dynamic import) the
    // termination would unwind that JS too, so the throw is only recorded
    // there and reported at the next drain. Not in a worker: node's worker
    // still runs the rest of the drain before it stops (conformance case
    // 474).
    let terminate = fatal.is_some()
        && scope
            .get_slot::<oam_core::worker::WorkerContext>()
            .is_none()
        && v8::StackTrace::current_stack_trace(scope, 1).is_none_or(|t| t.get_frame_count() == 0);
    if let Some(ledger) = scope.get_slot_mut::<UncaughtLedger>() {
        ledger.entries.push(UncaughtEntry {
            value,
            text: format!("{file}:{line}: {text}"),
            fatal,
            site,
        });
        ledger.terminated |= terminate;
    }
    if terminate {
        scope.terminate_execution();
    }
}

/// The program's `process` object for the host's hooks: the internal
/// reference (`__oamProcessRef`, see lib.rs) node's own machinery holds, so
/// a program that replaces `globalThis.process` (a bundler shim,
/// test-timers-process-tampering) keeps its listeners reachable from here,
/// as the exit path already did. `globalThis.process` only when that
/// reference is missing.
fn process_object<'s>(
    tc: &mut v8::PinnedRef<'s, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Option<v8::Local<'s, v8::Object>> {
    let context = tc.get_current_context();
    let global = context.global(tc);
    for name in ["__oamProcessRef", "process"] {
        let key = v8::String::new(tc, name)?;
        if let Some(value) = global.get(tc, key.into())
            && let Ok(process) = v8::Local::<v8::Object>::try_from(value)
        {
            return Some(process);
        }
    }
    None
}

/// The function the snapshot JS stored on the global under `name`
/// (`__oamDispatchUncaught`, `__oamDrainTicks`, ...), or None when it is
/// missing (early boot, stripped globals) or not a function.
fn global_function<'s>(
    tc: &mut v8::PinnedRef<'s, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    name: &str,
) -> Option<v8::Local<'s, v8::Function>> {
    let context = tc.get_current_context();
    let global = context.global(tc);
    let key = v8::String::new(tc, name)?;
    v8::Local::<v8::Function>::try_from(global.get(tc, key.into())?).ok()
}

/// What [`emit_process_event_outcome`] found.
pub(crate) enum Emitted {
    /// No listener for the event (or no `process.emit` to call).
    NoListener,
    /// A listener ran without throwing.
    Handled,
    /// A listener threw: its exception, captured before it was cleared.
    Threw {
        value: v8::Global<v8::Value>,
        site: ThrowSite,
        message: String,
    },
}

/// Deliver `event` to a `process` EventEmitter listener if one exists.
/// Returns true iff a listener ran without throwing (Node: a present
/// uncaughtException/unhandledRejection listener suppresses the default
/// fatal exit). A throwing handler is treated as not-handled, with its own
/// exception cleared; a caller that must report that throw instead uses
/// [`emit_process_event_outcome`].
pub(crate) fn emit_process_event(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    event: &str,
    args: &[v8::Local<v8::Value>],
) -> bool {
    matches!(
        emit_process_event_outcome(tc, event, args),
        Emitted::Handled
    )
}

/// [`emit_process_event`], telling a listener's throw apart from no
/// listener and keeping what it threw.
pub(crate) fn emit_process_event_outcome(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    event: &str,
    args: &[v8::Local<v8::Value>],
) -> Emitted {
    let lookup = (|| {
        let process = process_object(tc)?;
        let emit_key = v8::String::new(tc, "emit")?;
        let emit = v8::Local::<v8::Function>::try_from(process.get(tc, emit_key.into())?).ok()?;
        Some((process, emit))
    })();
    let Some((process, emit)) = lookup else {
        return Emitted::NoListener;
    };
    let Some(event_str) = v8::String::new(tc, event) else {
        return Emitted::NoListener;
    };
    let mut call_args: Vec<v8::Local<v8::Value>> = Vec::with_capacity(args.len() + 1);
    call_args.push(event_str.into());
    call_args.extend_from_slice(args);
    let recv: v8::Local<v8::Value> = process.into();
    match emit.call(tc, recv, &call_args) {
        // EventEmitter.emit returns true iff there were listeners.
        Some(result) if result.is_true() => Emitted::Handled,
        Some(_) => Emitted::NoListener,
        None => {
            let thrown = tc.exception().map(|e| {
                let value = v8::Global::new(tc, e);
                let message =
                    crate::exception_to_error(tc, &format!("'{event}' listener")).to_string();
                let site = throw_site(tc, tc.message());
                (value, site, message)
            });
            tc.reset();
            match thrown {
                Some((value, site, message)) => Emitted::Threw {
                    value,
                    site,
                    message,
                },
                None => Emitted::NoListener,
            }
        }
    }
}

/// An 'unhandledRejection' listener threw. node's processPromiseRejections
/// lets that throw propagate, so it reaches the uncaught-exception ladder
/// as an exception of its own and the report is of the LISTENER's error,
/// not the rejection's reason. None when a listener on the ladder consumes
/// it, else the fatal report (of the ladder's own throw when that threw).
fn rejection_listener_threw(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Global<v8::Value>,
    site: ThrowSite,
    message: String,
) -> Option<Diagnostic> {
    let local = v8::Local::new(tc, &value);
    let (local, site, message) = match dispatch_uncaught(tc, local) {
        Uncaught::Handled => return None,
        Uncaught::Fatal => (local, site, message),
        Uncaught::HandlerThrew {
            value,
            site,
            message,
        } => (v8::Local::new(tc, &value), site, message),
    };
    note_fatal_thrown(tc, local, false);
    Some(Diagnostic::new(
        FATAL_CODE,
        Severity::Error,
        Origin::Runtime,
        fatal_report(tc, local, site, &message),
    ))
}

/// True iff `process` has at least one listener for `event` — checked
/// BEFORE draining the rejection ledger so a no-listener rejection stays
/// in the ledger and is fatal at end-of-run.
fn process_has_listener(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    event: &str,
) -> bool {
    (|| {
        let process = process_object(tc)?;
        let count_key = v8::String::new(tc, "listenerCount")?;
        let count_fn =
            v8::Local::<v8::Function>::try_from(process.get(tc, count_key.into())?).ok()?;
        let event_str = v8::String::new(tc, event)?;
        let recv: v8::Local<v8::Value> = process.into();
        let result = count_fn.call(tc, recv, &[event_str.into()])?;
        Some(result.integer_value(tc).unwrap_or(0) > 0)
    })()
    .unwrap_or(false)
}

/// Fire 'unhandledRejection' for ledger entries that HAVE a listener,
/// promptly (Node fires after the microtask checkpoint, not at end-of-run).
/// No-listener rejections are left in the ledger for the fatal end check.
/// Called after each microtask checkpoint in the event loop. Returns
/// failures when a listener threw and nothing on the uncaught ladder
/// consumed it ([`rejection_listener_threw`]), or when the listener's queued
/// ticks threw fatally -- the pump must fail the run, not swallow them.
pub(crate) fn flush_handled_rejections(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Option<Vec<Diagnostic>> {
    if !process_has_listener(tc, "unhandledRejection") {
        return None;
    }
    let drained: Vec<(v8::Global<v8::Promise>, v8::Global<v8::Value>)> = tc
        .get_slot_mut::<RejectionLedger>()
        .map(|ledger| std::mem::take(&mut ledger.unhandled))
        .unwrap_or_default();
    let ran_listener = !drained.is_empty();
    for (promise, reason) in drained {
        let reason_local = v8::Local::new(tc, &reason);
        let promise_local = v8::Local::new(tc, &promise);
        if let Emitted::Threw {
            value,
            site,
            message,
        } = emit_process_event_outcome(
            tc,
            "unhandledRejection",
            &[reason_local, promise_local.into()],
        ) {
            // node's processPromiseRejections lets that throw leave the
            // batch, so the rest of it is never emitted: it exits at the
            // throw, or -- an 'uncaughtException' listener consuming it --
            // goes on with the rejections after it dropped (measured, node
            // v26: three rejections, a throwing listener and a consuming
            // 'uncaughtException' listener emit once).
            if let Some(report) = rejection_listener_threw(tc, value, site, message) {
                return Some(vec![report]);
            }
            break;
        }
    }
    // Explicit microtask policy: nothing flushes what the listener queued
    // (an async listener's continuation!) unless we do it here. A fatal
    // tick throw lands on the UncaughtLedger for the pump's next drain.
    if ran_listener && let Some(failure) = run_ticks_and_microtasks(tc) {
        return Some(failure);
    }
    None
}

/// Outcome of routing an exception through the JS uncaught ladder.
pub(crate) enum Uncaught {
    /// A listener consumed it; the run survives.
    Handled,
    /// Nothing consumed it; report the ORIGINAL exception and exit.
    Fatal,
    /// A listener itself threw. Node reports the SECONDARY exception (its
    /// TryCatchScope(kFatal) around _fatalException reports what it caught),
    /// not the original, and exits 7.
    HandlerThrew {
        value: v8::Global<v8::Value>,
        site: ThrowSite,
        message: String,
    },
}

/// Route an uncaught exception through the JS canonical dispatcher
/// (`__oamDispatchUncaught`: uncaughtExceptionMonitor -> capture callback ->
/// 'uncaughtException' listeners, all with Node's origin second argument).
/// [`Uncaught::Handled`] when JS consumed the error and the run survives.
/// Falls back to a bare 'uncaughtException' emit when the dispatcher global
/// is unavailable (early boot, stripped globals).
pub(crate) fn dispatch_uncaught(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    exception: v8::Local<v8::Value>,
) -> Uncaught {
    dispatch_uncaught_from(tc, exception, "uncaughtException")
}

/// [`dispatch_uncaught`] for a caller that, when nothing consumes the
/// error, lets the outcome go on as an ordinary throw instead of reporting
/// it itself -- N-API's `napi_fatal_exception`, whose error (or a
/// listener's own throw) leaves the native call pending. That throw is
/// noted on the ledger, and the top-level path it reaches answers the
/// outcome recorded here instead of running the ladder again, so the
/// 'uncaughtExceptionMonitor' listeners see it once, as in node.
///
/// The note is kept until that throw arrives (a newer one replaces it): no
/// host point short of its arrival knows it is not still on its way -- an
/// ES module entry's throw arrives as the evaluation's rejection, past
/// drains and loop turns. It is kept only for an object, matched by
/// identity: a primitive equal to it thrown later is a different throw,
/// which runs the ladder of its own, so a primitive the addon reports runs
/// the ladder again when it arrives. A listener's throw is the catchable
/// exception here, so the exit-7 stamp of its ladder run is undone until
/// the throw arrives uncaught ([`already_dispatched`] stamps it again then): JS that catches
/// it leaves no exit code behind for an unrelated fatal later.
#[cfg_attr(not(feature = "napi"), allow(dead_code))]
pub(crate) fn dispatch_uncaught_once(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    exception: v8::Local<v8::Value>,
) -> Uncaught {
    // An older note is dropped first: this call runs the ladder afresh even
    // when the same value was noted before (JS caught that earlier throw and
    // the addon reports it again), and a handled error leaves no note behind.
    if let Some(ledger) = tc.get_slot_mut::<UncaughtLedger>() {
        ledger.dispatched = None;
    }
    let outcome = dispatch_uncaught(tc, exception);
    let note = match &outcome {
        Uncaught::Handled => None,
        Uncaught::Fatal => Some(DispatchedThrow {
            value: v8::Global::new(tc, exception),
            fatal: FatalThrow::NoConsumer,
            site: ThrowSite::default(),
            message: String::new(),
        }),
        Uncaught::HandlerThrew {
            value,
            site,
            message,
        } => {
            clear_fatal_code(tc);
            Some(DispatchedThrow {
                value: value.clone(),
                fatal: FatalThrow::ListenerThrew,
                site: site.clone(),
                message: message.clone(),
            })
        }
    };
    if let Some(note) = note
        && v8::Local::new(tc, &note.value).is_object()
        && let Some(ledger) = tc.get_slot_mut::<UncaughtLedger>()
    {
        ledger.dispatched = Some(note);
    }
    outcome
}

/// The outcome [`dispatch_uncaught_once`] recorded for `exception`, taken
/// off the ledger, when `exception` is the very object it noted. A
/// listener's throw arriving uncaught gets its exit-7 stamp back.
fn already_dispatched(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    exception: v8::Local<v8::Value>,
) -> Option<Uncaught> {
    if !exception.is_object() {
        return None;
    }
    let noted = tc
        .get_slot::<UncaughtLedger>()
        .and_then(|ledger| ledger.dispatched.as_ref())
        .map(|note| note.value.clone())?;
    // Objects only (both sides): strict equality is identity for them.
    if !v8::Local::new(tc, &noted).strict_equals(exception) {
        return None;
    }
    let note = tc
        .get_slot_mut::<UncaughtLedger>()
        .and_then(|ledger| ledger.dispatched.take())?;
    Some(match note.fatal {
        FatalThrow::NoConsumer => Uncaught::Fatal,
        FatalThrow::ListenerThrew => {
            stamp_fatal_code(tc);
            Uncaught::HandlerThrew {
                value: note.value,
                site: note.site,
                message: note.message,
            }
        }
    })
}

/// [`dispatch_uncaught`] with the `origin` the listeners see: node's
/// `'unhandledRejection'` for an ES module entry's own throw, which reaches
/// it as the rejection of the module's evaluation.
pub(crate) fn dispatch_uncaught_from(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    exception: v8::Local<v8::Value>,
    origin: &str,
) -> Uncaught {
    if let Some(outcome) = already_dispatched(tc, exception) {
        return outcome;
    }
    let Some(dispatch) = global_function(tc, "__oamDispatchUncaught") else {
        return if emit_process_event(tc, "uncaughtException", &[exception]) {
            Uncaught::Handled
        } else {
            Uncaught::Fatal
        };
    };
    let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
    let Some(origin) = v8::String::new(tc, origin) else {
        return Uncaught::Fatal;
    };
    match dispatch.call(tc, recv, &[exception, origin.into()]) {
        Some(result) => {
            if result.is_true() {
                Uncaught::Handled
            } else {
                Uncaught::Fatal
            }
        }
        None => {
            // Capture the handler's own exception BEFORE clearing -- that is
            // what Node reports.
            let thrown = tc.exception().map(|e| {
                let value = v8::Global::new(tc, e);
                let message =
                    crate::exception_to_error(tc, "uncaughtException handler").to_string();
                let site = throw_site(tc, tc.message());
                (value, site, message)
            });
            tc.reset();
            stamp_fatal_code(tc);
            match thrown {
                Some((value, site, message)) => Uncaught::HandlerThrew {
                    value,
                    site,
                    message,
                },
                None => Uncaught::Fatal,
            }
        }
    }
}

/// Diagnostic code for an uncaught user exception. Rendered verbatim (see
/// `render` in oam_cli) because the message IS Node's fatal report.
pub(crate) const FATAL_CODE: &str = "OAM-RT0005";

/// Node's `<file>:<line>` + source line + caret preamble. Built from the V8
/// Message BEFORE the TryCatch is reset -- the message is gone after.
/// Takes the pin-erased scope: a TryCatch pin derefs to it, and every
/// Message method takes `&PinScope`.
fn source_frame(
    scope: &v8::PinScope<'_, '_>,
    message: v8::Local<'_, v8::Message>,
) -> Option<String> {
    let file = message
        .get_script_resource_name(scope)?
        .to_rust_string_lossy(scope);
    let line = message.get_line_number(scope)?;
    // Synthetic messages (eval wrappers) carry no usable location; Node
    // always has one, so print no frame at all rather than "undefined:0".
    if line == 0 || file.is_empty() || file == "undefined" {
        return None;
    }
    let src = message.get_source_line(scope)?.to_rust_string_lossy(scope);
    // Transpiled files: V8's position AND source line are codegen text.
    // With a source map registered, point at the line the user wrote --
    // position from the registry, text from the file on disk. Any failure
    // (no map, no mapping for this position, unreadable file) falls back
    // to the generated frame below, which is at least self-consistent.
    if let Some((src_line, src_col)) =
        oam_loader::sourcemap::lookup(&file, line as u32, message.get_start_column() as u32)
        && let Some(original) = read_source_line(&file, src_line)
    {
        let column = (src_col as usize).min(original.chars().count());
        let caret = format!("{}^", " ".repeat(column));
        return Some(format!("{file}:{src_line}\n{original}\n{caret}\n\n"));
    }
    // V8 hands back a nonsense column for some synthetic messages (an ESM
    // eval wrapper reported usize::MAX, which overflowed the repeat), so
    // clamp to the line we are pointing into.
    let column = message.get_start_column().min(src.chars().count());
    let caret = format!("{}^", " ".repeat(column));
    Some(format!(
        "{file}:{line}
{src}
{caret}

"
    ))
}

/// Line `line` (1-based) of `file` on disk, CR trimmed. The uncaught
/// report's code frame for a remapped position must show the SOURCE text
/// -- V8 only holds the codegen line.
fn read_source_line(file: &str, line: u32) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines()
        .nth(line.checked_sub(1)? as usize)
        .map(|l| l.trim_end_matches('\r').to_string())
}

/// Node prints an uncaught exception as the source frame plus
/// `util.inspect(err)` -- the stack, then any extra own properties
/// (`code`, `permission`, `syscall`, ...). oam's one-line diagnostic dropped
/// the stack entirely: unusable in production, and it hides the `^Error:`
/// line every Node test greps stderr for. The inspect half runs in JS
/// (`__oamFormatFatal`, js/bootstrap.js) so the formatting is the same
/// util.inspect userland sees.
fn fatal_report(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    exception: v8::Local<'_, v8::Value>,
    site: ThrowSite,
    fallback: &str,
) -> String {
    note_fatal_thrown(tc, exception, false);
    // An ESM top-level throw arrives as a rejected evaluation promise, with
    // no live Message on the scope -- rebuild one from the exception so the
    // report still opens with Node's source frame (and, under
    // --trace-uncaught, the stack V8 captured with an Error).
    let ThrowSite {
        mut frame,
        mut thrown_at,
    } = site;
    if frame.is_none() || (thrown_at.is_none() && tracing_uncaught(tc)) {
        let message = v8::Exception::create_message(tc, exception);
        frame = frame.or_else(|| source_frame(tc, message));
        thrown_at = thrown_at.or_else(|| self::thrown_at(tc, message));
    }
    let body = (|| {
        let f = global_function(tc, "__oamFormatFatal")?;
        let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
        let out = f.call(tc, recv, &[exception])?;
        Some(out.to_rust_string_lossy(tc))
    })();
    // The formatter itself throwing would leave a pending exception that
    // poisons every later JS call on this scope.
    if tc.has_caught() {
        tc.reset();
    }
    let body = body.unwrap_or_else(|| fallback.to_string());
    // A value that is not a native Error: node prints the source frame
    // itself, opened by an empty line and with the value right under the
    // caret, and a primitive as String() renders it (a Symbol, which has
    // no string conversion, as nothing). An object is still inspected.
    // Measured on node v22.22.2; conformance case 473.
    // The primitive's String() holds with no source frame too (an ES module
    // entry's, a queueMicrotask callback's: docs/node-divergences.md #54),
    // where node prints it under a frame of its own.
    let body = if exception.is_object() {
        body
    } else if exception.is_symbol() {
        String::new()
    } else {
        exception
            .to_string(tc)
            .map(|s| s.to_rust_string_lossy(tc))
            .unwrap_or(body)
    };
    let frame = match frame {
        Some(frame) if !exception.is_native_error() => {
            let frame = frame.strip_suffix('\n').unwrap_or(&frame);
            Some(format!("\n{frame}"))
        }
        frame => frame,
    };
    // node's two closing notes (src/node_errors.cc ReportFatalException):
    // under --trace-uncaught the throw's captured stack; otherwise, for a
    // thrown primitive -- which carries no stack of its own -- the hint
    // naming that flag, with the program as node names it,
    // basename(argv0) without `.exe`. An object (an Error, or a plain
    // object without a stack) gets no hint. Measured on node v22.22.2.
    let body = match thrown_at {
        Some(frames) => format!("{body}\nThrown at:\n{frames}"),
        None if !tracing_uncaught(tc) && !exception.is_object() => {
            let program = program_name();
            format!(
                "{body}\n(Use `{program} --trace-uncaught ...` to show where the exception was thrown)"
            )
        }
        None => body,
    };
    // Node closes a fatal report with its runtime banner ("Node.js vX.Y.Z").
    // oam prints its OWN -- same structural role, and claiming to be Node
    // here would be a lie about which runtime produced the crash.
    format!(
        "{}{}

oam v{}
",
        frame.unwrap_or_default(),
        body,
        env!("CARGO_PKG_VERSION")
    )
}

/// The program name node's `--trace-uncaught` hint shows: the process's own
/// `argv[0]`, as node takes `env->argv()[0]`, through [`program_basename`]
/// (`oam`, or a compiled binary's own name). Read from the OS, not from
/// `process.argv0`: the report runs no user code (a getter on `process`
/// could otherwise print, or never return, in the middle of it), and a
/// spawn's `argv0` override is what node shows.
fn program_name() -> String {
    let argv0 = std::env::args_os()
        .next()
        .map(|arg| arg.to_string_lossy().into_owned())
        .unwrap_or_default();
    program_basename(&argv0)
}

/// Pure half of [`program_name`]: node's `fs::Basename(argv0, ".exe")`,
/// splitting on both separators on Windows as path.basename does there.
///
/// Measured on node v22.22.2 on Windows: the suffix is dropped whatever its
/// case (`b.Exe` is `b`) but not when it is the whole name (`.exe` stays),
/// an empty basename stays empty (`dir/` names nothing), and only an empty
/// argv0 falls back -- to `node` there, `oam` here. The suffix compare is
/// exact elsewhere (inferred, not measured off Windows).
fn program_basename(argv0: &str) -> String {
    if argv0.is_empty() {
        return "oam".to_string();
    }
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let base = argv0.rsplit(separators).next().unwrap_or("");
    const SUFFIX: &str = ".exe";
    let stem_len = base.len().saturating_sub(SUFFIX.len());
    let has_suffix = base.len() > SUFFIX.len()
        && base.is_char_boundary(stem_len)
        && if cfg!(windows) {
            base[stem_len..].eq_ignore_ascii_case(SUFFIX)
        } else {
            &base[stem_len..] == SUFFIX
        };
    if has_suffix {
        base[..stem_len].to_string()
    } else {
        base.to_string()
    }
}

/// `util.inspect(value)` via the JS side. ToString is wrong for a rejection
/// reason -- it throws on a Symbol and runs user `Symbol.toPrimitive` -- and
/// inspect is what Node renders these with anyway.
fn inspect_value(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    value: v8::Local<'_, v8::Value>,
) -> Option<String> {
    let f = global_function(tc, "__oamFormatFatal")?;
    let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
    let out = f.call(tc, recv, &[value]);
    if tc.has_caught() {
        tc.reset();
    }
    Some(out?.to_rust_string_lossy(tc))
}

/// A callback threw directly (timer/op settle). Offer it to a process
/// 'uncaughtException' listener; None = handled (continue), Some = fatal.
pub(crate) fn handle_uncaught_throw(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    context: &str,
) -> Option<Vec<Diagnostic>> {
    // The scope has a PENDING exception — V8 won't run JS in that state, so
    // capture the value + message, RESET, then try the listener.
    let Some(exception) = tc.exception() else {
        return Some(vec![catch_to_diagnostic(tc, context)]);
    };
    let value = v8::Global::new(tc, exception);
    let message = crate::exception_to_error(tc, context).to_string();
    let site = throw_site(tc, tc.message());
    tc.reset();

    let local = v8::Local::new(tc, &value);
    // A handler that threw replaces what gets reported (Node reports the
    // secondary exception, not the original).
    let (local, site, message) = match dispatch_uncaught(tc, local) {
        Uncaught::Handled => return None,
        Uncaught::Fatal => (local, site, message),
        Uncaught::HandlerThrew {
            value,
            site,
            message,
        } => (v8::Local::new(tc, &value), site, message),
    };
    Some(vec![Diagnostic::new(
        FATAL_CODE,
        Severity::Error,
        Origin::Runtime,
        fatal_report(tc, local, site, &message),
    )])
}

/// Emit process `'exit'` once (`process._exiting` is the guard shared with
/// `process.exit()`), with `process.exitCode` or 0.
///
/// `natural`: the loop drained, or a top-level await never settled -- node's
/// `EmitProcessExit`. A listener's throw is an uncaught exception like any
/// other: offered to the 'uncaughtException' listeners, reported when
/// nothing takes it, and the code is the `process.exitCode` already set or
/// else 1 (7 when a listener of the ladder threw). Either way the emit ends
/// there -- later listeners, and the promise jobs the listeners queued, do
/// not run. Without a throw node drains those promise jobs, and a throw from
/// one of them goes the same way (#399 items 1 and 7), as does a promise
/// they reject and leave unhandled. The tick queue takes nothing once the
/// process is exiting, so there are no ticks to run.
///
/// Not natural: past a fatal exception, where node's `_fatalException`
/// emits `'exit'` inside a try/catch that drops a listener's throw -- the
/// original report stays the only one (#399 item 9) -- and runs nothing
/// after it.
///
/// A report raised here goes straight to stderr: node prints it at this
/// point of the exit.
pub(crate) fn emit_exit_event(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    natural: bool,
) {
    // A function expression compiled and called, so the locals stay function
    // scoped (a top-level `var` would land on globalThis) and the call's
    // exception is ours to read.
    const EMIT: &str = "(function () { \
        var p = globalThis.__oamProcessRef || globalThis.process; \
        if (!p || p._exiting) return; \
        p._exiting = true; \
        p.emit('exit', typeof p.exitCode === 'number' ? p.exitCode : 0); \
      })";
    let Some(emit) = compile_host_function(tc, "<process-exit>", EMIT) else {
        tc.reset();
        return;
    };
    let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
    if emit.call(tc, recv, &[]).is_some() {
        if natural {
            host_checkpoint(tc);
            if let Some(failures) = drain_uncaught(tc) {
                report_at_exit(tc, &failures);
                return;
            }
            // node's rejection processing runs after the listeners too: a
            // promise they reject and leave unhandled is fatal.
            if let Some(failures) = unhandled_rejection_failures(tc) {
                report_at_exit(tc, &failures);
            }
        }
        return;
    }
    if !natural {
        tc.reset();
        return;
    }
    let Some(exception) = tc.exception() else {
        tc.reset();
        return;
    };
    let value = v8::Global::new(tc, exception);
    let message = crate::exception_to_error(tc, "'exit' listener").to_string();
    let site = throw_site(tc, tc.message());
    tc.reset();
    let local = v8::Local::new(tc, &value);
    let (local, site, message) = match dispatch_uncaught(tc, local) {
        Uncaught::Handled => return,
        Uncaught::Fatal => (local, site, message),
        Uncaught::HandlerThrew {
            value,
            site,
            message,
        } => (v8::Local::new(tc, &value), site, message),
    };
    let report = Diagnostic::new(
        FATAL_CODE,
        Severity::Error,
        Origin::Runtime,
        fatal_report(tc, local, site, &message),
    );
    report_at_exit(tc, &[report]);
}

/// Print fatal reports raised while exiting, and set the code node exits
/// with: 7 when a listener of the uncaught ladder threw
/// (kExceptionInFatalExceptionHandler), else `process.exitCode` when set,
/// else 1 -- node's `env->exit_code(kGenericUserError)`. Its
/// `_fatalException` does not force 1 once `process._exiting` is set.
fn report_at_exit(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    failures: &[Diagnostic],
) {
    // As the CLI renders them: a fatal report verbatim, anything else (an
    // unhandled rejection) as `error[CODE]: message`.
    for failure in failures {
        if failure.code == FATAL_CODE {
            eprint!("{}", failure.message);
        } else {
            eprintln!("error[{}]: {}", failure.code, failure.message);
        }
    }
    const CODE: &str = "(function () { \
        var p = globalThis.__oamProcessRef || globalThis.process; \
        if (!p) return; \
        if (p.__oamFatalCode === 7) p.exitCode = 7; \
        else if (p.exitCode == null) p.exitCode = 1; \
      })";
    if let Some(set_code) = compile_host_function(tc, "<exit-code>", CODE) {
        let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
        let _ = set_code.call(tc, recv, &[]);
    }
    tc.reset();
}

/// Compile `source` (a parenthesized function expression) as a classic
/// script and return the function it evaluates to.
fn compile_host_function<'s>(
    tc: &mut v8::PinnedRef<'s, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    name: &str,
    source: &str,
) -> Option<v8::Local<'s, v8::Function>> {
    let source = v8::String::new(tc, source)?;
    let name: v8::Local<v8::Value> = v8::String::new(tc, name)?.into();
    let origin = v8::ScriptOrigin::new(tc, name, 0, 0, false, 0, None, false, false, false, None);
    let script = v8::Script::compile(tc, source, Some(&origin))?;
    let value = script.run(tc)?;
    v8::Local::<v8::Function>::try_from(value).ok()
}

/// Take any uncaught-exception reports (from the message listener, i.e.
/// exceptions swallowed by the microtask checkpoint) and either deliver
/// them to an 'uncaughtException' listener or fail the run.
pub(crate) fn drain_uncaught(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Option<Vec<Diagnostic>> {
    lift_fatal_termination(tc);
    let mut fatal = Vec::new();
    // Loop: a listener may queue microtasks/ticks (flushed below under the
    // explicit policy) whose throws land NEW ledger entries; quiesce before
    // returning. Terminates because each pass drains the ledger and only
    // fresh throws refill it.
    loop {
        let captured: Vec<UncaughtEntry> = tc
            .get_slot_mut::<UncaughtLedger>()
            .map(|ledger| std::mem::take(&mut ledger.entries))
            .unwrap_or_default();
        if captured.is_empty() {
            break;
        }
        for entry in captured {
            let UncaughtEntry {
                value,
                text,
                fatal: already,
                site,
            } = entry;
            // A later entry than a fatal one is not reached: node exited.
            if !fatal.is_empty() {
                break;
            }
            let local = v8::Local::new(tc, &value);
            let outcome = match already {
                // The wrapper ran the ladder already; running it again would
                // fire 'uncaughtExceptionMonitor' twice.
                Some(FatalThrow::NoConsumer) => Uncaught::Fatal,
                Some(FatalThrow::ListenerThrew) => Uncaught::HandlerThrew {
                    value: value.clone(),
                    site: site.clone(),
                    message: format!("Uncaught {text}"),
                },
                None => dispatch_uncaught(tc, local),
            };
            let (local, site, message) = match outcome {
                Uncaught::Handled => continue,
                // No stored frame: for a microtask-thrown error V8 has no
                // throw-site Message at all (probe-verified -- file
                // "undefined", line 0, for a stack-stripped throw; node
                // prints `<anonymous_script>:0` the same way). The report's
                // create_message fallback derives the position from the
                // error's own stack, which is exactly node's derivation.
                // The --trace-uncaught stack is the one V8 captured with
                // this throw's Message, kept on the entry.
                Uncaught::Fatal => (
                    local,
                    ThrowSite {
                        frame: None,
                        thrown_at: site.thrown_at,
                    },
                    format!("Uncaught (in microtask) {text}"),
                ),
                Uncaught::HandlerThrew {
                    value,
                    site,
                    message,
                } => (v8::Local::new(tc, &value), site, message),
            };
            fatal.push(Diagnostic::new(
                FATAL_CODE,
                Severity::Error,
                Origin::Runtime,
                fatal_report(tc, local, site, &message),
            ));
        }
        // A fatal throw ends the run here: node exits at it, and nothing
        // queued since -- a tick, a promise job -- runs (#345 review).
        if !fatal.is_empty() {
            break;
        }
        // Flush what the listeners queued -- explicit policy means nothing
        // else will until the next macrotask boundary. A fatal tick throw
        // from that flush fails the run: merge its report and stop quiescing.
        if let Some(failure) = run_ticks_and_microtasks(tc) {
            fatal.extend(failure);
            break;
        }
    }
    if fatal.is_empty() { None } else { Some(fatal) }
}

/// Lexically collapse '.' and '..'. Input should already be absolute.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether `path` names a virtual module -- a `node:` builtin or an `oam:`
/// runtime module -- rather than a file. The one spelling of that test.
pub(crate) fn is_virtual_module(path: &Path) -> bool {
    path.to_str().is_some_and(is_virtual_specifier)
}

/// [`is_virtual_module`] for a path already in hand as text.
fn is_virtual_specifier(text: &str) -> bool {
    text.starts_with("node:") || text.starts_with("oam:")
}

/// The canonical identity of a module file: one key regardless of how the path
/// was spelled. `std::fs::canonicalize` resolves symlinks, Windows 8.3 short
/// names (`RUNNER~1`), and drive/case aliases — the SAME resolution the loader
/// applies to imported paths (oam_loader `finalize_resolved`). This alignment
/// is load-bearing: the entry file is spelled as the CLI argument (which may be
/// a short-name temp path), while a cyclic re-import of that same file arrives
/// through the resolver as its canonical long-name path. If the two produced
/// different keys the module would be instantiated twice, breaking ESM cycle
/// linkage (a TDZ "cannot access X before initialization"). Virtual builtins
/// (`node:` / `oam:`) are not files — pass them through untouched. Canonicalize
/// failures (file removed mid-run, races) fall back to the lexical form so a
/// transient error never aborts the run.
///
/// On Windows the path is first resolved as node's loader resolves it
/// (`oam_core::FsPath`: lexically against the cwd, `\\?\`-prefixed), so
/// `app.js.` is the file named `app.js.` -- missing, keyed by that name and
/// failing its read -- not `app.js`, which `std::path::absolute`
/// (GetFullPathNameW) would make of it.
pub(crate) fn module_key(path: &Path) -> std::io::Result<PathBuf> {
    if is_virtual_module(path) {
        return Ok(path.to_path_buf());
    }
    let resolver = oam_loader::default_resolver();
    #[cfg(windows)]
    if let Some(given) = path.to_str().filter(|s| !s.is_empty()) {
        let os = oam_core::FsPath::new(given.to_string());
        return match resolver.canonicalize(std::path::Path::new(os.os())) {
            Some(real) => Ok(real),
            None => Ok(PathBuf::from(os.shown().into_owned())),
        };
    }
    let absolute = std::path::absolute(path)?;
    match resolver.canonicalize(&absolute) {
        Some(real) => Ok(real),
        None => Ok(normalize_lexically(&absolute)),
    }
}

fn rt_diag(code: &str, message: impl Into<String>) -> Vec<Diagnostic> {
    vec![Diagnostic::new(
        code,
        Severity::Error,
        Origin::Runtime,
        message,
    )]
}

/// OAM-TEST* failures from the test-runner bridge. Same shape as
/// [`rt_diag`], but the origin must match the code's namespace (`test`, not
/// `runtime`) -- agents route on `origin`.
fn test_diag(code: &str, message: impl Into<String>) -> Vec<Diagnostic> {
    vec![Diagnostic::new(
        code,
        Severity::Error,
        Origin::Test,
        message,
    )]
}

impl JsRuntime {
    /// Clear the dynamic-import host slot. Called by every JS-running entry
    /// point that has no host of its own (execute_script, repl_eval, tick,
    /// run_registered_tests). See the `ActiveHost` SAFETY note for why.
    pub(crate) fn clear_active_host(&mut self) {
        self.isolate.set_slot(ActiveHost(None));
    }

    /// Park the host pointer for the import() ops, so `import()`
    /// works from BOTH entry paths (ESM and CJS -- a CJS entry that awaits
    /// an `import()` is ordinary code, not an error). Call right after
    /// `reset_run_slots`, which clears the slot.
    ///
    /// SAFETY: `host` outlives the whole `execute_*` call, and the ops only
    /// read the slot while JS runs inside it; the caller clears the slot
    /// when that call returns (`clear_active_host`), and reset_run_slots /
    /// tick() / repl_eval() clear it again at their head, so no later turn
    /// can read a stale pointer.
    pub(crate) fn park_active_host(&mut self, host: &dyn ModuleHost) {
        // SAFETY: a lifetime-only transmute of a fat pointer -- only the erased
        // lifetime changes, the (data, vtable) halves keep identical layout, so
        // it is sound. The `'static` is never observed: per this fn's SAFETY
        // contract above, the slot is cleared to None before any later JS turn,
        // so no deref of this pointer outlives `host`.
        let host_ptr: *const (dyn ModuleHost + 'static) =
            unsafe { std::mem::transmute(host as *const dyn ModuleHost) };
        self.isolate.set_slot(ActiveHost(Some(host_ptr)));
    }

    /// Reset all per-run isolate slots. Shared by the ESM and CJS entry
    /// paths.
    pub(crate) fn reset_run_slots(&mut self) -> Result<(), Vec<Diagnostic>> {
        // Clear any host pointer parked by a prior execute_module on this same
        // JsRuntime. execute_cjs and execute_worker both call reset_run_slots
        // before running JS, so this single clear covers both -- a dynamic
        // import from CJS/worker code rejects cleanly instead of dereffing a
        // stale ptr. execute_module re-parks Some(ptr) right after this returns.
        self.isolate.set_slot(ActiveHost(None));
        self.isolate.set_slot(ModuleMap {
            generation: next_module_map_generation(),
            ..ModuleMap::default()
        });
        self.isolate.set_slot(RejectionLedger::default());
        self.isolate.set_slot(UncaughtLedger::default());
        self.isolate.set_slot(FatalThrown::default());
        self.isolate.set_slot(crate::timers::TimerQueue::default());
        self.isolate.set_slot(crate::cjs::CjsCache::default());
        self.isolate
            .set_slot(crate::crypto_ops::CryptoState::default());
        // Fresh CoreRuntime per run, built lazily on the first core-runtime
        // op (the core_runtime! macros / direct readers call
        // ensure_core_runtime_in_scope). Drop any previous run's: that
        // cancels any ops a previous execute_module left in flight;
        // PendingOps resolvers from that run die with it. The platform
        // tasks' waker still holds the dropped runtime's LoopWaker: a send
        // on its closed channel is ignored, and the new runtime's
        // attach_loop_waker replaces it. Until then a V8 task posted wakes
        // nobody, which is fine -- no op channel can carry work, the loop
        // polls run_platform_tasks each turn and sleeps to its next
        // deadline meanwhile.
        self.isolate.remove_slot::<oam_core::CoreRuntime>();
        self.isolate.set_slot(crate::ops::PendingOps::default());
        Ok(())
    }

    /// Load, instantiate, and evaluate the ES module graph rooted at `entry`.
    pub fn execute_module(
        &mut self,
        entry: &Path,
        host: &dyn ModuleHost,
    ) -> Result<(), Vec<Diagnostic>> {
        let result = self.execute_module_parked(entry, host);
        // `host` is only borrowed for this call: the pointer the run parked
        // must not outlive it, on any return path (see `ActiveHost`).
        self.clear_active_host();
        result
    }

    /// The body of [`Self::execute_module`], which parks `host` for the
    /// import() ops; the wrapper clears the slot once this returns.
    fn execute_module_parked(
        &mut self,
        entry: &Path,
        host: &dyn ModuleHost,
    ) -> Result<(), Vec<Diagnostic>> {
        let entry = module_key(entry).map_err(|e| {
            rt_diag(
                "OAM-RT0002",
                format!("bad entry path {}: {e}", entry.display()),
            )
        })?;
        self.reset_run_slots()?;

        self.park_active_host(host);

        // --inspect-brk: cloned out so it owns its ref independently of the
        // upcoming &mut self.isolate borrow.
        let wait = self
            .inspector
            .as_ref()
            .filter(|state| state.break_on_start())
            .map(|state| state.shared());

        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        v8::tc_scope!(let tc, scope);

        // Block until the debugger attaches, BEFORE any code runs, so the
        // client can set breakpoints (including in dependencies, whose bodies
        // run eagerly during graph load below).
        if let Some(shared) = &wait {
            shared.wait_for_attach();
        }

        tc.set_slot(CjsBodyThrew(None));
        if let Err(diags) = load_module_graph(tc, host, entry.clone(), false) {
            // Modules compiled before the failure still have unbound scripts;
            // cache them so the corrected run skips their compile.
            store_pending_code_cache(tc);
            // A CommonJS module of the graph threw from its body. node runs
            // it while the graph evaluates, so the throw rejects the entry's
            // evaluation and goes the way of the entry's own throw (#437):
            // the uncaught ladder, then node's fatal report. oam ran it
            // while the graph loaded, before any ES module of it evaluated
            // (docs/node-divergences.md #52), so none of them runs here --
            // node runs those ahead of it in evaluation order. A link or
            // syntax error stays the load failure it is, here or anywhere
            // else in the graph.
            let threw = tc
                .get_slot_mut::<CjsBodyThrew>()
                .and_then(|threw| threw.0.take())
                .filter(|(_, diagnostic)| diags.len() == 1 && diags[0] == *diagnostic);
            if let Some((value, _)) = threw {
                // The load's TryCatch still holds what it caught.
                tc.reset();
                // node links the whole graph before it evaluates any of
                // it, so a module of it that does not load, compile or
                // link is the failure, and the CommonJS body never runs
                // there. The check runs no further CommonJS body. The
                // failure, not the throw, is then what the run ended of (a
                // Worker's parent is handed it), so the throw's notes are
                // set aside while the check runs.
                let noted = tc
                    .get_slot_mut::<FatalThrown>()
                    .and_then(|noted| noted.0.take());
                let caught = tc
                    .get_slot_mut::<CaughtDuringLoad>()
                    .and_then(|caught| caught.0.take());
                if let Err(diags) = check_entry_graph(tc, host, &entry) {
                    store_pending_code_cache(tc);
                    return Err(diags);
                }
                tc.set_slot(FatalThrown(noted));
                tc.set_slot(CaughtDuringLoad(caught));
                let exception = v8::Local::new(tc, &value);
                let esm_in_node = node_runs_as_esm(tc, host, &entry);
                return entry_threw(tc, &entry, exception, esm_in_node);
            }
            return Err(diags);
        }

        let module = {
            let map = tc.get_slot::<ModuleMap>().expect("module map installed");
            let global = map.by_path.get(&entry).expect("entry preloaded").clone();
            v8::Local::new(tc, &global)
        };

        if module.instantiate_module(tc, resolve_module_callback) != Some(true) {
            let diag = catch_to_diagnostic(tc, &entry.to_string_lossy());
            store_pending_code_cache(tc);
            return Err(vec![diag]);
        }
        let esm_in_node = node_runs_as_esm(tc, host, &entry);
        if esm_in_node {
            // node v26 loads and links the entry's whole graph synchronously,
            // inside the import() its bootstrap makes, and evaluates it in a
            // promise job after that: so what the load queued -- a builtin's
            // warning, punycode's DEP0040 or sys's DEP0025, goes out through
            // process.nextTick -- runs at the tick point the bootstrap
            // reaches first, before any module body has run and could listen
            // for it (measured on v26.13.1; v22 linked in promise jobs and
            // ran those ticks after the bodies).
            if let Some(failure) = run_ticks_and_microtasks(tc) {
                return Err(failure);
            }
            if let Some(failure) = drain_uncaught(tc) {
                return Err(failure);
            }
        }
        // Arm break-on-start only NOW — graph load just ran any CJS
        // dependency bodies; arming earlier would land the pause inside
        // node_modules instead of the entry's first line.
        if let Some(shared) = &wait {
            shared.arm_break();
        }
        // Bytecode is produced right after evaluate, on both arms -- see
        // store_pending_code_cache. On the throw arm the diagnostic is built
        // first so the TryCatch is read before any further V8 call.
        let Some(value) = module.evaluate(tc) else {
            let diag = catch_to_diagnostic(tc, &entry.to_string_lossy());
            store_pending_code_cache(tc);
            return Err(vec![diag]);
        };
        store_pending_code_cache(tc);
        let promise = v8::Local::<v8::Promise>::try_from(value)
            .map_err(|_| rt_diag("OAM-RT0001", "module evaluation did not return a promise"))?;
        if esm_in_node {
            // node evaluates an ES module inside a microtask drain (its
            // loader's promise job), so the promise jobs the module's top
            // level queued -- and a top-level await they settle -- run
            // before the tick queue is reached: `process.nextTick` there
            // runs after them, not ahead (#345). A bare checkpoint first,
            // then the tick point.
            host_checkpoint(tc);
            // A promise job in that drain that threw: fatal, it ends the run
            // before any tick, as node exits at it; handled, it is delivered
            // before the ticks.
            if let Some(failure) = drain_uncaught(tc) {
                return Err(failure);
            }
        }
        // An entry node would run as CommonJS (a typeless file with no
        // module syntax) keeps CommonJS's order: its ticks first, at the tick
        // point below, and a synchronous throw reported at once, with
        // nothing queued run.

        // The entry's own throw -- at its top level, or after a top-level
        // await the drain settled -- is reported from inside node's drain,
        // so no tick runs before the uncaughtException ladder does.
        if promise.state() != v8::PromiseState::Rejected {
            park_entry_evaluation(tc, Some(promise));
            let ran = (|| {
                if let Some(failure) = run_ticks_and_microtasks(tc) {
                    return Err(failure);
                }
                if let Some(failure) = drain_uncaught(tc) {
                    return Err(failure);
                }
                pump_event_loop(tc, Some(promise), true)
            })();
            park_entry_evaluation(tc, None);
            ran?;
        }

        match promise.state() {
            v8::PromiseState::Fulfilled => match unhandled_rejection_failures(tc) {
                Some(failures) => Err(failures),
                None => Ok(()),
            },
            v8::PromiseState::Rejected => {
                // A synchronous top-level throw (V8 rejects the module's
                // evaluation promise) carries the thrown VALUE in result().
                // Offer it to a process 'uncaughtException' listener before
                // failing (Node parity). mark_as_handled first so V8 does not
                // ALSO route this promise to the unhandled-rejection ledger.
                promise.mark_as_handled();
                let exception = promise.result(tc);
                entry_threw(tc, &entry, exception, esm_in_node)
            }
            v8::PromiseState::Pending => Err(rt_diag(
                "OAM-RT0003",
                "top-level await never settled: no pending timers remain (deadlocked await)",
            )),
        }
    }
}

/// The ES module graph rooted at `entry` threw `exception` -- the entry's
/// evaluation rejected, or a CommonJS module of the graph threw from its
/// body while it loaded (#437). `esm_in_node`: node runs the entry as an ES
/// module ([`node_runs_as_esm`]).
fn entry_threw(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    entry: &Path,
    exception: v8::Local<'_, v8::Value>,
    esm_in_node: bool,
) -> Result<(), Vec<Diagnostic>> {
    // The full ladder, same as the CJS path: monitor -> capture callback ->
    // listeners. A bare emit here skipped uncaughtExceptionMonitor entirely
    // and mis-reported a throwing handler. node's origin for an ES module's
    // is 'unhandledRejection': its loader sees the evaluation's rejection --
    // except with a capture callback set, when that loader calls
    // `process._fatalException(err)` with no fromPromise, so the monitor
    // sees 'uncaughtException' (node v22.22.2,
    // lib/internal/modules/run_main.js asyncRunEntryPointWithESMLoader;
    // conformance case 574).
    let captured = esm_in_node && capture_callback_set(tc);
    let origin = if esm_in_node && !captured {
        "unhandledRejection"
    } else {
        "uncaughtException"
    };
    let mut exception = exception;
    let mut outcome = dispatch_uncaught_from(tc, exception, origin);
    if captured && let Uncaught::HandlerThrew { value, .. } = &outcome {
        // node's loader makes that `_fatalException` call inside an async
        // function, so what the ladder throws (the capture callback, or the
        // monitor) rejects that function's promise: the ticks run, then
        // node's rejection pass offers the throw to 'unhandledRejection'
        // and, unhandled, to the ladder again, origin 'unhandledRejection'
        // -- with the callback still set, the callback once more. Its exit
        // 7 stands only if that throws as well.
        let value = value.clone();
        clear_fatal_code(tc);
        host_checkpoint(tc);
        if let Some(failure) = drain_uncaught(tc) {
            return Err(failure);
        }
        if let Some(failure) = run_ticks_and_microtasks(tc) {
            return Err(failure);
        }
        if let Some(failure) = drain_uncaught(tc) {
            return Err(failure);
        }
        exception = v8::Local::new(tc, &value);
        let promise = v8::PromiseResolver::new(tc).map(|resolver| {
            let promise = resolver.get_promise(tc);
            promise.mark_as_handled();
            resolver.reject(tc, exception);
            promise
        });
        let reported = match promise {
            Some(promise) => {
                emit_process_event(tc, "unhandledRejection", &[exception, promise.into()])
            }
            None => false,
        };
        outcome = if reported {
            Uncaught::Handled
        } else {
            dispatch_uncaught_from(tc, exception, "unhandledRejection")
        };
    }
    let (exception, site) = match outcome {
        Uncaught::Handled => {
            // A listener suppressed the fatal exit: continue like a clean
            // run -- drain ticks + microtasks the handler queued (delivering
            // any fresh throws), pump any pending timers/ops, then report
            // unhandled rejections. For an ES module the handler's promise
            // jobs first: in node it runs inside the drain, ahead of the
            // ticks.
            if esm_in_node {
                host_checkpoint(tc);
                if let Some(failure) = drain_uncaught(tc) {
                    return Err(failure);
                }
            }
            if let Some(failure) = run_ticks_and_microtasks(tc) {
                return Err(failure);
            }
            if let Some(failure) = drain_uncaught(tc) {
                return Err(failure);
            }
            pump_event_loop(tc, None, true)?;
            return match unhandled_rejection_failures(tc) {
                Some(failures) => Err(failures),
                None => Ok(()),
            };
        }
        Uncaught::Fatal => (exception, ThrowSite::default()),
        Uncaught::HandlerThrew { value, site, .. } => (v8::Local::new(tc, &value), site),
    };
    let text = exception
        .to_string(tc)
        .map(|s| s.to_rust_string_lossy(tc))
        .unwrap_or_else(|| "unknown exception".to_string());
    let fallback = format!("{}: Uncaught {text}", entry.display());
    Err(rt_diag(
        FATAL_CODE,
        fatal_report(tc, exception, site, &fallback),
    ))
}

/// Node exits 7 when the uncaughtException handler itself throws
/// (kExceptionInFatalExceptionHandler). Stamp the sub-code for the CLI's
/// fatal path; 'exit' handlers can still mutate it after. On both objects,
/// as [`clear_fatal_code`] deletes it from both: the exit-code hook reads
/// the internal reference, the CLI's sub-code read (oam_cli main.rs) reads
/// `globalThis.process`, and a program that replaced `globalThis.process`
/// makes them two objects.
fn stamp_fatal_code(tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>) {
    let _ = (|| {
        let context = tc.get_current_context();
        let global = context.global(tc);
        let key = v8::String::new(tc, "__oamFatalCode")?;
        let seven: v8::Local<v8::Value> = v8::Number::new(tc, 7.0).into();
        for name in ["__oamProcessRef", "process"] {
            let name = v8::String::new(tc, name)?;
            if let Some(value) = global.get(tc, name.into())
                && let Ok(process) = v8::Local::<v8::Object>::try_from(value)
            {
                process.set(tc, key.into(), seven);
            }
        }
        Some(())
    })();
}

/// Undo [`dispatch_uncaught_from`]'s exit-7 stamp: the throw it stood for
/// went on to be handled, or to a fatal report of its own.
fn clear_fatal_code(tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>) {
    const CLEAR: &str = "(function () { \
        var g = globalThis.process, p = globalThis.__oamProcessRef; \
        if (g) delete g.__oamFatalCode; \
        if (p) delete p.__oamFatalCode; \
      })";
    if let Some(clear) = compile_host_function(tc, "<fatal-code>", CLEAR) {
        let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
        let _ = clear.call(tc, recv, &[]);
    }
    if tc.has_caught() {
        tc.reset();
    }
}

/// `process.hasUncaughtExceptionCaptureCallback()`, false when it cannot be
/// asked (early boot, stripped globals) or throws.
fn capture_callback_set(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> bool {
    const ASK: &str = "(function () { \
        var p = globalThis.__oamProcessRef || globalThis.process; \
        return !!(p && typeof p.hasUncaughtExceptionCaptureCallback === 'function' \
          && p.hasUncaughtExceptionCaptureCallback()); \
      })";
    let set = compile_host_function(tc, "<capture-callback>", ASK).and_then(|ask| {
        let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
        ask.call(tc, recv, &[])
    });
    let set = set.is_some_and(|value| value.is_true());
    if tc.has_caught() {
        tc.reset();
    }
    set
}

/// The modules a link check ([`check_entry_graph`]) links, by path and by
/// identity hash, for [`resolve_module_callback`] while it runs. Empty
/// otherwise.
#[derive(Default)]
struct LinkCheck {
    modules: HashMap<PathBuf, v8::Global<v8::Module>>,
    paths_by_hash: HashMap<NonZeroI32, Vec<PathBuf>>,
}

/// Check the rest of the ES module graph rooted at `entry`, whose load
/// stopped at a CommonJS body's throw (#437): Err with the failure when a
/// module of it does not load, compile or link, as node -- which loads and
/// links the whole graph before it evaluates any of it -- reports that
/// failure instead of the throw.
///
/// The load goes on from where it stopped but runs no CommonJS body: node
/// never runs one after the throw, and oam's facade over a module's exports
/// needs its body run (docs/node-divergences.md #52). So the link is made
/// over copies -- the graph's own modules stay unlinked, as they are when
/// its load fails -- in which each CommonJS module not run (the one that
/// threw among them) is a stand-in exporting exactly the names asked of it:
/// by its importers, or of a module that re-exports it through `export *`
/// and provides the name no other way ([`provider_of`]). A module that took
/// no part in the failed load (it has no imports, or is linked already) is
/// linked as itself.
fn check_entry_graph(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    host: &dyn ModuleHost,
    entry: &Path,
) -> Result<(), Vec<Diagnostic>> {
    let mut unrun = HashSet::new();
    load_module_graph_with(tc, host, entry.to_path_buf(), false, Some(&mut unrun))?;

    // The graph's compiled modules, from the entry over the recorded edges.
    // A path not in the map is a CommonJS module not run.
    let mut graph: Vec<(PathBuf, v8::Global<v8::Module>)> = Vec::new();
    let mut seen = HashSet::from([entry.to_path_buf()]);
    let mut queue = VecDeque::from([entry.to_path_buf()]);
    while let Some(path) = queue.pop_front() {
        let global = tc
            .get_slot::<ModuleMap>()
            .and_then(|map| map.by_path.get(&path).cloned());
        let Some(global) = global else {
            continue;
        };
        let module = v8::Local::new(tc, &global);
        if module.get_status() == v8::ModuleStatus::Uninstantiated {
            for (_, resolved) in recorded_imports(tc, &path, module) {
                if seen.insert(resolved.clone()) {
                    queue.push_back(resolved);
                }
            }
        }
        graph.push((path, global));
    }

    // What each module of the graph exports itself and re-exports through
    // `export *`, and the names its imports ask of which module.
    let mut check = LinkCheck::default();
    let mut exports: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut stars: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let mut asks: Vec<(PathBuf, String)> = Vec::new();
    for (path, global) in graph {
        let module = v8::Local::new(tc, &global);
        let copied = module.get_status() == v8::ModuleStatus::Uninstantiated
            && module.get_module_requests().length() > 0;
        let global = if copied {
            let code = host.load(&path)?;
            let recorded = recorded_imports(tc, &path, module);
            let resolved = |specifier: &str| {
                recorded
                    .iter()
                    .find(|(s, _)| s == specifier)
                    .map(|(_, resolved)| resolved.clone())
            };
            if let Some(links) = oam_loader::module_links(&code) {
                for (specifier, names) in links.requested {
                    if let Some(target) = resolved(&specifier) {
                        asks.extend(names.into_iter().map(|name| (target.clone(), name)));
                    }
                }
                let reexported = links.stars.iter().filter_map(|s| resolved(s)).collect();
                stars.insert(path.clone(), reexported);
                exports.insert(path.clone(), links.exports.into_iter().collect());
            }
            compile_check_module(tc, &path, &code)?
        } else {
            exports.insert(path.clone(), namespace_names(tc, module));
            global
        };
        insert_check_module(tc, &mut check, path, global);
    }

    // Each name asked goes to the stand-in that provides it: the module
    // asked, or one that module re-exports through `export *` (#437) --
    // unless a module that ran, or an ES module, provides it there, as a
    // stand-in that provided it as well would make it ambiguous.
    let mut asked: HashMap<PathBuf, Vec<String>> = unrun
        .iter()
        .map(|path| (path.clone(), Vec::new()))
        .collect();
    for (target, name) in asks {
        let mut visited = HashSet::new();
        let found = provider_of(&target, &name, &unrun, &exports, &stars, &mut visited);
        if let Provider::StandIn(path) = found
            && let Some(names) = asked.get_mut(&path)
        {
            names.push(name);
        }
    }
    for (path, mut names) in asked {
        names.sort();
        names.dedup();
        // `let x; export { x as "a", x as "b" };` -- string export names, so
        // any name a module may ask for is one.
        let code = if names.is_empty() {
            String::new()
        } else {
            let list: Vec<String> = names
                .into_iter()
                .map(|name| format!("x as {}", serde_json::Value::String(name)))
                .collect();
            format!("let x;\nexport {{ {} }};\n", list.join(", "))
        };
        let global = compile_check_module(tc, &path, &code)?;
        insert_check_module(tc, &mut check, path, global);
    }

    let Some(root) = check.modules.get(entry).cloned() else {
        return Ok(());
    };
    tc.set_slot(check);
    let root = v8::Local::new(tc, &root);
    let linked = root.instantiate_module(tc, resolve_module_callback);
    tc.set_slot(LinkCheck::default());
    if linked != Some(true) {
        return Err(vec![catch_to_diagnostic(tc, &entry.to_string_lossy())]);
    }
    Ok(())
}

/// Who provides an export name in a link check ([`provider_of`]).
enum Provider {
    /// A module the check has the exports of: one that ran, or an ES module.
    Module,
    /// The stand-in for this CommonJS module not run.
    StandIn(PathBuf),
    /// No module of the graph.
    None,
}

/// Which module provides the export `name` asked of `path` in a link
/// check, after the ECMAScript ResolveExport: the module's own export,
/// else the first of its `export *` re-exports that has it (never
/// `default`). A CommonJS module not run (`unrun`) provides every name asked
/// of it -- oam has no cjs-module-lexer to say which it would export
/// (docs/node-divergences.md #54). A module that provides it outranks a
/// stand-in, so the check gives no stand-in a name that would make the
/// export ambiguous. `visited` breaks `export *` cycles.
fn provider_of(
    path: &Path,
    name: &str,
    unrun: &HashSet<PathBuf>,
    exports: &HashMap<PathBuf, HashSet<String>>,
    stars: &HashMap<PathBuf, Vec<PathBuf>>,
    visited: &mut HashSet<PathBuf>,
) -> Provider {
    if unrun.contains(path) {
        return Provider::StandIn(path.to_path_buf());
    }
    if exports.get(path).is_some_and(|names| names.contains(name)) {
        return Provider::Module;
    }
    if name == "default" || !visited.insert(path.to_path_buf()) {
        return Provider::None;
    }
    let mut stand_in = None;
    for star in stars.get(path).into_iter().flatten() {
        match provider_of(star, name, unrun, exports, stars, visited) {
            Provider::Module => return Provider::Module,
            Provider::StandIn(path) => {
                stand_in.get_or_insert(path);
            }
            Provider::None => {}
        }
    }
    stand_in.map_or(Provider::None, Provider::StandIn)
}

/// The export names of `module`, which a link check links as itself: a
/// module already linked, or one with no imports -- linked here, which
/// cannot fail and runs nothing. Empty when they cannot be read.
fn namespace_names(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    module: v8::Local<'_, v8::Module>,
) -> HashSet<String> {
    fn no_imports<'s>(
        _context: v8::Local<'s, v8::Context>,
        _specifier: v8::Local<'s, v8::String>,
        _attributes: v8::Local<'s, v8::FixedArray>,
        _referrer: v8::Local<'s, v8::Module>,
    ) -> Option<v8::Local<'s, v8::Module>> {
        None
    }
    let mut names = HashSet::new();
    if module.get_status() == v8::ModuleStatus::Uninstantiated
        && module.get_module_requests().length() == 0
        && module.instantiate_module(tc, no_imports) != Some(true)
    {
        tc.reset();
        return names;
    }
    if !matches!(
        module.get_status(),
        v8::ModuleStatus::Instantiated | v8::ModuleStatus::Evaluating | v8::ModuleStatus::Evaluated
    ) {
        return names;
    }
    let Ok(namespace) = v8::Local::<v8::Object>::try_from(module.get_module_namespace()) else {
        return names;
    };
    // Every own key, read without a descriptor: a module linked here has
    // not evaluated, and its `let` and `const` bindings are in their TDZ.
    let args = v8::GetPropertyNamesArgs {
        mode: v8::KeyCollectionMode::OwnOnly,
        property_filter: v8::PropertyFilter::ALL_PROPERTIES | v8::PropertyFilter::SKIP_SYMBOLS,
        index_filter: v8::IndexFilter::IncludeIndices,
        key_conversion: v8::KeyConversionMode::ConvertToString,
    };
    if let Some(keys) = namespace.get_property_names(tc, args) {
        for i in 0..keys.length() {
            if let Some(key) = keys.get_index(tc, i) {
                names.insert(key.to_rust_string_lossy(tc));
            }
        }
    }
    if tc.has_caught() {
        tc.reset();
    }
    names
}

/// Compile `code` as the ES module at `path` for a link check, uncached and
/// out of the module map.
fn compile_check_module(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    path: &Path,
    code: &str,
) -> Result<v8::Global<v8::Module>, Vec<Diagnostic>> {
    let file = path.to_string_lossy().into_owned();
    let source_str = v8::String::new(tc, code).ok_or_else(|| {
        rt_diag(
            "OAM-RT0001",
            format!("{file}: source too long for V8 string"),
        )
    })?;
    let name: v8::Local<v8::Value> = v8::String::new(tc, &file)
        .ok_or_else(|| rt_diag("OAM-RT0001", format!("{file}: path too long for V8 string")))?
        .into();
    let origin = v8::ScriptOrigin::new(
        tc, name, 0, 0, false, 0, None, false, false, /* is_module */ true, None,
    );
    let mut source = v8::script_compiler::Source::new(source_str, Some(&origin));
    let Some(module) = v8::script_compiler::compile_module2(
        tc,
        &mut source,
        v8::script_compiler::CompileOptions::NoCompileOptions,
        v8::script_compiler::NoCacheReason::NoReason,
    ) else {
        return Err(vec![catch_to_diagnostic(tc, &file)]);
    };
    Ok(v8::Global::new(tc, module))
}

/// Add `global`, the link check's module for `path`, to `check`.
fn insert_check_module(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    check: &mut LinkCheck,
    path: PathBuf,
    global: v8::Global<v8::Module>,
) {
    let hash = v8::Local::new(tc, &global).get_identity_hash();
    check
        .paths_by_hash
        .entry(hash)
        .or_default()
        .push(path.clone());
    check.modules.insert(path, global);
}

impl JsRuntime {
    /// Service the event loop for at most `budget` (REPL idle ticks):
    /// run any due timers and ready op completions, then wait out the
    /// remaining budget on the op channel. Errors are returned, not fatal;
    /// unhandled rejections are printed to stderr and the session goes on.
    pub fn tick(&mut self, budget: std::time::Duration) -> Result<(), Vec<Diagnostic>> {
        let deadline = std::time::Instant::now() + budget;
        // No host on this path: clear any pointer a prior execute_module parked
        // so a dynamic import() during a tick rejects cleanly, never derefs stale.
        self.clear_active_host();
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        v8::tc_scope!(let tc, scope);
        loop {
            // What the last pass left unhandled (a timer's or an op
            // callback's promise) is reported at the prompt, as the
            // REPL's lines report theirs ([`repl_rejections`]).
            for line in repl_rejections(tc) {
                eprintln!("{line}");
            }
            // The real clock, always: replay mode is set on the run path
            // only, and a tick's budget is real time (a clock shifted for
            // replay would be past the deadline before anything ran).
            let now = std::time::Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let mut progressed = run_platform_tasks(tc)?;
            let due = tc
                .get_slot_mut::<crate::timers::TimerQueue>()
                .and_then(|queue| queue.pop_due(now));
            if let Some((callback, extra)) = due {
                let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
                let callback = v8::Local::new(tc, &callback);
                let args: Vec<v8::Local<v8::Value>> =
                    extra.iter().map(|g| v8::Local::new(tc, g)).collect();
                if callback.call(tc, recv, &args).is_none() {
                    // A timer body threw directly -- the canonical async
                    // throw. Offer it to uncaughtException before dying.
                    if let Some(failure) = handle_uncaught_throw(tc, "timer callback") {
                        return Err(failure);
                    }
                }
                // Also after a handled throw, where pump_event_loop leaves
                // the batch for its check phase: a tick has no later phase
                // to drain it in, and the REPL's next line must not find
                // the last one's ticks still queued.
                if let Some(failure) = run_ticks_and_microtasks(tc) {
                    return Err(failure);
                }
                if let Some(queue) = tc.get_slot_mut::<crate::timers::TimerQueue>() {
                    queue.callback_done();
                }
                progressed = true;
            }
            if let Some(completion) = tc
                .get_slot_mut::<oam_core::CoreRuntime>()
                .and_then(|core| core.try_recv())
            {
                settle_received(tc, completion)?;
                progressed = true;
            }
            if let Some(failure) = drain_uncaught(tc) {
                return Err(failure);
            }
            if progressed {
                continue;
            }
            // Idle: block on the op channel for the remaining budget (or
            // the next timer, whichever is sooner).
            let next_timer = tc
                .get_slot_mut::<crate::timers::TimerQueue>()
                .and_then(|queue| queue.next_deadline());
            let wait_until = match next_timer {
                Some(timer) if timer < deadline => timer,
                _ => deadline,
            };
            let completion = if tc.get_slot::<oam_core::CoreRuntime>().is_some() {
                tc.get_slot_mut::<oam_core::CoreRuntime>()
                    .and_then(|core| core.recv_deadline(Some(wait_until)))
            } else {
                // No CoreRuntime yet (lazy): no op can complete, so sleep
                // to the wait deadline instead of returning at once, which
                // would spin the loop at full CPU until the timer is due.
                // A pending V8 platform task wakes it early; go run it.
                if sleep_without_runtime(tc, wait_until) {
                    continue;
                }
                None
            };
            if let Some(completion) = completion {
                // Its uncaught throws are delivered here: the loop may
                // return at the deadline check before the drain above.
                settle_received(tc, completion)?;
            } else if next_timer.is_none_or(|t| t >= deadline) {
                return Ok(());
            }
        }
    }

    /// One REPL evaluation: TypeScript-stripped, await-aware, result
    /// rendered via util.inspect, `_` bound to the last value. Err is the
    /// pretty error text.
    ///
    /// `top_level_await` comes from the transpiler's parse (real top-level
    /// await usage -- never the identifier, never an await inside a nested
    /// function), and `hoisted_bindings` are the names the line declares at
    /// the top level. An awaiting line runs inside an async IIFE, which
    /// would swallow let/const/function bindings; the block wrapper
    /// re-publishes each one onto globalThis (Node's processTopLevelAwait
    /// hoists the same way), so the next line still sees them.
    pub fn repl_eval(
        &mut self,
        source: &str,
        top_level_await: bool,
        hoisted_bindings: &[String],
    ) -> Result<String, String> {
        // No host on the REPL path: clear any parked pointer (defensive; the
        // REPL never calls execute_module, but keep the invariant uniform).
        self.clear_active_host();
        let block_wrap = |source: &str| {
            let hoist: String = hoisted_bindings
                .iter()
                .map(|name| format!("\nglobalThis.{name} = {name};"))
                .collect();
            format!("(async () => {{ {source}\n{hoist} }})()")
        };
        let prepared = if top_level_await {
            if hoisted_bindings.is_empty() {
                // Top-level await: evaluate as an async IIFE and pump until
                // settled. Expression form first (trailing semicolons from
                // the TS strip would break it); statement fallback below.
                let expression = source.trim_end().trim_end_matches(';');
                format!("(async () => ({expression}\n))()")
            } else {
                // Declarations are never expressions: go straight to the
                // block form that re-publishes the bindings.
                block_wrap(source)
            }
        } else {
            source.to_string()
        };

        let run = |runtime: &mut JsRuntime, text: &str| -> Result<String, (bool, String)> {
            v8::scope_with_context!(let scope, &mut runtime.isolate, &runtime.context);
            v8::tc_scope!(let tc, scope);
            let Some(code) = v8::String::new(tc, text) else {
                return Err((false, "input too long".to_string()));
            };
            let name: v8::Local<v8::Value> = v8::String::new(tc, "repl").unwrap().into();
            let origin =
                v8::ScriptOrigin::new(tc, name, 0, 0, false, 0, None, false, false, false, None);
            let Some(script) = v8::Script::compile(tc, code, Some(&origin)) else {
                let message = tc
                    .message()
                    .map(|m| m.get(tc).to_rust_string_lossy(tc))
                    .unwrap_or_else(|| "syntax error".to_string());
                return Err((true, message));
            };
            let Some(mut value) = script.run(tc) else {
                // V8's text for a thrown exception already reads
                // "Uncaught ReferenceError: ..." -- node's REPL line.
                let message = tc
                    .message()
                    .map(|m| m.get(tc).to_rust_string_lossy(tc))
                    .unwrap_or_else(|| "uncaught exception".to_string());
                return Err((false, uncaught_line(message)));
            };
            if let Some(failures) = run_ticks_and_microtasks(tc) {
                let text = failures
                    .iter()
                    .map(|d| d.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err((false, text));
            }
            if let Some(entries) = drain_uncaught(tc) {
                let text = entries
                    .iter()
                    .map(|d| d.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err((false, text));
            }

            // Settle a returned promise (the await wrapper, or any
            // promise the user typed) by pumping the loop -- until it
            // settles, not until the loop drains: a live interval or server
            // would otherwise keep the line from ever returning.
            if let Ok(promise) = v8::Local::<v8::Promise>::try_from(value) {
                if let Err(failures) = pump_until_settled(tc, promise) {
                    let text = failures
                        .iter()
                        .map(|d| d.message.trim_end())
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Err((false, text));
                }
                match promise.state() {
                    v8::PromiseState::Fulfilled => value = promise.result(tc),
                    v8::PromiseState::Rejected => {
                        // Reported here as the line's own error; the ledger
                        // must not report it a second time.
                        forget_rejection(tc, promise);
                        let text = promise
                            .result(tc)
                            .to_string(tc)
                            .map(|s| s.to_rust_string_lossy(tc))
                            .unwrap_or_default();
                        // node's REPL: `Uncaught 42`, `Uncaught Error: y`
                        // for an awaited rejection (measured, node v26).
                        return Err((false, format!("Uncaught {text}")));
                    }
                    v8::PromiseState::Pending => {
                        return Err((false, "promise never settled (deadlock)".to_string()));
                    }
                }
            }

            // Bind `_` and render via util.inspect (the snapshot console's
            // formatter), falling back to ToString.
            let context = tc.get_current_context();
            let global = context.global(tc);
            let underscore = v8::String::new(tc, "_").unwrap();
            global.set(tc, underscore.into(), value);

            let inspected = (|| {
                let registry_key = v8::String::new(tc, "__oamNode")?;
                let registry = global.get(tc, registry_key.into())?;
                let registry = v8::Local::<v8::Object>::try_from(registry).ok()?;
                let get_key = v8::String::new(tc, "get")?;
                let get =
                    v8::Local::<v8::Function>::try_from(registry.get(tc, get_key.into())?).ok()?;
                let util_name = v8::String::new(tc, "util")?;
                let util = get.call(tc, registry.into(), &[util_name.into()])?;
                let util = v8::Local::<v8::Object>::try_from(util).ok()?;
                let inspect_key = v8::String::new(tc, "inspect")?;
                let inspect =
                    v8::Local::<v8::Function>::try_from(util.get(tc, inspect_key.into())?).ok()?;
                let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
                let rendered = inspect.call(tc, recv, &[value])?;
                rendered.to_string(tc).map(|s| s.to_rust_string_lossy(tc))
            })();
            Ok(inspected.unwrap_or_else(|| {
                value
                    .to_string(tc)
                    .map(|s| s.to_rust_string_lossy(tc))
                    .unwrap_or_default()
            }))
        };

        let result = match run(self, &prepared) {
            Ok(text) => Ok(text),
            Err((syntax, _message)) if top_level_await && hoisted_bindings.is_empty() && syntax => {
                // Statement-shaped await input: re-wrap as a block. (With
                // hoisted bindings, `prepared` already was the block form.)
                run(self, &block_wrap(source)).map_err(|(_, m)| m)
            }
            Err((_, message)) => Err(message),
        };
        // Rejections the line (or the loop it pumped) left unhandled are
        // reported without ending the session: after the line's own error,
        // or on stderr ahead of its value.
        let rejections = {
            v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
            v8::tc_scope!(let tc, scope);
            repl_rejections(tc)
        };
        if rejections.is_empty() {
            return result;
        }
        match result {
            Ok(text) => {
                for line in &rejections {
                    eprintln!("{line}");
                }
                Ok(text)
            }
            Err(message) => Err(std::iter::once(message)
                .chain(rejections)
                .collect::<Vec<_>>()
                .join("\n")),
        }
    }

    /// Run the tests a just-evaluated test file registered: call
    /// `globalThis.__oamTestRun(filter)` (snapshot JS) and pump the event
    /// loop until its promise settles. Returns the results object as a
    /// JSON string. Reuses the run slots from the preceding
    /// execute_module/execute_cjs call -- do NOT reset them here, the test
    /// file's module state must stay alive.
    pub fn run_registered_tests(
        &mut self,
        filter: Option<&str>,
    ) -> Result<String, Vec<Diagnostic>> {
        // Clear ActiveHost so dynamic import() calls from inside test bodies
        // see None and reject with "not wired up on this entry path" instead
        // of dereferencing the stale host pointer left by execute_module.
        // Pattern mirrors tick() and repl_eval(): clear before creating the
        // scope so the borrow checker lets us take &mut self.isolate.
        self.isolate.set_slot(ActiveHost(None));
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        v8::tc_scope!(let tc, scope);

        let context = tc.get_current_context();
        let global = context.global(tc);
        let key = v8::String::new(tc, "__oamTestRun")
            .ok_or_else(|| rt_diag("OAM-RT0001", "test runner key allocation failed"))?;
        let runner = global
            .get(tc, key.into())
            .ok_or_else(|| test_diag("OAM-TEST0003", "__oamTestRun missing from snapshot"))?;
        let runner = v8::Local::<v8::Function>::try_from(runner)
            .map_err(|_| test_diag("OAM-TEST0003", "__oamTestRun is not a function"))?;

        let arg: v8::Local<v8::Value> = match filter {
            Some(filter) => v8::String::new(tc, filter)
                .ok_or_else(|| rt_diag("OAM-RT0001", "filter too long for V8 string"))?
                .into(),
            None => v8::undefined(tc).into(),
        };
        let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
        let Some(result) = runner.call(tc, recv, &[arg]) else {
            return Err(vec![catch_to_diagnostic(tc, "__oamTestRun")]);
        };
        if let Some(failure) = run_ticks_and_microtasks(tc) {
            return Err(failure);
        }
        if let Some(failure) = drain_uncaught(tc) {
            return Err(failure);
        }
        let promise = v8::Local::<v8::Promise>::try_from(result)
            .map_err(|_| test_diag("OAM-TEST0003", "__oamTestRun did not return a promise"))?;

        pump_event_loop(tc, Some(promise), false)?;
        // A rejection a test body left unhandled fails the file. The pump
        // above only delivered the ones a listener takes; the rest wait in
        // the ledger, and a file that "passed" around them would hide them.
        // The run's own rejection is reported below, not as one of them.
        if promise.state() == v8::PromiseState::Rejected {
            forget_rejection(tc, promise);
        }
        if let Some(failures) = unhandled_rejection_failures(tc) {
            return Err(failures);
        }

        match promise.state() {
            v8::PromiseState::Fulfilled => {
                let value = promise.result(tc);
                let json = v8::json::stringify(tc, value)
                    .ok_or_else(|| test_diag("OAM-TEST0003", "test results failed to serialize"))?;
                Ok(json.to_rust_string_lossy(tc))
            }
            v8::PromiseState::Rejected => {
                let exception = promise.result(tc);
                let text = exception
                    .to_string(tc)
                    .map(|s| s.to_rust_string_lossy(tc))
                    .unwrap_or_else(|| "unknown exception".to_string());
                Err(test_diag(
                    "OAM-TEST0003",
                    format!("test run crashed outside any test: {text}"),
                ))
            }
            v8::PromiseState::Pending => Err(test_diag(
                "OAM-TEST0003",
                "test run never settled: a test holds the loop open (deadlocked await?)",
            )),
        }
    }
}

/// Node's processTicksAndRejections, host-owned (docs/design/
/// nexttick-engine.md): drain the JS nextTick queue, run a microtask
/// checkpoint, and loop while the checkpoint scheduled more ticks. This
/// replaces every bare perform_microtask_checkpoint that follows JS
/// execution, so ticks run ahead of already-queued promise jobs AND ticks
/// scheduled from promise jobs run after full microtask exhaustion. Absent
/// globals (the process factory has not materialized yet) mean no ticks can
/// exist -- the loop degrades to one plain checkpoint.
pub(crate) fn run_ticks_and_microtasks(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Option<Vec<Diagnostic>> {
    // The entry already rejected: it is reported next, before anything else
    // runs ([`EntryEvaluation`]).
    if entry_rejected(tc) {
        return None;
    }
    loop {
        let drain = global_function(tc, "__oamDrainTicks");
        let have_drain = drain.is_some();
        if let Some(drain) = drain {
            let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
            if drain.call(tc, recv, &[]).is_none() {
                // A fatal tick throw unwound natively from the drain (node's
                // try/finally shape -- no JS catch/rethrow), so the Message
                // still carries the USER's throw position; running the JS
                // ladder again here would reposition the report to
                // node_compat.js and double-fire 'uncaughtExceptionMonitor'
                // (#167 item 2). The ladder runs HERE, once, exactly like a
                // timer callback's throw (handle_uncaught_throw): handled
                // continues the run, fatal/handler-threw fails it. Handled
                // ALSO defers the interrupted batch -- node keeps the
                // remaining ticks queued and drains them at its next tick
                // point: after the next callback, or at its check phase
                // (pump_event_loop places that), so do not checkpoint-drain
                // them in place.
                if let Some(failure) = handle_uncaught_throw(tc, "process.nextTick") {
                    return Some(failure);
                }
                // Node's RunNextTicks skips its runMicrotasks() while the
                // interrupted batch stays queued -- the NEXT tick point
                // drains the batch and checkpoints after it. When the queue
                // is EMPTY, though, the do-while's runMicrotasks() is the
                // very next thing node does: checkpoint now so a
                // listener-queued microtask flushes instead of stranding
                // until some unrelated JS-running site checkpoints.
                if !has_pending_ticks(tc) {
                    host_checkpoint(tc);
                    if fatal_pending(tc) {
                        return drain_uncaught(tc);
                    }
                }
                return None;
            }
        }
        host_checkpoint(tc);
        // A fatal microtask throw ended the checkpoint: node exits at it, so
        // no tick queued since runs either (#398).
        if fatal_pending(tc) {
            return drain_uncaught(tc);
        }
        if !has_pending_ticks(tc) || entry_rejected(tc) {
            return None;
        }
        if !have_drain {
            // __oamHasTicks reports work but no drain fn resolved (globals
            // tampered/absent): looping would spin forever without running
            // any JS. Bail; the queue drains if the drain fn reappears.
            return None;
        }
    }
}

/// Run every V8 foreground task that is ready (platform.rs), in posting
/// order, each followed by a tick + microtask drain -- node runs each inside
/// an InternalCallbackScope, which drains the same way when it closes.
/// Returns whether any ran. The common case is one slot read and one atomic
/// load.
pub(crate) fn run_platform_tasks(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Result<bool, Vec<Diagnostic>> {
    let tasks = match tc.get_slot::<crate::platform::PlatformTasks>() {
        Some(slot) if slot.0.has_ready() => slot.0.take_ready(),
        _ => return Ok(false),
    };
    let ran = !tasks.is_empty();
    for task in tasks {
        task.run();
        if let Some(failure) = run_ticks_and_microtasks(tc) {
            return Err(failure);
        }
        if let Some(failure) = drain_uncaught(tc) {
            return Err(failure);
        }
        // This task's drain rejected the ES module entry: it is reported
        // next, and node runs nothing before that -- not the rest of this
        // batch, whose tasks (another async WebAssembly compile's
        // continuation) would run user code first (#399 item 11). The
        // tasks left are dropped with the run.
        if entry_rejected(tc) {
            break;
        }
    }
    Ok(ran)
}

/// True when the JS nextTick queue has entries (absent globals = empty).
pub(crate) fn has_pending_ticks(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> bool {
    let Some(has) = global_function(tc, "__oamHasTicks") else {
        return false;
    };
    let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
    has.call(tc, recv, &[]).is_some_and(|v| v.is_true())
}

/// Marker slot: suppress 'beforeExit' emission for this runtime. Set by the
/// CLI's `oam test` path -- its module-eval pump would otherwise emit at the
/// registration drain, BEFORE the tests run (Node --test emits after).
pub struct SuppressBeforeExit;

/// Emit 'beforeExit' via the `__oamEmitBeforeExit` hook. Returns
/// Ok((emitted, handled_throw)):
/// - emitted: the hook ran (process not already exiting via process.exit);
///   the caller re-enters the loop to pick up handler-scheduled work.
/// - handled_throw: the handler threw and an uncaughtException listener
///   consumed it -- Node counts that as loop activity and RE-EMITS at the
///   next drain, so the caller must not latch its once-per-drain guard.
///
/// An unhandled handler throw is a fatal Err, like a timer callback.
fn emit_before_exit(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Result<(bool, bool), Vec<Diagnostic>> {
    if tc.get_slot::<SuppressBeforeExit>().is_some() {
        return Ok((false, false));
    }
    let Some(hook) = global_function(tc, "__oamEmitBeforeExit") else {
        return Ok((false, false));
    };
    let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
    let (emitted, handled_throw) = match hook.call(tc, recv, &[]) {
        Some(result) => (result.is_true(), false),
        None => {
            if let Some(failure) = handle_uncaught_throw(tc, "beforeExit") {
                return Err(failure);
            }
            (true, true) // handler threw, a listener consumed it
        }
    };
    if let Some(failure) = run_ticks_and_microtasks(tc) {
        return Err(failure);
    }
    if let Some(failure) = drain_uncaught(tc) {
        return Err(failure);
    }
    Ok((emitted, handled_throw))
}

/// The kind of callback the event loop ran last ([`pump_event_loop`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum LastRan {
    /// Nothing yet: the entry (or whatever ran before the loop).
    Entry,
    /// A timer, with the instant its timers phase began: the timers due by
    /// then run in that phase.
    Timer(std::time::Instant),
    /// An immediate, with its check phase as the last insertion seq in it
    /// (`TimerQueue::immediate_phase`).
    Immediate(u64),
    /// An I/O callback, a V8 foreground task, or a pending callback.
    Other,
}

/// Run the ticks a handled throw left queued, as node's check phase does:
/// its callback scope's close runs the whole queue, delivering each handled
/// throw and going on with the rest (#366).
fn drain_deferred_ticks(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Result<(), Vec<Diagnostic>> {
    while has_pending_ticks(tc) && !entry_rejected(tc) {
        if let Some(failure) = run_ticks_and_microtasks(tc) {
            return Err(failure);
        }
        if let Some(failure) = drain_uncaught(tc) {
            return Err(failure);
        }
    }
    Ok(())
}

/// How far replay mode shifts the loop's clock ahead of the real one, so a
/// pending timer is due at once and no real sleep is needed.
const REPLAY_CLOCK_SHIFT: std::time::Duration = std::time::Duration::from_secs(86400);

/// Settle one op completion the event loop received: swap in the recorded
/// outcome in replay mode, run the callback, then the tick + microtask drain
/// (not after a handled throw: node leaves that batch queued for its next
/// tick point) and deliver anything the drain left on the UncaughtLedger.
/// The one settle sequence for [`pump_event_loop`] and `JsRuntime::tick`.
fn settle_received(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    completion: oam_core::OpCompletion,
) -> Result<(), Vec<Diagnostic>> {
    // A V8 foreground-task wake only interrupts the loop's wait: the loop
    // runs the queued tasks itself, each followed by its own drain. It is no
    // callback, so it is no tick point either. Draining here ran a batch a
    // handled throw left queued at a point where node runs nothing -- node's
    // platform async handle with its queue already flushed calls no
    // callback scope. A task the loop ran before this wake was read still
    // sent it, so on unix, where a threadpool callback's tasks run at once
    // (below), the stale wake that followed drained the batch ahead of the
    // immediate (#503).
    if completion.id == oam_core::PLATFORM_TASK_OP_ID {
        return Ok(());
    }
    let class = completion.class;
    let completion = if let Some(state) = tc.get_slot_mut::<crate::replay::ReplayState>() {
        crate::replay::intercept_completion(state, completion)
    } else {
        completion
    };
    match crate::ops::settle_completion(tc, completion) {
        crate::ops::Settled::Fatal(failure) => return Err(failure),
        crate::ops::Settled::ThrewHandled => {}
        crate::ops::Settled::Ran => {
            if let Some(failure) = run_ticks_and_microtasks(tc) {
                return Err(failure);
            }
        }
    }
    if let Some(failure) = drain_uncaught(tc) {
        return Err(failure);
    }
    // A threadpool op's callback (fs, dns.lookup, async zlib) on unix: node
    // runs the V8 tasks it posted in the same poll phase, before the timers
    // and check phases that follow (oam_core::OpClass) -- libuv's one
    // uv__async_io pass runs the threadpool's async handle and then node's
    // platform handle. That decides where a batch a later handled throw
    // leaves drains: the GC task a busy-waiting fs callback posts runs here,
    // before the timer it armed, so its callback scope has nothing to drain
    // and the timer's batch waits for the check phase (#503; case 690's
    // io-arm-busy cell). A poller-driven callback's tasks (a socket's 'data',
    // a signal, a child exit) wait for the loop's next poll instead; so do
    // both classes on Windows, where an async send is an IOCP packet the
    // finished poll already dequeued past. Applied to every completion this
    // misordered sockets: an Atomics.notify from a 'data' callback settled
    // its waiter ahead of an immediate the callback queued (#501 review).
    if cfg!(unix) && class == oam_core::OpClass::Threadpool && !entry_rejected(tc) {
        run_platform_tasks(tc)?;
    }
    Ok(())
}

/// The blocking event loop, shared by ESM and CJS entry paths. Each turn
/// services at most ONE due timer (so a clear issued by one callback
/// cancels same-instant siblings) AND THEN one ready op completion — never
/// timer-only: a continuously-due interval must not starve IO settlement
/// (review blocker; Node's phase model services poll after timers no
/// matter how busy timers are). Microtask drain after each, so dependent
/// code runs at the earliest correct moment. When idle, block on the op
/// channel with the next timer deadline as timeout (one blocking point, no
/// busy-wait). Exit when nothing remains; the process stays alive for
/// pending timers/ops after the entry settles — Node semantics. A rejected
/// entry promise breaks early (the caller reports it).
pub(crate) fn pump_event_loop(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    entry_promise: Option<v8::Local<'_, v8::Promise>>,
    report_unhandled: bool,
) -> Result<(), Vec<Diagnostic>> {
    pump_event_loop_inner(tc, entry_promise, report_unhandled, false)
}

/// [`pump_event_loop`] for one REPL line: returns as soon as `promise`
/// settles, either way, instead of running on until no ref'd timer or
/// in-flight op is left. A REPL line awaits its own value only; an interval
/// or a listening server the session started keeps running at the prompt,
/// where [`JsRuntime::tick`] services it between lines.
fn pump_until_settled(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    promise: v8::Local<'_, v8::Promise>,
) -> Result<(), Vec<Diagnostic>> {
    pump_event_loop_inner(tc, Some(promise), false, true)
}

/// How long one idle wait of the event loop may last while the inspector is
/// attached: its transport queues CDP messages without waking the op
/// channel, so the loop polls it at least this often.
const INSPECTOR_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// How long one idle wait may last when no CoreRuntime exists yet (built
/// lazily on the first core-runtime op) and V8 platform work is pending: a
/// posted/delayed V8 task wakes the loop through the op channel, which only
/// exists once a runtime is built, so without one the wait bounds itself to
/// this so the loop's next turn polls the tasks (and V8's in-flight
/// background work). No runtime and no pending platform work blocks to the
/// deadline with no polling at all.
const PLATFORM_IDLE_BOUND: std::time::Duration = std::time::Duration::from_millis(50);

/// Idle-wait helper for the no-CoreRuntime case: the loop has nothing to
/// block on that can deliver an op completion, so sleep out `deadline`
/// instead of returning at once (which would spin the loop at full CPU until
/// the next timer is due). While V8 platform work is pending (a ready or
/// delayed foreground task, or background work V8 owes a task for -- an
/// async WebAssembly compile), wake earlier to poll it on the next turn and
/// return true so an inner wait loop leaves for the outer turn (which runs
/// ready tasks); false means the deadline was simply slept out.
fn sleep_without_runtime(
    tc: &v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    deadline: std::time::Instant,
) -> bool {
    let now = std::time::Instant::now();
    let bound = match tc
        .get_slot::<crate::platform::PlatformTasks>()
        .and_then(|tasks| tasks.0.next_wake())
    {
        Some(at) => at.min(now + PLATFORM_IDLE_BOUND),
        None if tc.has_pending_background_tasks() => now + PLATFORM_IDLE_BOUND,
        None => deadline,
    };
    let until = deadline.min(bound);
    std::thread::sleep(until.saturating_duration_since(std::time::Instant::now()));
    until < deadline
}

fn pump_event_loop_inner(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    entry_promise: Option<v8::Local<'_, v8::Promise>>,
    report_unhandled: bool,
    stop_when_settled: bool,
) -> Result<(), Vec<Diagnostic>> {
    // Whether the loop is done with the entry: rejected (the caller reports
    // it), or -- for a REPL line -- settled at all.
    let entry_done = || {
        entry_promise.is_some_and(|promise| match promise.state() {
            v8::PromiseState::Rejected => true,
            v8::PromiseState::Fulfilled => stop_when_settled,
            v8::PromiseState::Pending => false,
        })
    };
    // Once-per-drain 'beforeExit' guard (Node SpinEventLoop parity): set when
    // the hook fires at a drain, reset whenever the loop makes progress, so
    // handler-scheduled work re-arms the NEXT drain's emission while a
    // handler that schedules nothing exits after a single emission.
    let mut before_exit_emitted = false;
    // What the loop ran last, for where a deferred tick batch drains.
    let mut last_ran = LastRan::Entry;
    loop {
        // One HandleScope per turn. Every Local a turn creates -- the
        // resolver a completion settles and the value it settles with, a
        // timer's callback and arguments, the hooks looked up by name --
        // must die with the turn. Created in the caller's scope instead,
        // they lived as long as the loop, so every settled op and every
        // timer stayed reachable for the life of the process: the JS heap
        // grew by about half a KiB per callback, on every server request.
        v8::scope!(let turn, &mut **tc);
        v8::tc_scope!(let tc, turn);
        if entry_done() {
            break;
        }
        // Surface rejections that survived the prior turn's microtask
        // checkpoint, PROMPTLY -- Node reports an unhandled rejection after the
        // microtask checkpoint of the turn it went unhandled, NOT at process
        // exit. On the run/sidecar paths (report_unhandled) a no-listener
        // rejection is fatal HERE, so a never-exiting loop (an MCP/http sidecar
        // held open by a ref'd timer or inflight op) cannot swallow it forever;
        // a listener still receives it promptly and the run continues. On the
        // REPL / test-runner paths we only flush to listeners and leave
        // no-listener rejections in the ledger for the caller -- an
        // interactive session must not die on a background rejection:
        // repl_eval and tick() print them ([`repl_rejections`]), and
        // run_registered_tests fails the file with them once the run
        // settles. On the run paths unhandled_rejection_failures drains the
        // ledger each turn, so the caller's post-loop end check is a no-op.
        if !report_unhandled {
            if let Some(failures) = flush_handled_rejections(tc) {
                return Err(failures);
            }
        } else if let Some(failures) = unhandled_rejection_failures(tc) {
            return Err(failures);
        }

        // Dispatch any debugger commands that arrived since the last turn.
        // Clone the Rc out first so the isolate slot borrow is released
        // before dispatch reenters V8 (it can run JS / pause).
        let inspector = tc
            .get_slot::<crate::inspector::InspectorSlot>()
            .map(|slot| slot.0.clone());
        if let Some(shared) = inspector {
            shared.poll();
            // CDP dispatch can run arbitrary JS (Runtime.evaluate); under
            // the explicit microtask policy nothing else flushes what it
            // queued -- a DevTools `await` would wedge until the debuggee's
            // next event.
            if let Some(failure) = run_ticks_and_microtasks(tc) {
                return Err(failure);
            }
        }

        let mut progressed = false;

        // In replay mode, advance virtual clock so timers are immediately due.
        let is_replay = tc
            .get_slot::<crate::replay::ReplayState>()
            .is_some_and(|s| s.is_replay());
        let now = if is_replay {
            std::time::Instant::now() + REPLAY_CLOCK_SHIFT
        } else {
            std::time::Instant::now()
        };
        // Node runs a due timer only while SOMETHING keeps the loop alive.
        // When the only work left is unref'd timers the loop exits and they
        // never fire -- which for a 0ms timer (that is what setImmediate is
        // here) is always the interesting case, since it is due the instant
        // it is created. Draining unconditionally meant
        // `setImmediate(...).unref()` still ran at exit, so `-p` printed the
        // promise AND then executed work node would have dropped.
        let only_unref_timers_left = {
            let has_ref = tc
                .get_slot::<crate::timers::TimerQueue>()
                .is_some_and(|queue| queue.has_ref_timers());
            let has_inflight = tc
                .get_slot::<oam_core::CoreRuntime>()
                .is_some_and(|core| core.has_inflight());
            !has_ref && !has_inflight && !has_pending_ticks(tc)
        };
        // Ticks left queued by a handled throw run at node's next tick
        // point, which falls before this turn's callback when that callback
        // is a timer node reaches only after a check phase (a timer after an
        // I/O callback: the poll phase is followed by the check phase), or
        // when it opens a new timers phase (node runs the queue as a timers
        // phase ends). A timer due in the phase of the timer before it runs
        // first: after a throw node's timers phase goes on to its next due
        // timer (#399 item 8). An immediate is preceded by them only when
        // the entry left them (its ticks have all run before the loop
        // starts); after a callback, the check phase runs its first
        // immediate before any tick, and the batch drains after it
        // (processImmediate's runNextTicks, or the phase's close) -- measured
        // on v26.13.1, where v22 drained the batch as a new check phase began.
        if !only_unref_timers_left && has_pending_ticks(tc) {
            let next = tc
                .get_slot_mut::<crate::timers::TimerQueue>()
                .and_then(|queue| queue.peek_due(now));
            let check_phase_first = match next {
                Some(crate::timers::Due::Immediate { .. }) => last_ran == LastRan::Entry,
                Some(crate::timers::Due::Timer { deadline }) => match last_ran {
                    LastRan::Other => true,
                    LastRan::Timer(began) => deadline > began,
                    LastRan::Entry | LastRan::Immediate(_) => false,
                },
                _ => false,
            };
            if check_phase_first {
                drain_deferred_ticks(tc)?;
            }
        }
        let due = if only_unref_timers_left {
            None
        } else {
            tc.get_slot_mut::<crate::timers::TimerQueue>()
                .and_then(|queue| queue.pop_due(now))
        };
        if let Some((callback, extra)) = due {
            let phase = match last_ran {
                LastRan::Immediate(phase) => Some(phase),
                _ => None,
            };
            let immediate_phase = tc
                .get_slot::<crate::timers::TimerQueue>()
                .and_then(|queue| queue.immediate_phase(phase));
            last_ran = match tc
                .get_slot::<crate::timers::TimerQueue>()
                .and_then(|queue| queue.popped())
            {
                Some(crate::timers::Due::Timer { deadline }) => match last_ran {
                    LastRan::Timer(began) if deadline <= began => LastRan::Timer(began),
                    _ => LastRan::Timer(now),
                },
                Some(crate::timers::Due::Immediate { .. }) => {
                    immediate_phase.map_or(LastRan::Other, LastRan::Immediate)
                }
                _ => LastRan::Other,
            };
            let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
            let callback = v8::Local::new(tc, &callback);
            let args: Vec<v8::Local<v8::Value>> =
                extra.iter().map(|g| v8::Local::new(tc, g)).collect();
            let mut threw_handled = false;
            if callback.call(tc, recv, &args).is_none() {
                if let Some(failure) = handle_uncaught_throw(tc, "timer callback") {
                    return Err(failure);
                }
                threw_handled = true;
            }
            // Node ordering: ticks queued by a THROWING (but handled)
            // callback do not drain now -- they run after the next
            // successful callback / at queue exhaustion
            // (test-timers-immediate-queue-throw asserts stage 1 first).
            if !threw_handled {
                if let Some(failure) = run_ticks_and_microtasks(tc) {
                    return Err(failure);
                }
                if let Some(failure) = drain_uncaught(tc) {
                    return Err(failure);
                }
            }
            // A pending callback queued from here on (an op completion's
            // callback below) is in no timer's or immediate's phase.
            if let Some(queue) = tc.get_slot_mut::<crate::timers::TimerQueue>() {
                queue.callback_done();
            }
            progressed = true;
        }
        // The entry rejected in that callback's drain (a top-level await it
        // resumed, then a throw): node reports it from inside the drain, so
        // no other callback of this turn runs first (#345).
        if entry_done() {
            break;
        }

        // A timer of the timers phase that just ran is still due: node
        // finishes that phase before its poll phase, so the V8 tasks and
        // the op completion below wait for the next turn -- their tick
        // drains would otherwise run a batch a handled throw left queued
        // ahead of that timer (#399 item 8). The phase is bounded: only
        // timers due when it began belong to it.
        //
        // An immediate's check phase is followed by a timers phase before
        // node reaches its poll phase again (check, closing, timers, then
        // pending and poll), so after an immediate the V8 tasks and the op
        // completion also wait while an immediate of the same check phase
        // or a due timer is left. The timer is judged by the clock now, not
        // the turn's start: node updates its loop time after the check
        // phase, so a timer the immediate armed and then outlasted (a
        // busy-wait) is due in that timers phase. This is what decides
        // where a V8 task posted from inside the immediate runs -- the GC
        // task a busy-wait's allocations post -- and with it where a batch
        // that timer's handled throw left queued drains: node runs the task
        // in the poll phase AFTER the timer, inside a callback scope whose
        // close drains the batch, so the batch beats the immediate the
        // timer queued (#501; case 690's immediate-arm-busy cell). Bounded:
        // the check phase holds only the immediates queued when it began (by
        // insertion seq, so one its callbacks queue starts the next phase,
        // and an immediate that re-queues itself cannot keep the poll phase
        // away), and the timers phase after it is bounded as above.
        let phase_goes_on = progressed
            && match last_ran {
                LastRan::Timer(began) => tc
                    .get_slot_mut::<crate::timers::TimerQueue>()
                    .and_then(|queue| queue.peek_due(now))
                    .is_some_and(|next| {
                        matches!(next, crate::timers::Due::Timer { deadline } if deadline <= began)
                    }),
                LastRan::Immediate(phase) => {
                    let clock = if is_replay {
                        std::time::Instant::now() + REPLAY_CLOCK_SHIFT
                    } else {
                        std::time::Instant::now()
                    };
                    tc.get_slot_mut::<crate::timers::TimerQueue>()
                        .is_some_and(|queue| {
                            queue.immediate_of_phase(phase) || queue.timer_due(clock)
                        })
                }
                LastRan::Entry | LastRan::Other => false,
            };
        if phase_goes_on {
            before_exit_emitted = false;
            continue;
        }

        // V8's foreground tasks (platform.rs) -- node runs them from its
        // loop's poll phase, each followed by a tick + microtask drain.
        if run_platform_tasks(tc)? {
            last_ran = LastRan::Other;
            progressed = true;
        }
        if entry_done() {
            break;
        }

        if let Some(completion) = tc
            .get_slot_mut::<oam_core::CoreRuntime>()
            .and_then(|core| core.try_recv())
        {
            settle_received(tc, completion)?;
            last_ran = LastRan::Other;
            progressed = true;
        }
        if progressed {
            before_exit_emitted = false;
            continue;
        }
        // Nothing is due. Ticks a handled throw left queued in a callback
        // run at the check phase node passes through before it waits again
        // (#399 item 8: a 1 ms timer's batch drains before a 5 ms timer).
        // Not after the entry: node's first timers phase comes before that
        // check phase, and a timer the entry set is due in it by node's
        // loop clock -- draining here put "after" ahead of a 1 ms timer.
        if last_ran != LastRan::Entry && has_pending_ticks(tc) {
            drain_deferred_ticks(tc)?;
            continue;
        }

        let next_deadline = tc
            .get_slot_mut::<crate::timers::TimerQueue>()
            .and_then(|queue| queue.next_deadline());
        let has_ref_timers = tc
            .get_slot::<crate::timers::TimerQueue>()
            .is_some_and(|queue| queue.has_ref_timers());
        let has_inflight = tc
            .get_slot::<oam_core::CoreRuntime>()
            .is_some_and(|core| core.has_inflight());
        // Belt-and-suspenders (docs/design/nexttick-engine.md): every
        // JS-running site drains through run_ticks_and_microtasks, so a
        // stranded tick here means a missed seam -- run it rather than
        // exiting with work queued (Node never does either). Only when
        // nothing else holds the loop open: a batch deferred by a HANDLED
        // throw drains at the NEXT tick point, which is the callback the
        // loop is about to wait for -- draining it here first would print
        // the remainder ahead of a pending timer (node probe: 1ms timer,
        // "done" then "after"; draining here raced the deadline and put
        // "after" first, flaking on the release legs).
        // The drain routes fatal throws to the UncaughtLedger; deliver them
        // NOW or the `continue` -> `break` path would exit 0 on a fatal.
        if has_pending_ticks(tc) && !has_ref_timers && !has_inflight {
            if let Some(failure) = run_ticks_and_microtasks(tc) {
                return Err(failure);
            }
            if let Some(failure) = drain_uncaught(tc) {
                return Err(failure);
            }
            continue;
        }
        if !has_ref_timers && !has_inflight && tc.has_pending_background_tasks() {
            // node's DrainTasks: background work V8 still owes this isolate a
            // foreground task for (an async WebAssembly compile) holds the
            // loop open until it posts, and the post wakes the op channel.
            // A post that lands before the wait is not lost (the wake sits
            // in the channel); the slice only bounds how long V8's answer
            // goes unasked again.
            const DRAIN_SLICE: std::time::Duration = std::time::Duration::from_millis(50);
            let slice_deadline = std::time::Instant::now() + DRAIN_SLICE;
            let completion = if tc.get_slot::<oam_core::CoreRuntime>().is_some() {
                tc.get_slot_mut::<oam_core::CoreRuntime>()
                    .and_then(|core| core.recv_deadline(Some(slice_deadline)))
            } else {
                // No CoreRuntime yet (lazy): the slice is a plain sleep; the
                // loop's next turn polls run_platform_tasks for the task.
                sleep_without_runtime(tc, slice_deadline);
                None
            };
            if let Some(completion) = completion {
                settle_received(tc, completion)?;
                last_ran = LastRan::Other;
            }
            continue;
        }
        // Past that, node: only ref'd timers and inflight ops keep the loop alive. When
        // the sole remaining work is unref'd timers, exit WITHOUT firing them.
        // (An unref'd timer due BEFORE this point still fired above via pop_due,
        // since `next_deadline` below still wakes us for it while other work
        // keeps the loop open.)
        if !has_ref_timers && !has_inflight {
            // Exit backstop: a fatal parked on the UncaughtLedger by any
            // seam that has no follow-up drain must fail the run, not
            // vanish into a clean exit.
            if let Some(failure) = drain_uncaught(tc) {
                return Err(failure);
            }
            // Natural drain: emit 'beforeExit' (main/sidecar/worker paths --
            // report_unhandled; never REPL/test-runner pumps) and re-enter
            // the loop so handler-scheduled work runs. The hook returns
            // false after explicit process.exit() (process._exiting).
            if report_unhandled && !before_exit_emitted {
                match emit_before_exit(tc) {
                    Err(failure) => return Err(failure),
                    Ok((true, handled_throw)) => {
                        // A handled handler-throw counts as loop activity in
                        // Node: leave the guard unlatched so the next drain
                        // re-emits (always-throw-with-listener is a legit
                        // infinite program).
                        before_exit_emitted = !handled_throw;
                        continue;
                    }
                    Ok((false, _)) => {}
                }
            }
            break;
        }
        match (next_deadline, has_inflight) {
            (None, false) => break,
            (deadline, true) => {
                // Replay mode blocks here too: a replayed outcome is swapped
                // in when the real completion arrives, so the op is still
                // awaited -- polling instead spun this loop at full CPU
                // until it landed. A timer still pending at this point is
                // one the shifted clock did not make due, so its real
                // deadline is brought forward by the same shift.
                let deadline = if is_replay {
                    deadline.map(|at| at.checked_sub(REPLAY_CLOCK_SHIFT).unwrap_or(at))
                } else {
                    deadline
                };
                // With the inspector attached, wait at most
                // INSPECTOR_POLL_INTERVAL: a CDP message does not wake the
                // op channel, and an idle server (a parked accept, no timer)
                // would otherwise answer no debugger command until some op
                // completed. A wait that ends empty goes round the loop,
                // whose head polls the inspector.
                let deadline = if tc.get_slot::<crate::inspector::InspectorSlot>().is_some() {
                    let cap = std::time::Instant::now() + INSPECTOR_POLL_INTERVAL;
                    Some(deadline.map_or(cap, |at| at.min(cap)))
                } else {
                    deadline
                };
                let completion = tc
                    .get_slot_mut::<oam_core::CoreRuntime>()
                    .and_then(|core| core.recv_deadline(deadline));
                if let Some(completion) = completion {
                    settle_received(tc, completion)?;
                    last_ran = LastRan::Other;
                    // A settled completion is loop progress: re-arm the
                    // once-per-drain 'beforeExit' guard (work scheduled from
                    // a beforeExit handler settles HERE, not via try_recv).
                    before_exit_emitted = false;
                }
            }
            (Some(deadline), false) => {
                // No inflight ops -- only ref-timers keep the loop alive. We
                // wait to the timer deadline, but an inbound OS signal arrives
                // as a channel completion (SIGNAL_OP_ID) that must wake us so
                // process's 'SIGTERM'/'SIGINT' listeners fire PROMPTLY instead
                // of being deferred until the next timer. recv_deadline doubles
                // as the idle sleep AND the signal wakeup: it returns early
                // with the completion, or None when the deadline is reached.
                // In replay mode the shifted clock above has already run
                // every timer it made due, so one still pending here waits
                // for the shifted clock to reach it: its real deadline less
                // the shift (skipping the wait spun the loop until then).
                let deadline = if is_replay {
                    deadline.checked_sub(REPLAY_CLOCK_SHIFT).unwrap_or(deadline)
                } else {
                    deadline
                };
                {
                    // When the inspector is attached, cap each wait at
                    // INSPECTOR_POLL_INTERVAL so CDP messages aren't deferred
                    // until the timer fires (the same interleave the old
                    // sleep used).
                    let inspector = tc
                        .get_slot::<crate::inspector::InspectorSlot>()
                        .map(|slot| slot.0.clone());
                    loop {
                        let now = std::time::Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let chunk_deadline = match &inspector {
                            Some(_) => (now + INSPECTOR_POLL_INTERVAL).min(deadline),
                            None => deadline,
                        };
                        let completion = if tc.get_slot::<oam_core::CoreRuntime>().is_some() {
                            tc.get_slot_mut::<oam_core::CoreRuntime>()
                                .and_then(|core| core.recv_deadline(Some(chunk_deadline)))
                        } else {
                            // No CoreRuntime yet (lazy): nothing can wake
                            // the op channel (a signal watcher needs the
                            // runtime), so sleep out the chunk -- the timer
                            // deadline, or the inspector poll cap when one
                            // is attached -- instead of spinning.
                            if sleep_without_runtime(tc, chunk_deadline) {
                                // V8 platform work is pending: back to the
                                // outer turn, which runs ready tasks.
                                break;
                            }
                            None
                        };
                        if let Some(completion) = completion {
                            settle_received(tc, completion)?;
                            last_ran = LastRan::Other;
                            // A signal listener may have scheduled work or called
                            // process.exit; re-evaluate the outer loop condition.
                            // Its callback was loop progress: re-arm the
                            // once-per-drain beforeExit guard like the other
                            // settle sites.
                            before_exit_emitted = false;
                            break;
                        }
                        if let Some(shared) = &inspector {
                            shared.poll();
                            // Same flush as the top-of-loop poll: CDP
                            // dispatch may have run JS mid-idle-wait.
                            if let Some(failure) = run_ticks_and_microtasks(tc) {
                                return Err(failure);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// The REPL's report line for a throw: V8's Message text for a thrown
/// exception already begins "Uncaught " (its kUncaughtException template),
/// so only a text without it gets the prefix.
fn uncaught_line(message: String) -> String {
    if message.starts_with("Uncaught ") {
        message
    } else {
        format!("Uncaught {message}")
    }
}

/// The REPL's unhandled rejections (repl_eval, tick): each is offered to an
/// 'unhandledRejection' listener first, as the run paths' loop does, and
/// the rest come back as report lines -- the session goes on, where a run
/// would exit. Drains the ledger, so a rejection is reported once and holds
/// no handle after.
fn repl_rejections(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(failures) = flush_handled_rejections(tc) {
        lines.extend(failures.iter().map(|d| d.message.trim_end().to_string()));
    }
    let unhandled: Vec<(v8::Global<v8::Promise>, v8::Global<v8::Value>)> = tc
        .get_slot_mut::<RejectionLedger>()
        .map(|ledger| std::mem::take(&mut ledger.unhandled))
        .unwrap_or_default();
    for (_, reason) in unhandled {
        let reason = v8::Local::new(tc, &reason);
        lines.push(repl_rejection_line(tc, reason));
    }
    lines
}

/// node's REPL report of an unhandled rejection (measured, node v26:
/// `printf 'Promise.reject(new Error("y"))\n' | node -i`). Its rejection
/// pass throws an error-like reason (an object with an own `stack`) as is,
/// and the REPL prints `Uncaught <inspected reason>`; any other reason is
/// wrapped in an `ERR_UNHANDLED_REJECTION` error naming it by V8's
/// side-effect-free string (`ToDetailString`: `42`, `#<Object>`,
/// `[object Array]`), printed as `Uncaught:` and that error -- here without
/// the two node-internal frames of its stack.
fn repl_rejection_line(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    reason: v8::Local<'_, v8::Value>,
) -> String {
    // node's isErrorLike: `typeof reason === 'object'`, so never a function.
    let error_like = (|| {
        if reason.is_function() {
            return Some(false);
        }
        let object = v8::Local::<v8::Object>::try_from(reason).ok()?;
        let stack = v8::String::new(tc, "stack")?;
        object.has_own_property(tc, stack.into())
    })()
    .unwrap_or(false);
    if tc.has_caught() {
        tc.reset();
    }
    if error_like {
        let text = inspect_value(tc, reason).unwrap_or_else(|| "unknown value".to_string());
        return format!("Uncaught {text}");
    }
    let detail = reason
        .to_detail_string(tc)
        .map(|s| s.to_rust_string_lossy(tc))
        .unwrap_or_default();
    if tc.has_caught() {
        tc.reset();
    }
    format!(
        "Uncaught:\nUnhandledPromiseRejection: This error originated either by throwing inside \
         of an async function without a catch block, or by rejecting a promise which was not \
         handled with .catch(). The promise rejected with the reason \"{detail}\". {{\n  \
         code: 'ERR_UNHANDLED_REJECTION'\n}}"
    )
}

/// Drain the RejectionLedger into OAM-RT0004 failures (None = clean run).
pub(crate) fn unhandled_rejection_failures(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
) -> Option<Vec<Diagnostic>> {
    let unhandled: Vec<(v8::Global<v8::Promise>, v8::Global<v8::Value>)> = tc
        .get_slot_mut::<RejectionLedger>()
        .map(|ledger| std::mem::take(&mut ledger.unhandled))
        .unwrap_or_default();
    if unhandled.is_empty() {
        return None;
    }
    let mut fatal = Vec::new();
    for (promise, reason) in unhandled {
        // Node: process.emit('unhandledRejection', reason, promise).
        let reason_local = v8::Local::new(tc, &reason);
        let promise_local = v8::Local::new(tc, &promise);
        match emit_process_event_outcome(
            tc,
            "unhandledRejection",
            &[reason_local, promise_local.into()],
        ) {
            Emitted::Handled => continue,
            Emitted::Threw {
                value,
                site,
                message,
            } => {
                // The throw leaves node's batch: it exits there, or, when
                // the ladder consumes the throw, drops the rejections after
                // it ([`flush_handled_rejections`]).
                if let Some(report) = rejection_listener_threw(tc, value, site, message) {
                    fatal.push(report);
                }
                break;
            }
            Emitted::NoListener => {}
        }
        note_fatal_thrown(tc, reason_local, true);
        fatal.push(Diagnostic::new(
            "OAM-RT0004",
            Severity::Error,
            Origin::Runtime,
            format!(
                "unhandled promise rejection: {}",
                inspect_value(tc, reason_local).unwrap_or_else(|| "unknown value".to_string())
            ),
        ));
    }
    // Flush what the listeners queued (async listener continuations) --
    // explicit policy means no one else will until the next macrotask.
    // A fatal tick throw from the flush fails the run: merge its report
    // with any rejection reports (all are fatal diagnostics).
    if let Some(failure) = run_ticks_and_microtasks(tc) {
        fatal.extend(failure);
    }
    if fatal.is_empty() { None } else { Some(fatal) }
}

/// Produce + store bytecode for every module compiled this run whose cache
/// lookup missed or was rejected (`ModuleMap::pending_code_cache`). Runs AFTER
/// the graph evaluates: V8 serializes only what has been compiled at produce
/// time, so a post-evaluate blob also carries the inner functions evaluation
/// compiled (class setup, registration code, IIFEs V8 did not compile
/// eagerly), where a compile-time blob held the top level only. Called on the
/// success AND failure arms of evaluate, and after a load or instantiate
/// failure: the unbound module script exists in every module status (an
/// Errored module holds its SharedFunctionInfo again), and a blob for a module
/// that threw is as valid as any other for that source text. Functions first
/// run after a top-level `await` resumes, or later in the event loop, are not
/// captured -- that is the residual lazy compile. Best-effort: a failed
/// produce/write just means the next run pays the compile. Drains the list,
/// so a repeat call is a no-op.
///
/// Also the body of `module.flushCompileCache()` and of `process.exit()`'s
/// last step ([`flush_code_cache`]): node persists its compile cache when a
/// program exits through `process.exit()` mid-graph (measured: an ESM entry
/// that imports a module and then calls `process.exit(0)` leaves both
/// entries on disk), and a CLI that ends that way would otherwise never get
/// a warm start in oam.
fn store_pending_code_cache(tc: &mut v8::PinScope<'_, '_>) {
    let pending = match tc.get_slot_mut::<ModuleMap>() {
        Some(map) => std::mem::take(&mut map.pending_code_cache),
        None => return,
    };
    for (path, key) in pending {
        let Some(global) = tc
            .get_slot::<ModuleMap>()
            .and_then(|map| map.by_path.get(&path).cloned())
        else {
            continue;
        };
        let module = v8::Local::new(tc, &global);
        if let Some(cd) = module.get_unbound_module_script(tc).create_code_cache() {
            crate::code_cache::store(&key, &cd);
        }
    }
}

/// Write every pending bytecode entry now: `module.flushCompileCache()` and
/// `process.exit()`. The ESM list is drained like the post-evaluate store,
/// so the store that follows evaluation finds nothing left to write -- the
/// blob written here is a valid entry for its source, just without the
/// inner functions the rest of evaluation would have compiled. A CJS entry
/// is otherwise stored when its body returns; the ones whose body is still
/// running (the module calling `process.exit()`, and every module that
/// required it) are stored here too (see `cjs::flush_in_flight_code_cache`).
pub(crate) fn flush_code_cache(scope: &mut v8::PinScope<'_, '_>) {
    store_pending_code_cache(scope);
    crate::cjs::flush_in_flight_code_cache(scope);
}

// ------------------------------------------------------------- prefetch

/// Graph-prefetch off switch: `OAM_GRAPH_PREFETCH=0|off|false|no` falls back
/// to the strictly serial load path (one inline `host.load` per pop). On by
/// default. Read once; the env is fixed for a process lifetime.
fn prefetch_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("OAM_GRAPH_PREFETCH").as_deref(),
            Ok("0") | Ok("off") | Ok("false") | Ok("no")
        )
    })
}

/// One off-thread module preparation: everything the graph loop needs for a
/// path BEFORE V8 gets involved. Workers produce these; the loop consumes
/// them at pop time in place of the inline `host.load` + cache probe.
enum Prefetched {
    /// `host.load` succeeded; the bytecode-cache probe for that exact source
    /// rides along (the same gated `key_for` + `load` calls the inline path
    /// makes -- `key` is None when the cache is off, so `OAM_CODE_CACHE=0`
    /// skips the SHA-256 keying identically on both paths).
    Loaded {
        code: String,
        key: Option<crate::code_cache::CacheKey>,
        cached: Option<crate::code_cache::Loaded>,
    },
    /// `host.load` failed. Parked until the path is popped so the error is
    /// reported exactly where and when the serial loop would have reported
    /// it — an error for a path that is never popped (an earlier pop failed
    /// first) is dropped, matching serial behavior.
    Failed(Vec<Diagnostic>),
    /// The host panicked on the worker. Re-raised on the isolate thread at
    /// pop time, where the inline call would have panicked.
    Panicked(Box<dyn std::any::Any + Send>),
}

/// State shared between the graph loop and its prefetch workers.
#[derive(Default)]
struct PrefetchShared {
    state: Mutex<PrefetchState>,
    /// Wakes workers: a job was queued, or the loop is done (`closed`).
    work: Condvar,
    /// Wakes the graph loop: a result was parked.
    done: Condvar,
}

#[derive(Default)]
struct PrefetchState {
    queue: VecDeque<PathBuf>,
    results: HashMap<PathBuf, Prefetched>,
    closed: bool,
}

/// Lock that shrugs off poison: workers catch host panics before parking, so
/// a poisoned mutex can only mean a panic in this file's own bookkeeping —
/// the state is still coherent enough to shut down through, and refusing the
/// lock would just trade one panic for a deadlocked scope join.
fn prefetch_lock(shared: &PrefetchShared) -> std::sync::MutexGuard<'_, PrefetchState> {
    shared.state.lock().unwrap_or_else(|p| p.into_inner())
}

/// Worker loop: pull a path, run `host.load` + the bytecode-cache probe,
/// park the result. No V8 handle is touched here — `host.load` is fs + oxc,
/// and the cache probe is SHA-256 plus a disk/seed lookup.
fn prefetch_worker(
    host: &dyn ModuleHost,
    shared: &PrefetchShared,
    cache_root: &std::sync::Arc<Path>,
) {
    loop {
        let path = {
            let mut state = prefetch_lock(shared);
            loop {
                if let Some(path) = state.queue.pop_front() {
                    break path;
                }
                if state.closed {
                    return;
                }
                state = shared.work.wait(state).unwrap_or_else(|p| p.into_inner());
            }
        };
        // AssertUnwindSafe: the payload is re-raised at the consuming pop,
        // so nothing observes state the panic may have torn.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            host.load(&path).map(|code| {
                let key = crate::code_cache::enabled().then(|| {
                    crate::code_cache::key_for(
                        &code,
                        crate::code_cache::Kind::Module,
                        Arc::clone(cache_root),
                    )
                });
                let cached = key.as_ref().and_then(crate::code_cache::load);
                (code, key, cached)
            })
        }));
        let result = match outcome {
            Ok(Ok((code, key, cached))) => Prefetched::Loaded { code, key, cached },
            Ok(Err(diags)) => Prefetched::Failed(diags),
            Err(payload) => Prefetched::Panicked(payload),
        };
        prefetch_lock(shared).results.insert(path, result);
        shared.done.notify_all();
    }
}

/// Overlapped module preparation for [`load_module_graph`]: discovered import
/// paths are handed to a small worker pool that runs `host.load` (fs read +
/// transpile — thread-safe, no V8 handles) and the bytecode-cache probe ahead
/// of the loop, parking results the loop consumes at pop time. Cold-run cost
/// then tracks graph depth rather than module count. Scoped to ONE graph
/// load: workers spawn lazily (a graph with no prefetchable imports spawns
/// none) and exit when the loop finishes — Drop closes the queue,
/// `std::thread::scope` joins.
struct GraphPrefetcher<'scope, 'env> {
    scope: &'scope std::thread::Scope<'scope, 'env>,
    host: &'env dyn ModuleHost,
    shared: Arc<PrefetchShared>,
    /// Paths handed to the pool and not yet consumed: the dedupe set (a
    /// diamond import is loaded once) and the `take` guard (never block on a
    /// path that was not enqueued).
    requested: HashSet<PathBuf>,
    workers: usize,
    max_workers: usize,
    /// The isolate's bytecode cache root, read on the isolate thread when
    /// the graph load starts (workers cannot reach the isolate's slot). A
    /// CommonJS body the load runs can move the root (`enableCompileCache`),
    /// so compile_module drops a probe keyed under a root no longer in force
    /// and looks the source up again.
    cache_root: Arc<Path>,
}

impl<'scope, 'env> GraphPrefetcher<'scope, 'env> {
    fn new(
        scope: &'scope std::thread::Scope<'scope, 'env>,
        host: &'env dyn ModuleHost,
        cache_root: Arc<Path>,
    ) -> Self {
        // Small on purpose: transpile jobs are short and the isolate thread
        // consumes serially; more threads would just contend.
        let max_workers = if prefetch_enabled() {
            std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1)
                .min(4)
        } else {
            0
        };
        Self {
            scope,
            host,
            shared: Arc::default(),
            requested: HashSet::new(),
            workers: 0,
            max_workers,
            cache_root,
        }
    }

    /// Whether the pop-time branch for `path` is the `host.load` one — the
    /// only branch prefetch may front-run. Mirrors the loop's own branch
    /// conditions: virtual builtins, JSON modules and CJS interop all need
    /// the isolate and load inline.
    fn eligible(path: &Path) -> bool {
        if is_virtual_module(path) {
            return false;
        }
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            return false;
        }
        // A file node decides by its syntax is only known to be an ES module
        // once the isolate has tested it, so it is front-run on a guess: a
        // typeless project file an ES module imports is usually one, a
        // typeless file under node_modules usually CommonJS. A guess that
        // loses costs a read nobody takes (the CommonJS branch loads it).
        oam_loader::module_kind(path) != oam_loader::ModuleKind::Cjs
            || (oam_loader::kind_from_syntax(path)
                && !path.components().any(|c| c.as_os_str() == "node_modules"))
    }

    /// Hand `path` to the pool if it is eligible and not already requested.
    fn enqueue(&mut self, path: &Path) {
        if self.max_workers == 0 || self.requested.contains(path) || !Self::eligible(path) {
            return;
        }
        self.requested.insert(path.to_path_buf());
        prefetch_lock(&self.shared)
            .queue
            .push_back(path.to_path_buf());
        self.shared.work.notify_one();
        if self.workers < self.max_workers {
            self.workers += 1;
            let host = self.host;
            let shared = Arc::clone(&self.shared);
            let cache_root = Arc::clone(&self.cache_root);
            self.scope
                .spawn(move || prefetch_worker(host, &shared, &cache_root));
        }
    }

    /// The parked result for `path`, blocking until its worker finishes.
    /// `None` when the path was never enqueued (the caller loads inline —
    /// the entry, and anything `eligible` declined). Every requested path is
    /// eventually parked: at least one worker exists once anything is
    /// requested, and workers park every job they take, panics included.
    fn take(&mut self, path: &Path) -> Option<Prefetched> {
        if !self.requested.remove(path) {
            return None;
        }
        let mut state = prefetch_lock(&self.shared);
        loop {
            if let Some(result) = state.results.remove(path) {
                return Some(result);
            }
            state = self
                .shared
                .done
                .wait(state)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
}

impl Drop for GraphPrefetcher<'_, '_> {
    fn drop(&mut self) {
        let mut state = prefetch_lock(&self.shared);
        state.closed = true;
        // Still-queued paths will never be consumed (early error return);
        // drop them so workers exit instead of loading modules nobody pops.
        state.queue.clear();
        drop(state);
        self.shared.work.notify_all();
    }
}

/// Compile the module graph into the isolate's ModuleMap. Explicit worklist —
/// recursion would overflow the stack on deep (generated-code) import chains.
/// Discovery is breadth-first in import-declaration order (FIFO): CJS
/// modules execute eagerly at load, so discovery order is their observable
/// side-effect order — declaration order is what Node-shaped code expects.
/// What IS overlapped: `host.load` (fs read + transpile) and the bytecode-
/// cache probe for discovered-but-not-yet-popped paths run on a small worker
/// pool (see [`GraphPrefetcher`]); everything V8 stays on this thread.
fn load_module_graph(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    host: &dyn ModuleHost,
    entry: PathBuf,
    for_require: bool,
) -> Result<(), Vec<Diagnostic>> {
    load_module_graph_with(tc, host, entry, for_require, None)
}

/// [`load_module_graph`], and with `unrun` a load that runs no CommonJS
/// body: a CommonJS module not yet in the module map is put in `unrun`
/// instead of compiled, and stays a leaf of the walk. For the link check
/// after a CommonJS body of the entry graph threw ([`check_entry_graph`]).
fn load_module_graph_with(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    host: &dyn ModuleHost,
    entry: PathBuf,
    for_require: bool,
    unrun: Option<&mut HashSet<PathBuf>>,
) -> Result<(), Vec<Diagnostic>> {
    push_graph_load(tc, entry.clone(), for_require);
    // The prefetch pool borrows `host`, so it lives inside a thread scope:
    // workers spawn lazily as prefetchable imports are discovered, and the
    // scope joins them on every exit path (the prefetcher's Drop closes the
    // queue, error returns included).
    let cache_root = crate::code_cache::root_for(tc);
    let loaded = std::thread::scope(|scope| {
        let mut prefetch = GraphPrefetcher::new(scope, host, cache_root);
        load_module_graph_overlapped(tc, host, entry, &mut prefetch, unrun)
    });
    pop_graph_load(tc);
    loaded
}

/// Push a load of `entry` on the [`GraphLoads`] stack.
fn push_graph_load(scope: &mut v8::PinScope<'_, '_>, entry: PathBuf, for_require: bool) {
    if scope.get_slot::<GraphLoads>().is_none() {
        scope.set_slot(GraphLoads::default());
    }
    scope
        .get_slot_mut::<GraphLoads>()
        .expect("graph loads installed")
        .0
        .push(GraphLoad {
            entry,
            for_require,
            executing_cjs: None,
            evaluating_memo: None,
        });
}

/// Pop the innermost load [`push_graph_load`] pushed.
fn pop_graph_load(scope: &mut v8::PinScope<'_, '_>) {
    if let Some(loads) = scope.get_slot_mut::<GraphLoads>() {
        loads.0.pop();
    }
}

/// Set (or, with None, clear) the CommonJS dependency the innermost graph
/// load is running.
fn set_executing_cjs(scope: &mut v8::PinScope<'_, '_>, path: Option<PathBuf>) {
    if let Some(load) = scope
        .get_slot_mut::<GraphLoads>()
        .and_then(|loads| loads.0.last_mut())
    {
        load.executing_cjs = path;
    }
}

/// Whether the innermost graph load is one a `require()` started.
fn loading_for_require(scope: &mut v8::PinScope<'_, '_>) -> bool {
    scope
        .get_slot::<GraphLoads>()
        .and_then(|loads| loads.0.last())
        .is_some_and(|load| load.for_require)
}

/// The paths `path`'s imports resolved to, in source order, as the load that
/// compiled it recorded them. A path is absent when its edge was never
/// recorded (the load failed before reaching it).
fn recorded_imports(
    scope: &mut v8::PinScope<'_, '_>,
    path: &Path,
    module: v8::Local<'_, v8::Module>,
) -> Vec<(String, PathBuf)> {
    let requests = module.get_module_requests();
    let mut specifiers = Vec::with_capacity(requests.length());
    for i in 0..requests.length() {
        let Some(request) = requests
            .get(scope, i)
            .and_then(|r| v8::Local::<v8::ModuleRequest>::try_from(r).ok())
        else {
            continue;
        };
        specifiers.push(request.get_specifier().to_rust_string_lossy(scope));
    }
    let Some(map) = scope.get_slot::<ModuleMap>() else {
        return Vec::new();
    };
    specifiers
        .into_iter()
        .filter_map(|specifier| {
            let resolved = map
                .edges
                .get(&(path.to_path_buf(), specifier.clone()))?
                .clone();
            Some((specifier, resolved))
        })
        .collect()
}

/// The modules node would have in evaluation while each graph load on the
/// stack runs its CommonJS dependency: those V8 reports as evaluating, and,
/// for a load running one, the modules node's depth-first evaluation of that
/// load's graph has entered and not left when it reaches the dependency.
///
/// node runs a CommonJS dependency while the graph evaluates: V8 walks the
/// imports depth first, in source order, so at that point the modules on the
/// walk's path from the entry are evaluating, and so are the ones it already
/// finished that sit in a cycle with that path (a strongly connected
/// component leaves evaluation as a whole). oam runs the dependency while the
/// graph loads, before anything evaluates, so the walk is replayed here over
/// the imports the load has recorded so far. An import of a module the load
/// has not reached yet is a leaf to it, which is where the two can part: when
/// that module would itself have led to the dependency (a sibling import
/// discovered later), node has it evaluating and this does not.
fn evaluating_in_loads(scope: &mut v8::PinScope<'_, '_>) -> EvaluatingInLoads {
    let loads: Vec<(PathBuf, PathBuf)> = scope
        .get_slot::<GraphLoads>()
        .map(|loads| {
            loads
                .0
                .iter()
                .filter_map(|l| l.executing_cjs.clone().map(|c| (l.entry.clone(), c)))
                .collect()
        })
        .unwrap_or_default();
    // The imports of a module the walk would descend into: one compiled and
    // not yet evaluated (an evaluated or errored module is not re-entered).
    fn imports_of(scope: &mut v8::PinScope<'_, '_>, path: &Path) -> Vec<PathBuf> {
        let global = scope
            .get_slot::<ModuleMap>()
            .and_then(|map| map.by_path.get(path).cloned());
        let Some(global) = global else {
            return Vec::new();
        };
        let module = v8::Local::new(scope, &global);
        if matches!(
            module.get_status(),
            v8::ModuleStatus::Evaluated | v8::ModuleStatus::Errored
        ) {
            return Vec::new();
        }
        recorded_imports(scope, path, module)
            .into_iter()
            .map(|(_, resolved)| resolved)
            .collect()
    }
    let mut evaluating = HashSet::new();
    let mut all_visited = HashSet::new();
    for (entry, running) in loads {
        // Iterative depth-first walk; `on_path` is the walk's current path.
        let mut visited: HashSet<PathBuf> = HashSet::from([entry.clone()]);
        let mut children: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        let first = imports_of(scope, &entry);
        children.insert(entry.clone(), first.clone());
        let mut stack: Vec<(PathBuf, std::vec::IntoIter<PathBuf>)> =
            vec![(entry.clone(), first.into_iter())];
        let mut on_path: Option<Vec<PathBuf>> = None;
        if entry == running {
            on_path = Some(Vec::new());
        }
        while on_path.is_none() {
            let Some((_, next)) = stack.last_mut() else {
                break;
            };
            match next.next() {
                Some(child) => {
                    if child == running {
                        on_path = Some(stack.iter().map(|(p, _)| p.clone()).collect());
                    } else if visited.insert(child.clone()) {
                        let grandchildren = imports_of(scope, &child);
                        children.insert(child.clone(), grandchildren.clone());
                        stack.push((child, grandchildren.into_iter()));
                    }
                }
                None => {
                    stack.pop();
                }
            }
        }
        all_visited.extend(visited);
        let Some(on_path) = on_path else {
            continue;
        };
        // The finished modules that reach the path stay in evaluation with
        // it: everything that reaches the path over the recorded imports,
        // found by one breadth-first walk of the reversed edges.
        let mut importers: HashMap<&Path, Vec<&Path>> = HashMap::new();
        for (module, imports) in &children {
            for import in imports {
                importers
                    .entry(import.as_path())
                    .or_default()
                    .push(module.as_path());
            }
        }
        let mut held: HashSet<PathBuf> = on_path.iter().cloned().collect();
        let mut queue: VecDeque<PathBuf> = on_path.into_iter().collect();
        while let Some(module) = queue.pop_front() {
            for importer in importers.get(module.as_path()).into_iter().flatten() {
                if held.insert(importer.to_path_buf()) {
                    queue.push_back(importer.to_path_buf());
                }
            }
        }
        evaluating.extend(held);
    }
    EvaluatingInLoads {
        evaluating,
        visited: all_visited,
    }
}

/// Whether `path` is in [`evaluating_in_loads`], answered from the innermost
/// load's memo when it has one (see [`GraphLoad::evaluating_memo`]). For the
/// checks a load makes of its own imports ([`check_required_import`]), while
/// it is the innermost load and so the only one that can change the answer.
fn in_evaluation_by_loads(scope: &mut v8::PinScope<'_, '_>, path: &Path) -> bool {
    if let Some(memo) = scope
        .get_slot::<GraphLoads>()
        .and_then(|loads| loads.0.last())
        .and_then(|load| load.evaluating_memo.as_ref())
    {
        return memo.evaluating.contains(path);
    }
    let found = evaluating_in_loads(scope);
    let answer = found.evaluating.contains(path);
    if let Some(load) = scope
        .get_slot_mut::<GraphLoads>()
        .and_then(|loads| loads.0.last_mut())
    {
        load.evaluating_memo = Some(found);
    }
    answer
}

/// Drop the innermost load's [`evaluating_in_loads`] memo -- all of it, or,
/// with `compiled`, only when the walk read that module (whose imports a
/// compile has just recorded).
fn invalidate_evaluating_memo(scope: &mut v8::PinScope<'_, '_>, compiled: Option<&Path>) {
    if let Some(load) = scope
        .get_slot_mut::<GraphLoads>()
        .and_then(|loads| loads.0.last_mut())
    {
        let stale = match (&load.evaluating_memo, compiled) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(memo), Some(path)) => memo.visited.contains(path),
        };
        if stale {
            load.evaluating_memo = None;
        }
    }
}

/// node's refusals for an import inside a graph a `require()` loads
/// (getModuleJobForRequire): of a CommonJS module whose body is running, and
/// of an ES module in evaluation. `importer` imports `specifier`, which
/// resolved to `resolved`. Both are ERR_REQUIRE_CYCLE_MODULE, worded with the
/// specifier as written and the importer's path.
fn check_required_import(
    scope: &mut v8::PinScope<'_, '_>,
    importer: &Path,
    specifier: &str,
    resolved: &Path,
) -> Result<(), Vec<Diagnostic>> {
    if !loading_for_require(scope) {
        return Ok(());
    }
    if crate::cjs::is_executing(scope, resolved) {
        return Err(rt_diag(
            REQUIRE_CYCLE_CODE,
            format!(
                "Cannot import CommonJS Module {specifier} in a cycle. (from {})",
                importer.display()
            ),
        ));
    }
    let global = scope
        .get_slot::<ModuleMap>()
        .and_then(|map| map.by_path.get(resolved).cloned());
    let Some(global) = global else {
        return Ok(());
    };
    let status = v8::Local::new(scope, &global).get_status();
    let in_evaluation = match status {
        v8::ModuleStatus::Evaluating => true,
        v8::ModuleStatus::Evaluated | v8::ModuleStatus::Errored => false,
        _ => in_evaluation_by_loads(scope, resolved),
    };
    if in_evaluation {
        return Err(rt_diag(
            REQUIRE_CYCLE_CODE,
            format!(
                "Cannot import Module {specifier} in a cycle. (from {})",
                importer.display()
            ),
        ));
    }
    Ok(())
}

/// The worklist loop behind [`load_module_graph`], with `prefetch` running
/// `host.load` + the bytecode-cache probe ahead of the pops. V8 compile /
/// instantiate stays here, on the isolate thread.
fn load_module_graph_overlapped(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    host: &dyn ModuleHost,
    entry: PathBuf,
    prefetch: &mut GraphPrefetcher<'_, '_>,
    mut unrun: Option<&mut HashSet<PathBuf>>,
) -> Result<(), Vec<Diagnostic>> {
    let mut work = VecDeque::from([entry]);
    let mut seen: HashSet<PathBuf> = HashSet::new();
    while let Some(path) = work.pop_front() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let present = tc
            .get_slot::<ModuleMap>()
            .expect("module map installed")
            .by_path
            .get(&path)
            .cloned();
        if let Some(present) = present {
            // Compiled by an earlier load, whose recorded imports stand. One
            // not yet instantiated may belong to a load still on the stack --
            // a `require()` from a CommonJS dependency it is running -- whose
            // worklist still holds that module's imports unloaded, or to an
            // `import()` whose promise jobs are still loading its graph; this
            // load needs them now, so it walks on through the recorded edges.
            // (An instantiated module's graph is complete.)
            let module = v8::Local::new(tc, &present);
            if module.get_status() == v8::ModuleStatus::Uninstantiated {
                let recorded = recorded_imports(tc, &path, module);
                if recorded.len() < module.get_module_requests().length() {
                    // An import with no edge: the load that compiled the
                    // module failed on it (a specifier that did not
                    // resolve). Resolve them all again, so this load fails
                    // the same way -- or, if the file has appeared since,
                    // goes on -- instead of reaching instantiation with an
                    // edge the resolve callback cannot find.
                    resolve_imports(tc, host, &path, module, prefetch, &mut work)?;
                    continue;
                }
                for (specifier, resolved) in recorded {
                    check_required_import(tc, &path, &specifier, &resolved)?;
                    if !tc
                        .get_slot::<ModuleMap>()
                        .expect("module map installed")
                        .by_path
                        .contains_key(&resolved)
                    {
                        prefetch.enqueue(&resolved);
                    }
                    work.push_back(resolved);
                }
            }
            continue;
        }

        if let Some(unrun) = unrun.as_deref_mut()
            && runs_as_commonjs(tc, &path)
        {
            unrun.insert(path);
            continue;
        }
        compile_module(tc, host, &path, Some(&mut *prefetch), true)?;
        let module = {
            let map = tc.get_slot::<ModuleMap>().expect("module map installed");
            let global = map.by_path.get(&path).expect("just compiled").clone();
            v8::Local::new(tc, &global)
        };
        invalidate_evaluating_memo(tc, Some(&path));
        resolve_imports(tc, host, &path, module, prefetch, &mut work)?;
    }
    Ok(())
}

/// Resolve every import of `module` (compiled from `path`), record each edge
/// for the resolve callback, and queue the resolved paths on `work`. A
/// resolve failure is also kept in [`UnresolvedDuringLoad`].
fn resolve_imports(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    host: &dyn ModuleHost,
    path: &Path,
    module: v8::Local<'_, v8::Module>,
    prefetch: &mut GraphPrefetcher<'_, '_>,
    work: &mut VecDeque<PathBuf>,
) -> Result<(), Vec<Diagnostic>> {
    let requests = module.get_module_requests();
    for i in 0..requests.length() {
        let request = requests.get(tc, i).expect("module request index in range");
        let request = v8::Local::<v8::ModuleRequest>::try_from(request)
            .expect("module request entry is a ModuleRequest");
        let specifier = request.get_specifier().to_rust_string_lossy(tc);

        // Import attributes: [key, value, source_offset] triples. The
        // only supported attribute is type, and the only supported
        // type is json; an unsupported type VALUE is an error. A key
        // other than type is ignored -- a leniency: the import-attributes
        // spec, and node (ERR_IMPORT_ATTRIBUTE_UNSUPPORTED), reject it.
        let typed_json = match import_type(tc, request.get_import_attributes(), 3) {
            None => false,
            Some(value) if value == "json" => true,
            Some(value) => {
                return Err(rt_diag(
                    "OAM-MOD0003",
                    format!(
                        "{}: import of '{specifier}' declares type \"{value}\" — \
                         the only supported import-attribute type is \"json\"",
                        path.display()
                    ),
                ));
            }
        };

        let resolved = host.resolve(&specifier, path).inspect_err(|_| {
            tc.set_slot(UnresolvedDuringLoad(Some((
                specifier.clone(),
                path.to_path_buf(),
            ))));
        })?;
        if typed_json && resolved.extension().and_then(|e| e.to_str()) != Some("json") {
            return Err(rt_diag(
                "OAM-MOD0003",
                format!(
                    "{}: '{specifier}' is imported with type \"json\" but resolves to {} \
                     (only .json files load as JSON modules today)",
                    path.display(),
                    resolved.display()
                ),
            ));
        }
        // module_key returns a virtual builtin path (`node:fs`) as it is,
        // and keys everything else as a file.
        let resolved = module_key(&resolved).map_err(|e| {
            rt_diag(
                "OAM-RT0002",
                format!("bad resolved path {}: {e}", resolved.display()),
            )
        })?;
        tc.get_slot_mut::<ModuleMap>()
            .expect("module map installed")
            .edges
            .insert((path.to_path_buf(), specifier.clone()), resolved.clone());
        check_required_import(tc, path, &specifier, &resolved)?;
        // Paths already in the map pop straight into the `continue`
        // above; don't load them ahead either (dyn-import re-entry,
        // diamonds resolved by an earlier pop).
        if !tc
            .get_slot::<ModuleMap>()
            .expect("module map installed")
            .by_path
            .contains_key(&resolved)
        {
            prefetch.enqueue(&resolved);
        }
        work.push_back(resolved);
    }
    Ok(())
}

/// Whether [`compile_module`] runs the file at `path` as CommonJS: not a
/// virtual module (`node:`, `oam:`) nor JSON, and CommonJS by oam's module
/// kind -- unless a `require()` is loading it as an ES module: a typeless
/// file inside node_modules, which oam takes for CommonJS, that the
/// require() already compiled as CommonJS and found module syntax in
/// (node's detection). Running it as CommonJS then would answer from the
/// placeholder `require.cache` entry the require() made and build a facade
/// around its empty exports.
fn runs_as_commonjs(scope: &mut v8::PinScope<'_, '_>, path: &Path) -> bool {
    !is_virtual_module(path)
        && path.extension().and_then(|e| e.to_str()) != Some("json")
        && oam_loader::module_kind(path) == oam_loader::ModuleKind::Cjs
        && !crate::cjs::is_requiring_esm(scope, path)
}

/// The ES module source for `path`: the load the pool parked for it, with
/// the worker's bytecode-cache probe left in `probe`, or `host.load` inline
/// when the path was never handed to the pool. Taking the parked load waits
/// for its worker, so the host is never asked for one path twice at once.
fn prefetched_or_load(
    prefetch: Option<&mut GraphPrefetcher<'_, '_>>,
    host: &dyn ModuleHost,
    path: &Path,
    probe: &mut Option<(
        Option<crate::code_cache::CacheKey>,
        Option<crate::code_cache::Loaded>,
    )>,
) -> Result<String, Vec<Diagnostic>> {
    match prefetch.and_then(|prefetch| prefetch.take(path)) {
        // A parked Err surfaces HERE — when the path is popped, not
        // when the worker hit it — so error content and ordering are
        // byte-identical to the inline call below.
        Some(Prefetched::Loaded { code, key, cached }) => {
            *probe = Some((key, cached));
            Ok(code)
        }
        Some(Prefetched::Failed(diags)) => Err(diags),
        Some(Prefetched::Panicked(payload)) => std::panic::resume_unwind(payload),
        None => host.load(path),
    }
}

/// Compile the module at `path` (not yet in the module map) and register it:
/// an ES module from its source, a builtin, JSON or CommonJS file as a facade
/// over its exports -- which runs a CommonJS file, then and there. Its
/// requests are left for the caller: the graph loader resolves and loads them
/// next, and import() links them in its own jobs (js/esm_loader.js).
/// `prefetch` hands over a source the pool already loaded; `tick_point` runs
/// the ticks and microtasks a CommonJS body queued, as node does after one.
fn compile_module(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    host: &dyn ModuleHost,
    path: &Path,
    mut prefetch: Option<&mut GraphPrefetcher<'_, '_>>,
    tick_point: bool,
) -> Result<(), Vec<Diagnostic>> {
    // Virtual modules (node builtins + oam: runtime modules):
    // instantiate via the snapshot registry, compile a facade module
    // under the virtual path. Registry keys are stripped for node:
    // ("fs") and full for oam: ("oam:test").
    let builtin = path.to_str().and_then(|s| {
        if let Some(stripped) = s.strip_prefix("node:") {
            Some(stripped.to_string())
        } else if s.starts_with("oam:") {
            Some(s.to_string())
        } else {
            None
        }
    });
    // CJS files take the interop path: execute eagerly through the
    // require machinery, then compile a generated ESM facade (real
    // runtime export names) as the module at this path. JSON files
    // ride the same branch when they arrive via npm resolution.
    let is_json = path.extension().and_then(|e| e.to_str()) == Some("json");
    // Set when the pool loaded this path: the worker's cache probe
    // (key + blob) rides along so nothing is hashed or read twice.
    let mut prefetched = None;
    let code = if let Some(name) = builtin {
        let Some(exports) = crate::cjs::get_builtin(tc, &name) else {
            return Err(vec![catch_to_diagnostic(tc, &path.to_string_lossy())]);
        };
        crate::cjs::builtin_facade_source(tc, &name, exports)
    } else if is_json {
        // JSON modules: parsed once through the CJS json loader (same
        // cache require() uses), exposed via the facade — default is
        // the parsed value; top-level keys are ALSO named exports, a
        // documented superset of Node's default-only shape (TS's
        // resolveJsonModule idiom expects the named form).
        let Some(exports) = crate::cjs::load_cjs(tc, path) else {
            return Err(vec![catch_to_diagnostic(tc, &path.to_string_lossy())]);
        };
        crate::cjs::facade_source(tc, path, exports, false)
    } else if runs_as_commonjs(tc, path) {
        if let Some((value, diagnostic)) = tc
            .get_slot::<ModuleMap>()
            .and_then(|map| map.failed_cjs.get(path))
            .map(|(value, diagnostic)| (value.clone(), diagnostic.clone()))
        {
            // Its body threw in an earlier load: that error again, the
            // body not run again (see ModuleMap::failed_cjs).
            tc.set_slot(CaughtDuringLoad(Some(value.clone())));
            tc.set_slot(CjsBodyThrew(Some((value, diagnostic.clone()))));
            return Err(vec![diagnostic]);
        }
        // Recorded for the duration of the body, so a `require()` of an
        // ES module from it can tell which of this graph's modules node
        // would have in evaluation (evaluating_in_loads).
        set_executing_cjs(tc, Some(path.to_path_buf()));
        let loaded = crate::cjs::load_cjs_or_detect(tc, path);
        set_executing_cjs(tc, None);
        // The body may have loaded and evaluated modules (a require() or
        // import() of its own), which the memo's walk read.
        invalidate_evaluating_memo(tc, None);
        match loaded {
            crate::cjs::CjsLoad::Exports(exports) => {
                // A tick point after the body, as after any CommonJS
                // module node runs -- but not when import() loads it:
                // that runs in a promise job, inside a microtask drain,
                // where node runs no tick (#397). Nor inside a graph a
                // `require()` loads: that runs inside the requiring
                // statement, and node's require never runs ticks or
                // promise jobs before it returns -- nor does a load
                // nested inside one.
                if tick_point && !inside_require(tc) {
                    if let Some(failure) = run_ticks_and_microtasks(tc) {
                        return Err(failure);
                    }
                    if let Some(failure) = drain_uncaught(tc) {
                        return Err(failure);
                    }
                }
                crate::cjs::facade_source(tc, path, exports, true)
            }
            // node decides the file by its syntax and it has module
            // syntax: an ES module, not run. node's
            // MODULE_TYPELESS_PACKAGE_JSON warning goes out, then it
            // loads as the module it is.
            crate::cjs::CjsLoad::Esm => {
                let wkey = module_key(path).unwrap_or_else(|_| path.to_path_buf());
                crate::cjs::warn_typeless_package_json(tc, &wkey);
                // The pool front-runs a typeless project file on the guess
                // that it is an ES module (GraphPrefetcher::eligible): this
                // is where that guess wins, so its load is taken here.
                prefetched_or_load(prefetch.as_deref_mut(), host, path, &mut prefetched)?
            }
            crate::cjs::CjsLoad::Threw => {
                let caught = tc.exception().map(|value| v8::Global::new(tc, value));
                let diagnostic = catch_to_diagnostic(tc, &path.to_string_lossy());
                if let Some(value) = caught
                    && !tc.has_terminated()
                {
                    tc.set_slot(CjsBodyThrew(Some((value.clone(), diagnostic.clone()))));
                    tc.get_slot_mut::<ModuleMap>()
                        .expect("module map installed")
                        .failed_cjs
                        .insert(path.to_path_buf(), (value, diagnostic.clone()));
                }
                return Err(vec![diagnostic]);
            }
        }
    } else {
        prefetched_or_load(prefetch, host, path, &mut prefetched)?
    };
    let file = path.to_string_lossy().into_owned();

    let source_str = v8::String::new(tc, &code).ok_or_else(|| {
        rt_diag(
            "OAM-RT0001",
            format!("{file}: source too long for V8 string"),
        )
    })?;
    let name: v8::Local<v8::Value> = v8::String::new(tc, &file)
        .ok_or_else(|| rt_diag("OAM-RT0001", format!("{file}: path too long for V8 string")))?
        .into();
    let origin = v8::ScriptOrigin::new(
        tc, name, 0, 0, false, 0, None, false, false, /* is_module */ true, None,
    );
    // V8 bytecode cache (B3b): consume a stored blob for this module
    // source if present (skips parse + top-level compile), else compile
    // fresh. Keyed by source + V8 version + oam format, so a foreign blob
    // is never deserialized here; V8's rejected() guards a stale one. The
    // key is computed once and kept for the post-evaluate store. `cached`
    // is held across the compile because CachedData borrows it
    // (BufferNotOwned). Applies to every module source -- real ESM files
    // AND the generated builtin/CJS/JSON facades, all of which are
    // deterministic for a given source string (a different facade is a
    // different key, hence a miss, never a wrong hit).
    // A prefetched probe was keyed under the root current when the graph
    // load began; a CommonJS body this load ran since (compile_module runs
    // them in place) may have moved it with `enableCompileCache(dir)`.
    let root_now = crate::code_cache::enabled().then(|| crate::code_cache::root_for(tc));
    let prefetched = prefetched.filter(|(key, _)| match (key, &root_now) {
        (Some(key), Some(root)) => key.is_under(root),
        _ => true,
    });
    let (cache_key, cached) = match prefetched {
        // The pool already derived the key and probed the cache for this
        // exact source under the root still in force; reuse both.
        Some((key, cached)) => (key, cached),
        None => {
            // Root read at lookup and carried to the post-evaluate store in
            // the key (see code_cache::CacheKey).
            let key = root_now.map(|root| {
                crate::code_cache::key_for(&code, crate::code_cache::Kind::Module, root)
            });
            let cached = key.as_ref().and_then(crate::code_cache::load);
            (key, cached)
        }
    };
    let consuming = cached.is_some();
    let seeded = cached.as_ref().is_some_and(|c| c.seeded);
    let mut source = match cached {
        Some(ref c) => v8::script_compiler::Source::new_with_cached_data(
            source_str,
            Some(&origin),
            v8::script_compiler::CachedData::new(&c.bytes),
        ),
        None => v8::script_compiler::Source::new(source_str, Some(&origin)),
    };
    let compile_options = if consuming {
        v8::script_compiler::CompileOptions::ConsumeCodeCache
    } else {
        v8::script_compiler::CompileOptions::NoCompileOptions
    };

    let Some(module) = v8::script_compiler::compile_module2(
        tc,
        &mut source,
        compile_options,
        v8::script_compiler::NoCacheReason::NoReason,
    ) else {
        return Err(vec![catch_to_diagnostic(tc, &file)]);
    };

    // On a miss (or if V8 rejected a stale blob) remember the key: the
    // blob is produced AFTER the graph evaluates (store_pending_code_cache)
    // so it carries bytecode for the functions evaluation compiled, not
    // just the top level -- the same produce-after-run shape as the CJS
    // site. Nothing is serialized here. A rejected SEED is dropped AND
    // recorded on disk (tombstone) so neither a later load in this
    // process nor a later run of the same binary is handed the rejected
    // bytes again. A None key means the cache is off (OAM_CODE_CACHE=0),
    // which leaves no residual bookkeeping.
    let rejected = consuming
        && source
            .get_cached_data()
            .map(|cd| cd.rejected())
            .unwrap_or(true);
    if rejected
        && seeded
        && let Some(cache_key) = &cache_key
    {
        crate::code_cache::record_seed_rejection(cache_key);
    }
    let refresh_cache = !consuming || rejected;

    let hash = module.get_identity_hash();
    let global = v8::Global::new(tc, module);
    {
        let map = tc
            .get_slot_mut::<ModuleMap>()
            .expect("module map installed");
        map.by_path.insert(path.to_path_buf(), global);
        map.paths_by_hash
            .entry(hash)
            .or_default()
            .push(path.to_path_buf());
        if refresh_cache && let Some(cache_key) = cache_key {
            map.pending_code_cache.push((path.to_path_buf(), cache_key));
        }
    }
    Ok(())
}

/// V8 resolve callback: pure lookup of preload-recorded edges. Zero capture.
/// Identity-hash collisions are disambiguated by comparing module identity.
/// On a lookup miss (should be unreachable) we throw a named error so the
/// user never sees a bare "unknown exception".
fn resolve_module_callback<'s>(
    context: v8::Local<'s, v8::Context>,
    specifier: v8::Local<'s, v8::String>,
    _import_attributes: v8::Local<'s, v8::FixedArray>,
    referrer: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Module>> {
    // SAFETY: V8 calls this synchronously during instantiate_module with the
    // live `context` it is resolving in, so opening a callback scope on that
    // context is valid for the duration of the call.
    v8::callback_scope!(unsafe scope, context);
    let spec = specifier.to_rust_string_lossy(scope);

    // Identity-hash collisions: find the referrer's path by comparing module
    // identity among same-hash candidates. Slot borrows are cloned out before
    // any Local is created so they never overlap scope use.
    // A link check ([`check_entry_graph`]) links its own modules, over the
    // same edges.
    let checking = scope
        .get_slot::<LinkCheck>()
        .is_some_and(|check| !check.modules.is_empty());
    let candidates: Vec<(PathBuf, v8::Global<v8::Module>)> = {
        let (paths_by_hash, modules) = if checking {
            let check = scope.get_slot::<LinkCheck>()?;
            (&check.paths_by_hash, &check.modules)
        } else {
            let map = scope.get_slot::<ModuleMap>()?;
            (&map.paths_by_hash, &map.by_path)
        };
        let paths = paths_by_hash.get(&referrer.get_identity_hash())?;
        paths
            .iter()
            .filter_map(|p| modules.get(p).map(|g| (p.clone(), g.clone())))
            .collect()
    };
    let referrer_path = candidates.into_iter().find_map(|(path, global)| {
        let module = v8::Local::new(scope, &global);
        (module == referrer).then_some(path)
    });

    let target: Option<v8::Global<v8::Module>> = referrer_path.and_then(|referrer_path| {
        let map = scope.get_slot::<ModuleMap>()?;
        let resolved = map.edges.get(&(referrer_path, spec.clone()))?;
        if checking {
            scope
                .get_slot::<LinkCheck>()?
                .modules
                .get(resolved)
                .cloned()
        } else {
            map.by_path.get(resolved).cloned()
        }
    });

    match target {
        Some(global) => Some(v8::Local::new(scope, &global)),
        None => {
            let message = v8::String::new(
                scope,
                &format!("oam internal: module edge not preloaded for specifier '{spec}'"),
            )
            .unwrap();
            let exception = v8::Exception::error(scope, message);
            scope.throw_exception(exception);
            None
        }
    }
}

// ---------------------------------------------------------------- import()
//
// import() runs node's loader chain (js/esm_loader.js): the hook below calls
// it and returns its promise, and every later step -- loading, linking,
// instantiating, evaluating -- runs in the promise jobs that chain queues, in
// the importer's microtask drain, through the ops here (#397). Nothing in
// this section runs a checkpoint or a tick: the importer's frame is on the
// stack during the hook, and the jobs run inside a drain.

/// The import() entry of js/esm_loader.js, taken off the global at runtime
/// construction ([`install_dynamic_import`]) so user code cannot reach or
/// replace it.
struct DynamicImportHook(v8::Global<v8::Function>);

/// A distinct number per module map, so js/esm_loader.js drops its job
/// cache when a run starts a new map. Counted from 1: 0 is what
/// `ops.generation()` answers when the isolate has no map, and must never
/// be a map's own number.
static MODULE_MAP_GENERATION: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

fn next_module_map_generation() -> u32 {
    MODULE_MAP_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Run `f` with the parked [`ModuleHost`], or return None when there is none
/// (the REPL, a timer the REPL runs, a test body). The reference lives only
/// for the call: the slot is read again on every op and every `require()` of
/// an ES module, never kept.
fn with_active_host<R>(
    scope: &mut v8::PinScope<'_, '_>,
    f: impl FnOnce(&mut v8::PinScope<'_, '_>, &dyn ModuleHost) -> R,
) -> Option<R> {
    let host_ptr = scope.get_slot::<ActiveHost>().and_then(|h| h.0)?;
    // SAFETY: a Some pointer is parked only for the length of an execute_*
    // call that borrows the host, and is cleared before any JS runs outside
    // one (see ActiveHost). This op is running JS-called code now, so the
    // execute_* call that parked the pointer is on the stack, and the host it
    // borrows is alive; the reference does not escape `f`.
    let host: &dyn ModuleHost = unsafe { &*host_ptr };
    Some(f(scope, host))
}

fn throw_dyn_error(scope: &mut v8::PinScope<'_, '_>, message: &str) {
    let text = v8::String::new(scope, message).unwrap_or_else(|| v8::String::empty(scope));
    let exception = v8::Exception::error(scope, text);
    scope.throw_exception(exception);
}

fn not_wired_up(spec: &str) -> String {
    format!(
        "oam: dynamic import('{spec}') is not wired up on this entry path \
         (no module host is active here: the REPL and `oam test` bodies, and \
         the timers and op callbacks they schedule, run without one)"
    )
}

/// The module at `path` in this run's module map.
fn dyn_module<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    path: &Path,
) -> Option<v8::Local<'s, v8::Module>> {
    let global = scope.get_slot::<ModuleMap>()?.by_path.get(path)?.clone();
    Some(v8::Local::new(scope, &global))
}

fn arg_path(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> PathBuf {
    PathBuf::from(args.get(index).to_rust_string_lossy(scope))
}

/// The "type" import attribute of a module request or an import() call
/// (`[key, value, source offset]` triples for a request, `[key, value]` pairs
/// for a call), or None. Other keys are ignored on both paths, where node
/// rejects them (see the comment in [`resolve_imports`]).
fn import_type(
    scope: &mut v8::PinScope<'_, '_>,
    attributes: v8::Local<'_, v8::FixedArray>,
    stride: usize,
) -> Option<String> {
    let mut index = 0;
    while index + 1 < attributes.length() {
        let text = |scope: &mut v8::PinScope<'_, '_>, at: usize| {
            attributes
                .get(scope, at)
                .and_then(|d| v8::Local::<v8::Value>::try_from(d).ok())
                .and_then(|v| v.to_string(scope))
                .map(|s| s.to_rust_string_lossy(scope))
                .unwrap_or_default()
        };
        if text(scope, index) == "type" {
            return Some(text(scope, index + 1));
        }
        index += stride;
    }
    None
}

/// `ops.generation()`: this run's module map.
fn op_dyn_generation(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let generation = scope.get_slot::<ModuleMap>().map_or(0, |m| m.generation);
    rv.set(v8::Integer::new_from_unsigned(scope, generation).into());
}

/// `ops.resolve(specifier, referrer)`: the module's key in the module map (a
/// path, or `node:` / `oam:` for a builtin), or a throw. Inside the import()
/// call itself, as node resolves.
fn op_dyn_resolve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let spec = args.get(0).to_rust_string_lossy(scope);
    let referrer = arg_path(scope, &args, 1);
    let resolved = with_active_host(scope, |_, host| host.resolve(&spec, &referrer));
    let resolved = match resolved {
        None => return throw_dyn_error(scope, &not_wired_up(&spec)),
        Some(Err(diags)) => {
            let msg = diags
                .first()
                .map(|d| format!("{}: {}", d.code, d.message))
                .unwrap_or_else(|| format!("cannot resolve '{spec}'"));
            return throw_dyn_error(scope, &format!("oam: dynamic import('{spec}'): {msg}"));
        }
        Some(Ok(path)) => path,
    };
    // module_key returns a virtual builtin path (`node:fs`) as it is, and
    // keys everything else as a file.
    let key = match module_key(&resolved) {
        Ok(key) => key,
        Err(e) => {
            return throw_dyn_error(
                scope,
                &format!(
                    "oam: dynamic import('{spec}'): bad resolved path {}: {e}",
                    resolved.display()
                ),
            );
        }
    };
    let text =
        v8::String::new(scope, &key.to_string_lossy()).unwrap_or_else(|| v8::String::empty(scope));
    rv.set(text.into());
}

/// `ops.checkType(path, type, specifier)`: throw unless the import()'s
/// "type" attribute fits the module at `path` -- none, or "json" for a .json
/// file. node validates in its load, which every import() whose (path, type)
/// pair has no module job yet reaches, so the loader calls this on each such
/// miss: a module already loaded under another type is checked too.
fn op_dyn_check_type(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    let declared = args.get(1);
    if declared.is_undefined() {
        return;
    }
    let value = declared.to_rust_string_lossy(scope);
    let spec = args.get(2).to_rust_string_lossy(scope);
    if value != "json" {
        return throw_dyn_error(
            scope,
            &format!(
                "oam: dynamic import('{spec}') declares type \"{value}\" \
                 — the only supported import-attribute type is \"json\""
            ),
        );
    }
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        throw_dyn_error(
            scope,
            &format!(
                "oam: dynamic import('{spec}') is imported with type \"json\" \
                 but resolves to {} (only .json files load as JSON modules today)",
                path.display()
            ),
        );
    }
}

/// `ops.load(path, specifier)`: load and translate one module into the
/// module map (node's load + translate); `ops.checkType` has run first. A
/// CommonJS file runs here (see compile_module). Throws on failure.
fn op_dyn_load(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    let spec = args.get(1).to_rust_string_lossy(scope);
    // Already compiled: by an earlier load, or by a require() whose graph
    // then failed, which left it uninstantiated; its job links it afresh.
    if dyn_module(scope, &path).is_some() {
        return;
    }
    let loaded = with_active_host(scope, |scope, host| {
        v8::tc_scope!(let tc, scope);
        // A module that fails to load here only rejects the import()
        // promise, so the throw compile_module noted as the run's fatal
        // error is not one (#399 review): a worker that catches it must not
        // later hand its parent this error in place of the one that ends
        // its run.
        let noted_before = tc
            .get_slot::<FatalThrown>()
            .is_some_and(|noted| noted.0.is_some());
        tc.set_slot(CaughtDuringLoad(None));
        // A load of its own on the graph-load stack, so a CommonJS body this
        // runs is recorded against it (set_executing_cjs), not against a
        // load further out, and a require() inside that body walks no graph
        // this load does not have. Not one a require() started: import()
        // jobs never run inside one.
        push_graph_load(tc, path.clone(), false);
        let loaded = compile_module(tc, host, &path, None, false);
        pop_graph_load(tc);
        match loaded {
            Ok(()) => Ok(()),
            Err(diags) => {
                if !noted_before && let Some(noted) = tc.get_slot_mut::<FatalThrown>() {
                    noted.0 = None;
                }
                store_pending_code_cache(tc);
                let caught = tc
                    .get_slot_mut::<CaughtDuringLoad>()
                    .and_then(|c| c.0.take());
                Err((diags, caught))
            }
        }
    });
    match loaded {
        None => throw_dyn_error(scope, &not_wired_up(&spec)),
        // The load caught a JS value -- a CommonJS body's throw, a syntax
        // error -- which is what node's import() rejects with. A CommonJS
        // body's throw is replayed on a later load (ModuleMap::failed_cjs),
        // so a second import() rejects with the same object, as node's does.
        Some(Err((diags, Some(caught))))
            if diags.first().is_some_and(|d| d.code == "OAM-RT0001") =>
        {
            let caught = v8::Local::new(scope, &caught);
            scope.throw_exception(caught);
        }
        Some(Err((diags, _))) => {
            let msg = if diags.is_empty() {
                format!("failed to load '{spec}'")
            } else {
                diags
                    .iter()
                    .map(|d| format!("{}: {}", d.code, d.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            throw_dyn_error(scope, &format!("oam: dynamic import('{spec}'): {msg}"));
        }
        Some(Ok(())) => {}
    }
}

/// `ops.requests(path)`: the module's requests, `[specifier, type, ...]`
/// (type undefined when the request declares none).
fn op_dyn_requests(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    let Some(module) = dyn_module(scope, &path) else {
        return throw_dyn_error(
            scope,
            &format!("oam internal: {} is not loaded", path.display()),
        );
    };
    let requests = module.get_module_requests();
    let mut out: Vec<v8::Local<v8::Value>> = Vec::new();
    for i in 0..requests.length() {
        let Some(request) = requests
            .get(scope, i)
            .and_then(|r| v8::Local::<v8::ModuleRequest>::try_from(r).ok())
        else {
            continue;
        };
        out.push(request.get_specifier().into());
        let declared = import_type(scope, request.get_import_attributes(), 3);
        out.push(match declared {
            Some(value) => v8::String::new(scope, &value)
                .unwrap_or_else(|| v8::String::empty(scope))
                .into(),
            None => v8::undefined(scope).into(),
        });
    }
    rv.set(v8::Array::new_with_elements(scope, &out).into());
}

/// The strings of a JS array argument.
fn arg_strings(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> Vec<String> {
    let Ok(array) = v8::Local::<v8::Array>::try_from(args.get(index)) else {
        return Vec::new();
    };
    (0..array.length())
        .filter_map(|i| array.get_index(scope, i))
        .map(|v| v.to_rust_string_lossy(scope))
        .collect()
}

/// `ops.link(path, specifiers, paths)`: record which module each request
/// names, for the resolve callback instantiation uses (node's
/// `module.link(modules)`).
fn op_dyn_link(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    let specifiers = arg_strings(scope, &args, 1);
    let targets = arg_strings(scope, &args, 2);
    if let Some(map) = scope.get_slot_mut::<ModuleMap>() {
        for (specifier, target) in specifiers.into_iter().zip(targets) {
            map.edges
                .insert((path.clone(), specifier), PathBuf::from(target));
        }
    }
}

/// Throw (again) on `scope` what a TryCatch caught, or `fallback`.
fn rethrow_caught(
    scope: &mut v8::PinScope<'_, '_>,
    caught: Option<v8::Global<v8::Value>>,
    fallback: &str,
) {
    match caught {
        Some(exception) => {
            let exception = v8::Local::new(scope, &exception);
            scope.throw_exception(exception);
        }
        None => throw_dyn_error(scope, fallback),
    }
}

/// `ops.instantiate(path)`: link the graph in V8; throws its SyntaxError.
fn op_dyn_instantiate(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    let Some(module) = dyn_module(scope, &path) else {
        return throw_dyn_error(
            scope,
            &format!("oam internal: {} is not loaded", path.display()),
        );
    };
    // Instantiate only from a fresh module; one already linked (the static
    // graph's, or this loader's from an earlier import) is left as it is.
    if module.get_status() != v8::ModuleStatus::Uninstantiated {
        return;
    }
    let failed = {
        v8::tc_scope!(let tc, scope);
        if module.instantiate_module(tc, resolve_module_callback) == Some(true) {
            None
        } else {
            let caught = tc.exception().map(|e| v8::Global::new(tc, e));
            store_pending_code_cache(tc);
            Some(caught)
        }
    };
    if let Some(caught) = failed {
        rethrow_caught(
            scope,
            caught,
            &format!("oam: import of {}: instantiation failed", path.display()),
        );
    }
}

/// `ops.evaluate(path)`: V8's evaluation promise for the module (its
/// top-level await, already settled for a synchronous graph).
fn op_dyn_evaluate(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    let Some(module) = dyn_module(scope, &path) else {
        return throw_dyn_error(
            scope,
            &format!("oam internal: {} is not loaded", path.display()),
        );
    };
    match module.get_status() {
        // V8 CHECK-fails evaluating a module before it is linked, or while
        // its own body is running. Neither reaches here: a job runs between
        // module bodies, never inside one, and run() instantiates first.
        v8::ModuleStatus::Uninstantiated | v8::ModuleStatus::Instantiating => {
            return throw_dyn_error(
                scope,
                &format!(
                    "oam internal: import of {}: module is not linked",
                    path.display()
                ),
            );
        }
        v8::ModuleStatus::Evaluating => {
            return throw_dyn_error(
                scope,
                &format!(
                    "oam internal: import of {}: module is still evaluating",
                    path.display()
                ),
            );
        }
        _ => {}
    }
    let evaluated = {
        v8::tc_scope!(let tc, scope);
        let value = module.evaluate(tc);
        // Bytecode for the freshly compiled subgraph is produced right after
        // evaluate, on both arms (see store_pending_code_cache); the caught
        // value is read first so the TryCatch is consulted before any further
        // V8 call.
        let outcome = match value {
            Some(value) => Ok(v8::Global::new(tc, value)),
            None => Err(tc.exception().map(|e| v8::Global::new(tc, e))),
        };
        store_pending_code_cache(tc);
        outcome
    };
    match evaluated {
        Ok(value) => {
            let value = v8::Local::new(scope, &value);
            rv.set(value);
        }
        Err(caught) => rethrow_caught(
            scope,
            caught,
            &format!("oam: import of {}: evaluation failed", path.display()),
        ),
    }
}

/// `ops.namespace(path)`: the module's namespace object.
fn op_dyn_namespace(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    match dyn_module(scope, &path) {
        Some(module)
            if !matches!(
                module.get_status(),
                v8::ModuleStatus::Uninstantiated | v8::ModuleStatus::Instantiating
            ) =>
        {
            rv.set(module.get_module_namespace());
        }
        _ => throw_dyn_error(
            scope,
            &format!(
                "oam internal: import of {}: module is not linked",
                path.display()
            ),
        ),
    }
}

/// Why a `require()` of an ES module failed, carried out of its TryCatch
/// scope as scope-independent values.
enum RequireFailure {
    /// Rethrow this value: the module's own throw, or one a CommonJS
    /// dependency or the compile of its graph raised.
    Throw(v8::Global<v8::Value>),
    /// node's coded error `code` (crate::cjs::throw_node_error) from these
    /// arguments.
    Node {
        code: &'static str,
        args: Vec<String>,
    },
    /// An oam-side failure with no JS value behind it (a module that cannot
    /// be resolved or read): an Error carrying the diagnostic's code.
    Diagnostic { code: String, message: String },
}

/// `require()` of the ES module at `key` (a module key) from `parent` (the
/// requiring module's filename): node's importSyncForRequire and
/// ModuleJobSync.runSync (v22.22.2). The graph is loaded, instantiated and
/// evaluated synchronously, inside the requiring statement, and what
/// `require()` returns is chosen as loadESMFromCJS chooses it
/// ([`required_exports`]). It shares the module map with `import`, so a
/// module both load is evaluated once and its namespace is one object.
///
/// Refused, as node refuses them:
/// - a graph with a top-level await anywhere (`is_graph_async`, checked
///   after instantiation and before anything is evaluated):
///   ERR_REQUIRE_ASYNC_MODULE. The module stays instantiated, so `import()`
///   can still evaluate it;
/// - a module in evaluation, the requested one or one its graph imports
///   (V8's status, or for a graph whose CommonJS dependency is running the
///   replay in [`evaluating_in_loads`]), and a CommonJS module whose body is
///   running imported by the graph: ERR_REQUIRE_CYCLE_MODULE.
///
/// A module whose evaluation threw rethrows that same error on every later
/// `require()`. No promise jobs or ticks run: evaluation of a graph without
/// top-level await settles synchronously, as node's evaluateSync expects.
/// None: an exception is pending on `scope`.
pub(crate) fn require_esm(
    scope: &mut v8::PinScope<'_, '_>,
    key: &Path,
    parent: &str,
) -> Option<v8::Global<v8::Value>> {
    if scope.get_slot::<ModuleMap>().is_none() {
        scope.set_slot(ModuleMap {
            generation: next_module_map_generation(),
            ..ModuleMap::default()
        });
    }
    // The running entry's host, or -- on a path that parks none (the REPL,
    // a timer after the entry returned) -- a fresh one from the embedder's
    // factory, which reads modules the same way.
    let parked = with_active_host(scope, |scope, host| {
        v8::tc_scope!(let tc, scope);
        require_esm_sync(tc, host, key, parent)
    });
    let outcome = match parked {
        Some(outcome) => outcome,
        None => match crate::worker_host() {
            Some(host) => {
                v8::tc_scope!(let tc, scope);
                require_esm_sync(tc, &*host, key, parent)
            }
            None => {
                let message = format!(
                    "require() of ES Module {} from {parent}: no module host on this entry path",
                    key.display()
                );
                let text =
                    v8::String::new(scope, &message).unwrap_or_else(|| v8::String::empty(scope));
                let error = v8::Exception::error(scope, text);
                scope.throw_exception(error);
                return None;
            }
        },
    };
    match outcome {
        Ok(value) => Some(value),
        Err(RequireFailure::Throw(value)) => {
            let value = v8::Local::new(scope, &value);
            scope.throw_exception(value);
            None
        }
        Err(RequireFailure::Node { code, args }) => {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            crate::cjs::throw_node_error(scope, code, &args);
            None
        }
        Err(RequireFailure::Diagnostic { code, message }) => {
            let text = v8::String::new(scope, &message).unwrap_or_else(|| v8::String::empty(scope));
            let error = v8::Exception::error(scope, text);
            if let (Ok(object), Some(field), Some(value)) = (
                v8::Local::<v8::Object>::try_from(error),
                v8::String::new(scope, "code"),
                v8::String::new(scope, &code),
            ) {
                object.set(scope, field.into(), value.into());
            }
            scope.throw_exception(error);
            None
        }
    }
}

/// node's long-form cycle refusal, for a required module in evaluation.
fn require_cycle(key: &Path, parent: &str) -> RequireFailure {
    RequireFailure::Node {
        code: REQUIRE_CYCLE_CODE,
        args: vec![format!(
            "Cannot require() ES Module {} in a cycle. (from {parent}) A cycle involving \
             require(esm) is not allowed to maintain invariants mandated by the ECMAScript \
             specification. Try making at least part of the dependency in the graph lazily \
             loaded.",
            key.display()
        )],
    }
}

/// node's refusal of a graph with a top-level await (runSync, and
/// getNamespaceSync for a module an import() has already evaluated).
/// The message names the required file and node's require stack: the
/// requiring module, then each module that first required the one before
/// (v26.13.1).
fn require_async(scope: &mut v8::PinScope<'_, '_>, key: &Path, parent: &str) -> RequireFailure {
    let mut args = vec![key.to_string_lossy().into_owned()];
    args.extend(crate::cjs::require_stack(scope, parent));
    RequireFailure::Node {
        code: "ERR_REQUIRE_ASYNC_MODULE",
        args,
    }
}

/// Whether node's importSyncForRequire refuses a module it already holds as
/// an async graph: one instantiated or past it (evaluating, evaluated or
/// errored), whose graph has a top-level await.
fn refuses_async_graph(module: v8::Local<'_, v8::Module>) -> bool {
    matches!(
        module.get_status(),
        v8::ModuleStatus::Instantiated
            | v8::ModuleStatus::Evaluating
            | v8::ModuleStatus::Evaluated
            | v8::ModuleStatus::Errored
    ) && module.is_graph_async()
}

/// What `require()` returns for a module V8 reports as evaluated, as node's
/// getNamespaceSync decides it: a graph with a top-level await is refused
/// even once it has finished, and V8 reports one still part-way through its
/// await as evaluated too, so the test comes before anything is read from
/// the namespace (whose bindings may still be uninitialized).
fn evaluated_exports(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    key: &Path,
    parent: &str,
    module: v8::Local<'_, v8::Module>,
) -> Result<v8::Global<v8::Value>, RequireFailure> {
    if module.is_graph_async() {
        return Err(require_async(tc, key, parent));
    }
    required_exports(tc, key, module)
}

fn require_esm_sync(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    host: &dyn ModuleHost,
    key: &Path,
    parent: &str,
) -> Result<v8::Global<v8::Value>, RequireFailure> {
    if tc.get_slot::<RequireDepth>().is_none() {
        tc.set_slot(RequireDepth::default());
    }
    tc.get_slot_mut::<RequireDepth>()
        .expect("require depth installed")
        .0 += 1;
    // A graph that fails here only throws from the require() call, so a
    // throw its load noted as the run's fatal error is not one (#399, as
    // [`op_dyn_load`] has it): a worker that catches it must not later hand
    // its parent this error in place of the one that ends its run. One left
    // uncaught is noted again on the fatal path it takes.
    let noted_before = tc
        .get_slot::<FatalThrown>()
        .is_some_and(|noted| noted.0.is_some());
    let required = require_esm_sync_inner(tc, host, key, parent);
    if let Some(depth) = tc.get_slot_mut::<RequireDepth>() {
        depth.0 -= 1;
    }
    if required.is_err()
        && !noted_before
        && let Some(noted) = tc.get_slot_mut::<FatalThrown>()
    {
        noted.0 = None;
    }
    required
}

/// The module-not-found failures of a `require()` graph's load, as node's
/// ERR_MODULE_NOT_FOUND: a relative or absolute specifier names the file it
/// would have been (`Cannot find module '<path>' imported from <importer>`,
/// with the file URL as `url`), a bare one the package (`Cannot find package
/// '<name>' ...`). A bare specifier whose package was found but whose file
/// was not keeps oam's message, which says which candidates were tried, under
/// node's code.
fn module_not_found(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    diagnostic: Diagnostic,
) -> RequireFailure {
    let unresolved = tc
        .get_slot_mut::<UnresolvedDuringLoad>()
        .and_then(|u| u.0.take());
    let Some((specifier, importer)) = unresolved else {
        return RequireFailure::Diagnostic {
            code: "ERR_MODULE_NOT_FOUND".to_string(),
            message: diagnostic.message,
        };
    };
    let base = importer.to_string_lossy().into_owned();
    let relative = specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier == "."
        || specifier == "..";
    if relative || Path::new(&specifier).is_absolute() || specifier.starts_with('/') {
        let joined = importer
            .parent()
            .map(|dir| dir.join(&specifier))
            .unwrap_or_else(|| PathBuf::from(&specifier));
        // Lexically: the file does not exist, so there is nothing to
        // canonicalize against.
        let file = normalize_lexically(&joined);
        let url = path_to_file_url(&file);
        return RequireFailure::Node {
            code: "ERR_MODULE_NOT_FOUND",
            args: vec![file.to_string_lossy().into_owned(), base, url],
        };
    }
    if diagnostic.code == "OAM-MOD0002" && !specifier.contains(':') {
        let mut segments = specifier.split('/');
        let first = segments.next().unwrap_or_default();
        let package = match (first.starts_with('@'), segments.next()) {
            (true, Some(name)) => format!("{first}/{name}"),
            _ => first.to_string(),
        };
        return RequireFailure::Node {
            code: "ERR_MODULE_NOT_FOUND",
            args: vec![package, base],
        };
    }
    RequireFailure::Diagnostic {
        code: "ERR_MODULE_NOT_FOUND".to_string(),
        message: diagnostic.message,
    }
}

fn require_esm_sync_inner(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    host: &dyn ModuleHost,
    key: &Path,
    parent: &str,
) -> Result<v8::Global<v8::Value>, RequireFailure> {
    let compiled = |tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>| {
        tc.get_slot::<ModuleMap>()
            .and_then(|map| map.by_path.get(key).cloned())
    };
    // Already compiled -- by an import, an earlier require() that failed, or
    // a load still on the stack.
    if let Some(global) = compiled(tc) {
        let module = v8::Local::new(tc, &global);
        // node v26's importSyncForRequire tests an instantiated graph for a
        // top-level await before anything else, so a graph that threw after
        // its await, or is in evaluation, is ERR_REQUIRE_ASYNC_MODULE too, not
        // its error or the cycle refusal (measured on v26.13.1).
        if refuses_async_graph(module) {
            return Err(require_async(tc, key, parent));
        }
        match module.get_status() {
            v8::ModuleStatus::Evaluated => return evaluated_exports(tc, key, parent, module),
            v8::ModuleStatus::Errored => {
                return Err(RequireFailure::Throw(v8::Global::new(
                    tc,
                    module.get_exception(),
                )));
            }
            v8::ModuleStatus::Evaluating => return Err(require_cycle(key, parent)),
            _ => {
                // Fresh, not the memo: this runs from a CommonJS body in the
                // caller's load, where earlier require()s and import()s may
                // have evaluated modules the memo's walk read.
                if evaluating_in_loads(tc).evaluating.contains(key) {
                    return Err(require_cycle(key, parent));
                }
            }
        }
    }

    tc.set_slot(CaughtDuringLoad(None));
    tc.set_slot(UnresolvedDuringLoad(None));
    if let Err(diags) = load_module_graph(tc, host, key.to_path_buf(), true) {
        store_pending_code_cache(tc);
        let caught = tc
            .get_slot_mut::<CaughtDuringLoad>()
            .and_then(|c| c.0.take());
        let Some(first) = diags.into_iter().next() else {
            return Err(RequireFailure::Diagnostic {
                code: "OAM-RT0001".to_string(),
                message: format!("cannot load {}", key.display()),
            });
        };
        return Err(match caught {
            _ if first.code == REQUIRE_CYCLE_CODE => RequireFailure::Node {
                code: REQUIRE_CYCLE_CODE,
                args: vec![first.message],
            },
            // The load caught a JS value -- a CommonJS dependency's throw, a
            // compile error -- and that is what node's require() throws.
            Some(value) if first.code == "OAM-RT0001" => RequireFailure::Throw(value),
            _ if first.code == "OAM-MOD0001" || first.code == "OAM-MOD0002" => {
                module_not_found(tc, first)
            }
            _ => RequireFailure::Diagnostic {
                code: first.code,
                message: first.message,
            },
        });
    }
    let Some(global) = compiled(tc) else {
        return Err(RequireFailure::Diagnostic {
            code: "OAM-RT0001".to_string(),
            message: format!(
                "oam internal: require() loaded {} but did not register it",
                key.display()
            ),
        });
    };
    let module = v8::Local::new(tc, &global);
    // A CommonJS dependency the load ran may have required this module and
    // so settled it already.
    if refuses_async_graph(module) {
        return Err(require_async(tc, key, parent));
    }
    match module.get_status() {
        v8::ModuleStatus::Evaluated => return evaluated_exports(tc, key, parent, module),
        v8::ModuleStatus::Errored => {
            return Err(RequireFailure::Throw(v8::Global::new(
                tc,
                module.get_exception(),
            )));
        }
        v8::ModuleStatus::Evaluating => return Err(require_cycle(key, parent)),
        _ => {}
    }
    let caught = |tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
                  what: &str| {
        match tc.exception() {
            Some(value) => RequireFailure::Throw(v8::Global::new(tc, value)),
            None => RequireFailure::Diagnostic {
                code: "OAM-RT0001".to_string(),
                message: format!("require() of {}: {what} failed", key.display()),
            },
        }
    };
    if module.get_status() == v8::ModuleStatus::Uninstantiated
        && module.instantiate_module(tc, resolve_module_callback) != Some(true)
    {
        store_pending_code_cache(tc);
        return Err(caught(tc, "instantiation"));
    }
    // node's ModuleJobSync.runSync: instantiate, then refuse a graph with a
    // top-level await before running any of it.
    if module.is_graph_async() {
        return Err(require_async(tc, key, parent));
    }
    let Some(value) = module.evaluate(tc) else {
        store_pending_code_cache(tc);
        return Err(caught(tc, "evaluation"));
    };
    store_pending_code_cache(tc);
    let Ok(promise) = v8::Local::<v8::Promise>::try_from(value) else {
        return required_exports(tc, key, module);
    };
    // The evaluation promise is consumed here, so it is no one's unhandled
    // rejection.
    promise.mark_as_handled();
    match promise.state() {
        v8::PromiseState::Fulfilled => required_exports(tc, key, module),
        v8::PromiseState::Rejected => {
            forget_rejection(tc, promise);
            Err(RequireFailure::Throw(v8::Global::new(
                tc,
                promise.result(tc),
            )))
        }
        // Unreachable for a graph without top-level await, which settles
        // within evaluate().
        v8::PromiseState::Pending => Err(require_async(tc, key, parent)),
    }
}

/// Drop `promise` from the unhandled-rejection ledger: V8 reported it as
/// rejected with no handler while evaluate() ran, before anyone could attach
/// one, and the rejection is delivered as a throw instead.
fn forget_rejection(scope: &mut v8::PinScope<'_, '_>, promise: v8::Local<'_, v8::Promise>) {
    let entries: Vec<(usize, v8::Global<v8::Promise>)> = scope
        .get_slot::<RejectionLedger>()
        .map(|ledger| {
            ledger
                .unhandled
                .iter()
                .enumerate()
                .map(|(i, (g, _))| (i, g.clone()))
                .collect()
        })
        .unwrap_or_default();
    let matched = entries
        .into_iter()
        .find_map(|(i, global)| (v8::Local::new(scope, &global) == promise).then_some(i));
    if let Some(index) = matched
        && let Some(ledger) = scope.get_slot_mut::<RejectionLedger>()
    {
        ledger.unhandled.remove(index);
    }
}

/// What `require()` of an evaluated ES module returns (loadESMFromCJS): the
/// value of an export named `module.exports` when the module has one; else
/// the namespace itself when it has no default export, or an own
/// `__esModule` export; else -- a default export and no `__esModule` -- the
/// namespace of a facade module that re-exports everything and adds
/// `__esModule: true`, so code transpiled from ESM (`m.__esModule ?
/// m.default : m`) finds the default. The facade is node's
/// required_module_default_facade_source_string; its bindings stay live and
/// its namespace is a real one (Module tag, not extensible).
fn required_exports(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    key: &Path,
    module: v8::Local<'_, v8::Module>,
) -> Result<v8::Global<v8::Value>, RequireFailure> {
    let namespace = module.get_module_namespace();
    let Ok(object) = v8::Local::<v8::Object>::try_from(namespace) else {
        return Ok(v8::Global::new(tc, namespace));
    };
    let has_own = |tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
                   name: &str|
     -> Result<bool, RequireFailure> {
        let Some(name) = v8::String::new(tc, name) else {
            return Ok(false);
        };
        match object.has_own_property(tc, name.into()) {
            Some(has) => Ok(has),
            None => Err(match tc.exception() {
                Some(value) => RequireFailure::Throw(v8::Global::new(tc, value)),
                None => RequireFailure::Diagnostic {
                    code: "OAM-RT0001".to_string(),
                    message: format!("require() of {}: namespace read failed", key.display()),
                },
            }),
        }
    };
    if has_own(tc, "module.exports")? {
        let name = v8::String::new(tc, "module.exports").expect("short string");
        return match object.get(tc, name.into()) {
            Some(value) => Ok(v8::Global::new(tc, value)),
            None => Err(match tc.exception() {
                Some(value) => RequireFailure::Throw(v8::Global::new(tc, value)),
                None => RequireFailure::Diagnostic {
                    code: "OAM-RT0001".to_string(),
                    message: format!("require() of {}: namespace read failed", key.display()),
                },
            }),
        };
    }
    if !has_own(tc, "default")? || has_own(tc, "__esModule")? {
        return Ok(v8::Global::new(tc, namespace));
    }
    default_facade(tc, key).map(|facade| v8::Global::new(tc, facade))
}

/// Compile, link and evaluate a new default facade for the evaluated module
/// at `key` and return its namespace. node builds one per require() that
/// loads the module (createRequiredModuleFacade); require()'s cache is what
/// makes a repeated require() return the same object. The facade is
/// registered in the module map under a path no file can have, with its one
/// edge, `original`, recorded to `key`, so the ordinary resolve callback
/// links it.
fn default_facade<'s>(
    tc: &mut v8::PinnedRef<'s, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    key: &Path,
) -> Result<v8::Local<'s, v8::Value>, RequireFailure> {
    const SOURCE: &str = "export * from 'original';\n\
                          export { default } from 'original';\n\
                          export const __esModule = true;\n";
    let serial = {
        let map = tc
            .get_slot_mut::<ModuleMap>()
            .expect("module map installed");
        map.facades += 1;
        map.facades
    };
    // A NUL cannot appear in a file path on any platform oam runs on.
    let facade_path = PathBuf::from(format!("{}\0require-facade-{serial}", key.display()));
    let failed = |tc: &mut v8::PinnedRef<'s, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>| match tc
        .exception()
    {
        Some(value) => RequireFailure::Throw(v8::Global::new(tc, value)),
        None => RequireFailure::Diagnostic {
            code: "OAM-RT0001".to_string(),
            message: format!("require() of {}: default facade failed", key.display()),
        },
    };
    let (Some(source), Some(name)) = (
        v8::String::new(tc, SOURCE),
        v8::String::new(tc, "node:internal/require_module_default_facade"),
    ) else {
        return Err(failed(tc));
    };
    let origin = v8::ScriptOrigin::new(
        tc,
        name.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        /* is_module */ true,
        None,
    );
    let mut source = v8::script_compiler::Source::new(source, Some(&origin));
    let Some(facade) = v8::script_compiler::compile_module(tc, &mut source) else {
        return Err(failed(tc));
    };
    {
        let global = v8::Global::new(tc, facade);
        let map = tc
            .get_slot_mut::<ModuleMap>()
            .expect("module map installed");
        map.by_path.insert(facade_path.clone(), global);
        map.paths_by_hash
            .entry(facade.get_identity_hash())
            .or_default()
            .push(facade_path.clone());
        map.edges
            .insert((facade_path, "original".to_string()), key.to_path_buf());
    }
    if facade.instantiate_module(tc, resolve_module_callback) != Some(true) {
        return Err(failed(tc));
    }
    let Some(evaluated) = facade.evaluate(tc) else {
        return Err(failed(tc));
    };
    if let Ok(promise) = v8::Local::<v8::Promise>::try_from(evaluated) {
        promise.mark_as_handled();
    }
    Ok(facade.get_module_namespace())
}

/// `ops.isInstantiated(path)`: whether the module is linked in V8.
fn op_dyn_is_instantiated(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    let linked = dyn_module(scope, &path).is_some_and(|module| {
        !matches!(
            module.get_status(),
            v8::ModuleStatus::Uninstantiated | v8::ModuleStatus::Instantiating
        )
    });
    rv.set_bool(linked);
}

/// `ops.loadedDependencies(path)`: for a module the module map holds, the
/// module each request was linked to, `[path, type, ...]` -- requests not
/// linked yet (a graph still loading) left out, and none for a module the
/// map does not hold (yet).
fn op_dyn_loaded_dependencies(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_path(scope, &args, 0);
    let mut out: Vec<v8::Local<v8::Value>> = Vec::new();
    let Some(module) = dyn_module(scope, &path) else {
        rv.set(v8::Array::new_with_elements(scope, &out).into());
        return;
    };
    let requests = module.get_module_requests();
    for i in 0..requests.length() {
        let Some(request) = requests
            .get(scope, i)
            .and_then(|r| v8::Local::<v8::ModuleRequest>::try_from(r).ok())
        else {
            continue;
        };
        let specifier = request.get_specifier().to_rust_string_lossy(scope);
        let target = scope
            .get_slot::<ModuleMap>()
            .and_then(|map| map.edges.get(&(path.clone(), specifier)).cloned());
        let Some(target) = target else {
            continue;
        };
        out.push(
            v8::String::new(scope, &target.to_string_lossy())
                .unwrap_or_else(|| v8::String::empty(scope))
                .into(),
        );
        let declared = import_type(scope, request.get_import_attributes(), 3);
        out.push(match declared {
            Some(value) => v8::String::new(scope, &value)
                .unwrap_or_else(|| v8::String::empty(scope))
                .into(),
            None => v8::undefined(scope).into(),
        });
    }
    rv.set(v8::Array::new_with_elements(scope, &out).into());
}

/// Build js/esm_loader.js's loader against the ops above and keep its
/// import() entry for [`dynamic_import_callback`]. Once per runtime, at
/// construction, before any user code; the factory global is deleted.
pub(crate) fn install_dynamic_import(
    scope: &mut v8::PinScope<'_, '_>,
    context: v8::Local<v8::Context>,
) {
    let global = context.global(scope);
    let key = v8::String::new(scope, "__oamEsmLoader").unwrap();
    let factory = global
        .get(scope, key.into())
        .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
        .expect("__oamEsmLoader in snapshot");
    global.delete(scope, key.into());
    let ops = v8::Object::new(scope);
    let bindings = [
        ("generation", v8::Function::new(scope, op_dyn_generation)),
        ("resolve", v8::Function::new(scope, op_dyn_resolve)),
        ("checkType", v8::Function::new(scope, op_dyn_check_type)),
        ("load", v8::Function::new(scope, op_dyn_load)),
        ("requests", v8::Function::new(scope, op_dyn_requests)),
        ("link", v8::Function::new(scope, op_dyn_link)),
        ("instantiate", v8::Function::new(scope, op_dyn_instantiate)),
        ("evaluate", v8::Function::new(scope, op_dyn_evaluate)),
        ("namespace", v8::Function::new(scope, op_dyn_namespace)),
        (
            "isInstantiated",
            v8::Function::new(scope, op_dyn_is_instantiated),
        ),
        (
            "loadedDependencies",
            v8::Function::new(scope, op_dyn_loaded_dependencies),
        ),
    ];
    for (name, function) in bindings {
        let name = v8::String::new(scope, name).unwrap();
        let function = function.expect("op function");
        ops.set(scope, name.into(), function.into());
    }
    let recv: v8::Local<v8::Value> = v8::undefined(scope).into();
    let hook = factory
        .call(scope, recv, &[ops.into()])
        .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
        .expect("the ES module loader factory returns the import() entry");
    let hook = v8::Global::new(scope, hook);
    scope.set_slot(DynamicImportHook(hook));
}

/// V8's import() hook. Hands the call to js/esm_loader.js and returns its
/// promise: the specifier is resolved inside this call, as node resolves it,
/// and nothing else -- no load, no evaluation, no checkpoint -- happens until
/// the importer's code has returned to a microtask drain (#397).
pub(crate) fn dynamic_import_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _host_defined_options: v8::Local<'s, v8::Data>,
    resource_name: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    import_attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    // An import() call's attributes come as [key, value] pairs.
    let declared = import_type(scope, import_attributes, 2);
    let declared: v8::Local<v8::Value> = match declared {
        Some(value) => v8::String::new(scope, &value)
            .unwrap_or_else(|| v8::String::empty(scope))
            .into(),
        None => v8::undefined(scope).into(),
    };
    let hook = scope.get_slot::<DynamicImportHook>().map(|h| h.0.clone());
    let Some(hook) = hook else {
        let resolver = v8::PromiseResolver::new(scope)?;
        let promise = resolver.get_promise(scope);
        let text = v8::String::new(scope, "oam internal: import() loader not installed")
            .unwrap_or_else(|| v8::String::empty(scope));
        let exception = v8::Exception::error(scope, text);
        resolver.reject(scope, exception);
        return Some(promise);
    };
    let hook = v8::Local::new(scope, &hook);
    let recv: v8::Local<v8::Value> = v8::undefined(scope).into();
    // The loader's entry is an async function: it returns a promise, and
    // throws only when V8 cannot run it at all (termination, a stack
    // overflow), which V8 then reports from the import() expression.
    let loaded = hook
        .call(scope, recv, &[specifier.into(), resource_name, declared])
        .and_then(|value| v8::Local::<v8::Promise>::try_from(value).ok())?;
    // node's import() hands back a promise resolved WITH the loader's, not
    // the loader's own: one more thenable link, so it settles a turn after
    // the loader's promise does, and the link calls `then` on it (measured
    // on v22.22.2: a module with no imports settles on turn 14, and a
    // patched Promise.prototype.then sees four calls).
    let resolver = v8::PromiseResolver::new(scope)?;
    resolver.resolve(scope, loaded.into());
    Some(resolver.get_promise(scope))
}

/// Windows-safe file:// URL, percent-encoding exactly the characters node's
/// `ada` path encoder does -- the set `url.pathToFileURL` produces on
/// v22.22.2: `"`, `#`, `%`, `<`, `>`, `?`, `[`, `]`, `^`, `` ` ``, `{`, `|`,
/// `}`, `~` and a space, plus every non-ASCII code point as its UTF-8 bytes.
/// (`[`/`]`/`~` matter in real names -- a `[id].js` route file -- not just the
/// non-ASCII case.) Also, as node's `encodePathChars` and the URL path
/// percent-encode set have it: every C0 control and DEL (`\t`, `\n`, `\r`
/// among them), and -- off Windows, where it is a filename character, not a
/// separator -- a backslash as `%5C`.
///
/// On Windows a backslash is a separator and becomes `/`, and a UNC path
/// (`\\server\share\x`, which the loader's canonicalize makes of `\\?\UNC\...`)
/// puts its server in the URL's host: `file://server/share/x`, as node's
/// `pathToFileURL` does, not `file:////server/share/x` with an empty host
/// that `fileURLToPath` rejects. The host is ASCII-lowercased as the URL
/// parser does; a non-ASCII server name is left as UTF-8 (no punycode),
/// which a URL parser converts when it reads the string.
pub(crate) fn path_to_file_url(path: &Path) -> String {
    let text = path.to_string_lossy();
    let slashed = if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    };
    let mut out = String::from("file://");
    let rest = match slashed.strip_prefix("//").filter(|_| cfg!(windows)) {
        Some(unc) => {
            let (host, rest) = unc.split_at(unc.find('/').unwrap_or(unc.len()));
            out.push_str(&host.to_ascii_lowercase());
            if rest.is_empty() { "/" } else { rest }
        }
        None => {
            if !slashed.starts_with('/') {
                out.push('/');
            }
            slashed.as_str()
        }
    };
    for ch in rest.chars() {
        match ch {
            // Reached only off Windows: there a backslash became `/` above.
            '\\' => out.push_str("%5C"),
            c if c.is_ascii_control() => out.push_str(&format!("%{:02X}", c as u32)),
            ' ' => out.push_str("%20"),
            '"' => out.push_str("%22"),
            '#' => out.push_str("%23"),
            '%' => out.push_str("%25"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '?' => out.push_str("%3F"),
            '[' => out.push_str("%5B"),
            ']' => out.push_str("%5D"),
            '^' => out.push_str("%5E"),
            '`' => out.push_str("%60"),
            '{' => out.push_str("%7B"),
            '|' => out.push_str("%7C"),
            '}' => out.push_str("%7D"),
            '~' => out.push_str("%7E"),
            c if !c.is_ascii() => {
                let mut buf = [0u8; 4];
                for byte in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

/// import.meta initializer: url, filename, dirname (Node 20.11+ parity).
/// Builtin facades get url = "node:<name>" with no filename/dirname; CJS
/// facades get their real file path — createRequire(import.meta.url) works
/// everywhere user code can spell it. Zero capture, raw C ABI.
///
/// # Safety
/// Only V8 invokes this, as the import.meta initializer callback, with
/// the exact C ABI signature; `context`/`module`/`meta` are V8 Locals valid for
/// the call and touched only under the callback scope opened below.
pub(crate) unsafe extern "C" fn import_meta_callback(
    context: v8::Local<v8::Context>,
    module: v8::Local<v8::Module>,
    meta: v8::Local<v8::Object>,
) {
    v8::callback_scope!(unsafe scope, context);
    // Module identity -> path, the same hash-then-compare dance as the
    // resolve callback (identity hashes are not unique).
    let candidates: Vec<(PathBuf, v8::Global<v8::Module>)> = {
        let Some(map) = scope.get_slot::<ModuleMap>() else {
            return;
        };
        let Some(paths) = map.paths_by_hash.get(&module.get_identity_hash()) else {
            return;
        };
        paths
            .iter()
            .filter_map(|p| map.by_path.get(p).map(|g| (p.clone(), g.clone())))
            .collect()
    };
    let Some(path) = candidates.into_iter().find_map(|(path, global)| {
        let candidate = v8::Local::new(scope, &global);
        (candidate == module).then_some(path)
    }) else {
        return;
    };

    let path_text = path.to_string_lossy().into_owned();
    let is_builtin = is_virtual_specifier(&path_text);
    let url = if is_builtin {
        path_text.clone()
    } else {
        path_to_file_url(&path)
    };
    let entries: Vec<(&str, String)> = if is_builtin {
        vec![("url", url)]
    } else {
        let dirname = path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        vec![("url", url), ("filename", path_text), ("dirname", dirname)]
    };
    for (name, value) in entries {
        let Some(key) = v8::String::new(scope, name) else {
            continue;
        };
        let Some(value) = v8::String::new(scope, &value) else {
            continue;
        };
        meta.create_data_property(scope, key.into(), value.into());
    }
}

/// V8 promise-reject callback: maintains the RejectionLedger. Zero capture,
/// raw C ABI (set_promise_reject_callback takes the fn type directly).
///
/// # Safety
/// Only V8 invokes this, as the promise-reject callback, with the exact
/// C ABI signature; `message` is a V8-provided struct valid for the call and
/// touched only under the callback scope opened below.
pub(crate) unsafe extern "C" fn promise_reject_callback(message: v8::PromiseRejectMessage) {
    v8::callback_scope!(unsafe scope, &message);
    let promise = message.get_promise();
    match message.get_event() {
        v8::PromiseRejectEvent::PromiseRejectWithNoHandler => {
            let reason = message
                .get_value()
                .unwrap_or_else(|| v8::undefined(scope).into());
            let reason_global = v8::Global::new(scope, reason);
            let global = v8::Global::new(scope, promise);
            if let Some(ledger) = scope.get_slot_mut::<RejectionLedger>() {
                ledger.unhandled.push((global, reason_global));
            }
        }
        v8::PromiseRejectEvent::PromiseHandlerAddedAfterReject => {
            // A handler arrived late: un-flag the matching entry.
            let entries: Vec<(usize, v8::Global<v8::Promise>)> = scope
                .get_slot::<RejectionLedger>()
                .map(|ledger| {
                    ledger
                        .unhandled
                        .iter()
                        .enumerate()
                        .map(|(i, (g, _))| (i, g.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let matched = entries.into_iter().find_map(|(i, global)| {
                let candidate = v8::Local::new(scope, &global);
                (candidate == promise).then_some(i)
            });
            if let Some(index) = matched
                && let Some(ledger) = scope.get_slot_mut::<RejectionLedger>()
            {
                ledger.unhandled.remove(index);
            }
        }
        _ => {}
    }
}

pub(crate) fn catch_to_diagnostic(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    name: &str,
) -> Diagnostic {
    if let Some(exception) = tc.exception() {
        note_fatal_thrown(tc, exception, false);
        let exception = v8::Global::new(tc, exception);
        tc.set_slot(CaughtDuringLoad(Some(exception)));
    }
    let err = crate::exception_to_error(tc, name);
    Diagnostic::new(
        "OAM-RT0001",
        Severity::Error,
        Origin::Runtime,
        annotate_missing_builtin_export(&err.to_string()),
    )
}

/// Turn V8's bare "does not provide an export named X" into something the
/// reader can act on, when the module in question is a `node:` builtin.
///
/// A builtin's ESM named exports are its module object's own enumerable keys,
/// so an export oam has not implemented fails at LINK time and takes the whole
/// program with it -- even when the importer never calls the function. On its
/// own the V8 message reads like the user's mistake and gives no next step;
/// this says whose gap it is and where the tracked list lives.
///
/// Deliberately scoped to `node:` specifiers. The identical error for a
/// userland module is the user's own bug, and pointing them at oam's
/// divergence list would send them somewhere useless.
fn annotate_missing_builtin_export(message: &str) -> String {
    const MARKER: &str = "does not provide an export named";
    if !message.contains(MARKER) {
        return message.to_string();
    }
    // "The requested module 'node:fs' does not provide an export named 'x'"
    let Some(rest) = message.split_once("requested module '").map(|(_, r)| r) else {
        return message.to_string();
    };
    let Some((specifier, _)) = rest.split_once('\'') else {
        return message.to_string();
    };
    if !specifier.starts_with("node:") {
        return message.to_string();
    }
    format!(
        "{message}\n  {specifier} is a Node builtin oam implements only in part, and a \
         missing name fails at import time even if it is never called. See \
         docs/node-divergences.md (\"Builtin export names\") for the tracked list, or \
         conformance/surface-gaps.json for the machine-readable one. If the name is not \
         listed there, it is a bug worth reporting."
    )
}

/// The module loader's `oam_loader::fs_os_path` (the path its resolver
/// probes) and the fs ops' `oam_core::fs_os_path_with` are two
/// implementations of node's `ToNamespacedPath` for an absolute path; this
/// crate depends on both, so it holds them to one table.
#[cfg(all(test, windows))]
mod fs_os_path_agreement_tests {
    #[test]
    fn loader_and_fs_ops_namespace_an_absolute_path_alike() {
        let rows = [
            r"C:\app\mod.js",
            r"C:\app\mod.js.",
            r"C:\app\mod.js ",
            r"C:\app\NUL",
            r"C:\app\.\sub\..\x.js",
            r"C:/app/sub/",
            r"C:\app\\sub",
            r"C:\",
            r"C:\..\x",
            r"D:\a\b.",
            r"\\srv\sh\x\..\y.",
            r"\\srv\sh\",
            r"\\srv\sh\x",
        ];
        for row in rows {
            let loader = oam_loader::fs_os_path(std::path::Path::new(row));
            let ops = oam_core::fs_os_path_with(
                row,
                || r"C:\unused".to_string(),
                |_| None,
                oam_core::Win32ResolveMode::Cpp,
            );
            assert_eq!(loader.to_str(), Some(&*ops), "{row:?}");
        }
    }
}

/// `path_to_file_url` must percent-encode exactly what node's `ada` path
/// encoder does, since it feeds `import.meta.url` and the
/// MODULE_TYPELESS_PACKAGE_JSON warning. The expected set is the one node
/// v22.22.2's `url.pathToFileURL` produces (measured over every printable
/// ASCII character plus é/中/😀); the `[`/`]`/`~` entries are the ones a
/// minimal "space/#/?/%" encoder missed, and `[`/`]` appear in real names (a
/// Next.js `[id].js` route). Backslashes are normalized to `/` before the
/// percent pass, so a rooted Windows path yields no `%5C`.
#[cfg(test)]
mod path_to_file_url_tests {
    use super::path_to_file_url;
    use std::path::Path;

    #[test]
    fn encodes_ada_s_ascii_set_and_not_the_rest() {
        // (char, expected encoded form) for the full ada set. A backslash is
        // NOT here: on Windows it is normalized to `/` before the percent pass
        // (`normalizes_backslashes_without_percent_encoding_them`), elsewhere
        // it is %5C (`a_posix_backslash_is_a_filename_character`).
        let encoded = [
            (' ', "%20"),
            ('"', "%22"),
            ('#', "%23"),
            ('%', "%25"),
            ('<', "%3C"),
            ('>', "%3E"),
            ('?', "%3F"),
            ('[', "%5B"),
            (']', "%5D"),
            ('^', "%5E"),
            ('`', "%60"),
            ('{', "%7B"),
            ('|', "%7C"),
            ('}', "%7D"),
            ('~', "%7E"),
        ];
        for (ch, want) in encoded {
            let url = path_to_file_url(Path::new(&format!("/p/a{ch}b.js")));
            assert!(
                url.ends_with(&format!("a{want}b.js")),
                "{ch:?} must encode to {want}, got {url}"
            );
        }
        // Characters ada leaves literal must NOT be encoded.
        for ch in [
            '!', '$', '&', '\'', '(', ')', '*', '+', ',', '-', '.', '/', ':', ';', '=', '@', '_',
        ] {
            let url = path_to_file_url(Path::new(&format!("/p/a{ch}b.js")));
            assert!(
                url.ends_with(&format!("a{ch}b.js")),
                "{ch:?} must stay literal, got {url}"
            );
        }
    }

    #[test]
    fn encodes_non_ascii_as_utf8_bytes() {
        assert!(path_to_file_url(Path::new("/p/café.js")).ends_with("caf%C3%A9.js"));
        assert!(path_to_file_url(Path::new("/p/中.js")).ends_with("%E4%B8%AD.js"));
        assert!(path_to_file_url(Path::new("/p/😀.js")).ends_with("%F0%9F%98%80.js"));
    }

    #[cfg(windows)]
    #[test]
    fn normalizes_backslashes_without_percent_encoding_them() {
        // A Windows path: separators become `/`, and the drive is prefixed so a
        // bare `C:` does not read as a URL scheme.
        let url = path_to_file_url(Path::new(r"C:\Users\app\mod.js"));
        assert_eq!(url, "file:///C:/Users/app/mod.js");
        assert!(!url.contains("%5C"), "no encoded backslash: {url}");
    }

    #[cfg(windows)]
    #[test]
    fn unc_server_becomes_the_url_host() {
        // node: url.pathToFileURL('\\\\Server\\share\\x.mjs').href is
        // 'file://server/share/x.mjs' -- the server is the host, never an
        // empty host followed by `//server`.
        assert_eq!(
            path_to_file_url(Path::new(r"\\Server\share\dir\x.mjs")),
            "file://server/share/dir/x.mjs"
        );
        assert_eq!(
            path_to_file_url(Path::new(r"\\wsl.localhost\Ubuntu\home\a b.js")),
            "file://wsl.localhost/Ubuntu/home/a%20b.js"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_posix_backslash_is_a_filename_character() {
        // Off Windows `\` is part of the name: node's encodePathChars turns
        // it into %5C instead of a separator.
        assert_eq!(
            path_to_file_url(Path::new(r"/p/a\b.js")),
            "file:///p/a%5Cb.js"
        );
    }

    #[test]
    fn encodes_c0_controls_and_del() {
        for (ch, want) in [
            ('\t', "%09"),
            ('\n', "%0A"),
            ('\r', "%0D"),
            ('\u{1}', "%01"),
            ('\u{7f}', "%7F"),
        ] {
            let url = path_to_file_url(Path::new(&format!("/p/a{ch}b.js")));
            assert!(
                url.ends_with(&format!("a{want}b.js")),
                "{ch:?} must encode to {want}, got {url}"
            );
        }
    }
}

#[cfg(test)]
mod repl_text_tests {
    use super::uncaught_line;

    #[test]
    fn uncaught_prefix_is_not_doubled() {
        // V8's Message text for a thrown exception carries the prefix
        // already (an installed oam printed "Uncaught Uncaught
        // ReferenceError: nope is not defined" for `nope.boom`).
        assert_eq!(
            uncaught_line("Uncaught ReferenceError: nope is not defined".to_string()),
            "Uncaught ReferenceError: nope is not defined"
        );
        assert_eq!(
            uncaught_line("uncaught exception".to_string()),
            "Uncaught uncaught exception"
        );
    }
}

#[cfg(test)]
mod program_name_tests {
    use super::program_basename;

    #[test]
    fn program_basename_is_nodes_basename_without_exe() {
        assert_eq!(program_basename("oam"), "oam");
        assert_eq!(program_basename("/usr/local/bin/oam"), "oam");
        assert_eq!(program_basename("oam.exe"), "oam");
        // node's Basename(argv0, ".exe") drops one suffix.
        assert_eq!(program_basename("my-app.exe.exe"), "my-app.exe");
        // Only an empty argv0 falls back; an empty basename stays empty, and
        // a name that is all suffix keeps it (measured on node, Windows).
        assert_eq!(program_basename(""), "oam");
        assert_eq!(program_basename("dir/"), "");
        assert_eq!(program_basename(".exe"), ".exe");
        if cfg!(windows) {
            assert_eq!(program_basename(r"C:\tools\app.exe"), "app");
            assert_eq!(program_basename("b.Exe"), "b");
            assert_eq!(program_basename("a/b.EXE"), "b");
            assert_eq!(program_basename(r"trail\"), "");
        } else {
            assert_eq!(program_basename("b.Exe"), "b.Exe");
        }
    }
}

#[cfg(test)]
mod rejection_batch_tests {
    use super::{flush_handled_rejections, repl_rejections, unhandled_rejection_failures};
    use crate::JsRuntime;

    /// Three unhandled rejections, an 'unhandledRejection' listener that
    /// throws on each and an 'uncaughtException' listener that consumes the
    /// throw: node v26 emits the first only and drops the rest of the batch.
    const SETUP: &str = "globalThis.seen = []; \
        process.on('unhandledRejection', function (r) { seen.push('UR ' + r); throw new Error('L' + r); }); \
        process.on('uncaughtException', function (e) { seen.push('UE ' + e.message); }); \
        Promise.reject('a'); Promise.reject('b'); Promise.reject('c'); 0";

    fn batch_runtime() -> JsRuntime {
        let mut rt = JsRuntime::new();
        rt.reset_run_slots().expect("run slots");
        rt.execute_script_draining("setup", SETUP, crate::AfterScript::Nothing)
            .expect("setup runs");
        rt
    }

    fn seen(rt: &mut JsRuntime) -> String {
        rt.execute_script_draining("seen", "seen.join('|')", crate::AfterScript::Nothing)
            .expect("seen reads")
    }

    #[test]
    fn flush_stops_the_batch_at_a_consumed_listener_throw() {
        let mut rt = batch_runtime();
        {
            v8::scope_with_context!(let scope, &mut rt.isolate, &rt.context);
            v8::tc_scope!(let tc, scope);
            assert!(
                flush_handled_rejections(tc).is_none(),
                "the throw was consumed"
            );
        }
        assert_eq!(seen(&mut rt), "UR a|UE La");
    }

    #[test]
    fn end_check_stops_the_batch_at_a_consumed_listener_throw() {
        let mut rt = batch_runtime();
        {
            v8::scope_with_context!(let scope, &mut rt.isolate, &rt.context);
            v8::tc_scope!(let tc, scope);
            assert!(
                unhandled_rejection_failures(tc).is_none(),
                "the throw was consumed"
            );
        }
        assert_eq!(seen(&mut rt), "UR a|UE La");
    }

    /// node v26's REPL: `Uncaught <error>` for an error-like reason, and an
    /// ERR_UNHANDLED_REJECTION error naming any other reason.
    #[test]
    fn repl_reports_rejections_as_node_does() {
        let mut rt = JsRuntime::new();
        rt.reset_run_slots().expect("run slots");
        rt.execute_script_draining(
            "setup",
            "Promise.reject(new Error('y')); Promise.reject(42); Promise.reject({ a: 1 }); \
             var f = function g(){}; f.stack = 's'; Promise.reject(f); 0",
            crate::AfterScript::Nothing,
        )
        .expect("setup runs");
        v8::scope_with_context!(let scope, &mut rt.isolate, &rt.context);
        v8::tc_scope!(let tc, scope);
        let lines = repl_rejections(tc);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].starts_with("Uncaught Error: y"), "{lines:?}");
        let wrapped = |detail: &str| {
            format!(
                "Uncaught:\nUnhandledPromiseRejection: This error originated either by throwing \
                 inside of an async function without a catch block, or by rejecting a promise \
                 which was not handled with .catch(). The promise rejected with the reason \
                 \"{detail}\". {{\n  code: 'ERR_UNHANDLED_REJECTION'\n}}"
            )
        };
        assert_eq!(lines[1], wrapped("42"));
        assert_eq!(lines[2], wrapped("#<Object>"));
        // A function with an own `stack` is not error-like (typeof check).
        assert_eq!(lines[3], wrapped("function g(){}"));
    }
}
