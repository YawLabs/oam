//! Worker thread lifecycle: spawn, execute, teardown.
//!
//! Each worker gets its own OS thread, V8 isolate (from the shared
//! snapshot), and CoreRuntime. Communication with the parent is via
//! std::sync::mpsc channels bridged into the op channel.

use oam_core::worker::{WorkerContext, WorkerEvent};
use oam_diagnostics::Diagnostic;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

impl super::JsRuntime {
    /// The file a `new Worker(filename)` thread runs, and as which kind, by
    /// the rules node's worker applies to its entry (#287): it runs it as
    /// the main module of the thread (`Module.runMain`), so `filename` is
    /// found as node finds a program's entry -- the file itself, then with
    /// `.js`, `.json` or `.node` added, then as a directory (package.json
    /// `main`, index.js) -- and is looked for only once the thread runs. A
    /// missing entry is therefore no throw from the constructor: the Worker
    /// starts and reports `MODULE_NOT_FOUND` as its 'error' event, exiting 1.
    ///
    /// An extension neither of oam's loaders knows (`x.txt`, and `x.js.`,
    /// whose extension node reads as `.`) is node's CommonJS loader's: it
    /// runs such a file as a .js file -- unless the package is
    /// `"type": "module"` or the source has module syntax, when it goes to
    /// the ES module loader, which refuses the extension with
    /// `ERR_UNKNOWN_FILE_EXTENSION`. oam's ES module host refused every such
    /// file as an "unsupported module type", so `x.js.` (which #275 had just
    /// made findable) failed where node runs it.
    pub(crate) fn worker_entry(
        &mut self,
        filename: &Path,
    ) -> Result<(PathBuf, oam_loader::ModuleKind), oam_core::worker::WorkerError> {
        use oam_core::worker::WorkerError;
        use oam_loader::ModuleKind;
        let request = filename.to_string_lossy();
        // `filename` is absolute (the constructor resolved it), so the
        // referrer is never read.
        let resolved = oam_loader::resolve_require(&request, filename);
        directory_package_check(filename, resolved.as_ref().ok())?;
        let Ok(found) = resolved else {
            return Err(WorkerError {
                name: "Error".to_string(),
                message: format!("Cannot find module '{request}'"),
                props: vec![
                    ("code".to_string(), "MODULE_NOT_FOUND".into()),
                    (
                        "requireStack".to_string(),
                        serde_json::Value::Array(Vec::new()),
                    ),
                ],
            });
        };
        // node's runMain decides the loader on the entry's realpath, and names
        // it in ERR_UNKNOWN_FILE_EXTENSION. resolve_require realpaths most
        // finds but leaves a trailing-dot name (`w.js.`) as spelled, so one
        // reached through a junction or symlink was named by its link path
        // (#287). module_key canonicalizes through the namespaced form, which
        // keeps the trailing dot.
        let real = crate::modules::module_key(&found).unwrap_or_else(|_| found.clone());
        let extension = node_extname(&real);
        let loader_knows = matches!(extension, ".js" | ".mjs" | ".cjs" | ".json" | ".node")
            || oam_loader::is_transpiled_source(&real);
        if loader_knows {
            // A typeless .js by its syntax, as node's runMain decides it.
            return Ok((found, self.entry_module_kind(&real)));
        }
        let type_module = oam_loader::node_declared_module_kind(&real) == Some(ModuleKind::Esm);
        let module_syntax = !type_module && {
            let source = std::fs::read_to_string(oam_loader::fs_os_path(&real)).unwrap_or_default();
            v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
            crate::cjs::contains_module_syntax(scope, &source, &real.to_string_lossy())
        };
        if !type_module && !module_syntax {
            return Ok((found, ModuleKind::Cjs));
        }
        if extension.is_empty() {
            // node runs an extensionless module (`bin`, `.hidden`) as an ES
            // module; oam's ES module host does not load one yet, so it
            // keeps the kind oam gives it and fails there.
            return Ok((found, oam_loader::module_kind(&real)));
        }
        Err(WorkerError {
            name: "TypeError".to_string(),
            message: format!(
                "Unknown file extension \"{extension}\" for {}",
                real.display()
            ),
            props: vec![("code".to_string(), "ERR_UNKNOWN_FILE_EXTENSION".into())],
        })
    }

    /// Run a worker's entry `entry` as `kind`. Sets up the worker context
    /// (parentPort, isMainThread=false, workerData) before loading it.
    pub(crate) fn execute_worker_as(
        &mut self,
        entry: &Path,
        kind: oam_loader::ModuleKind,
        ctx: WorkerContext,
    ) -> Result<(), Vec<Diagnostic>> {
        if kind == oam_loader::ModuleKind::Esm {
            let host = crate::worker_host().ok_or_else(|| {
                vec![Diagnostic::new(
                    "OAM-MOD0003",
                    oam_diagnostics::Severity::Error,
                    oam_diagnostics::Origin::Resolve,
                    format!(
                        "no module host registered for ESM worker entries: {}",
                        entry.display()
                    ),
                )]
            })?;
            self.reset_run_slots()?;
            self.isolate.set_slot(ctx);
            return self.execute_module(entry, host.as_ref());
        }
        self.reset_run_slots()?;
        self.isolate.set_slot(ctx);
        // A worker's CommonJS entry is the main module of its thread, as in
        // node, which runs the `require.main === module` guard there. The
        // same path runs the scripts of oam.fork()'s in-process pool.
        // (child_process.fork() is not this path: it starts a separate
        // `oam run` process, whose entry execute_cjs names.)
        crate::cjs::name_main_entry(&mut self.isolate, entry);

        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        v8::tc_scope!(let tc, scope);

        // A synchronous throw from the entry's top level is offered to the
        // worker's own 'uncaughtException' listeners first, as the main
        // thread's is (run_cjs_entry); only an unhandled one fails the run.
        if crate::cjs::load_cjs(tc, entry).is_none()
            && let Some(failure) =
                crate::modules::handle_uncaught_throw(tc, &entry.to_string_lossy())
        {
            return Err(failure);
        }
        if let Some(failure) = crate::modules::run_ticks_and_microtasks(tc) {
            return Err(failure);
        }
        if let Some(failure) = crate::modules::drain_uncaught(tc) {
            return Err(failure);
        }
        crate::modules::pump_event_loop(tc, None, true)?;
        match crate::modules::unhandled_rejection_failures(tc) {
            Some(failures) => Err(failures),
            None => Ok(()),
        }
    }

    /// End a worker whose run failed fatally as node's
    /// workerOnGlobalUncaughtException does (lib/internal/main/worker_thread.js,
    /// #399): unless the process is already exiting, set process.exitCode to
    /// 1 and emit 'exit' with it -- a throw from a listener is ignored, and
    /// nothing a listener queues runs; when an 'uncaughtException' listener
    /// threw (the fatal sub-code 7 dispatch_uncaught stamps), 'exit' is not
    /// emitted at all, as node's `handlerThrew` skips it -- then serialize
    /// what the run threw, for the parent's 'error' event. The serialized
    /// form is JSON text, parsed only by the parent's JS (serde_json's
    /// nesting limit would refuse a deep cause chain). `None` when the
    /// failure threw no value (or the serializer could not run).
    pub(crate) fn worker_fatal_exit(&mut self) -> Option<String> {
        let _ = self.execute_script_draining(
            "<worker-fatal-exit>",
            "(function () { \
               var p = globalThis.__oamProcessRef || globalThis.process; \
               var g = globalThis.process; \
               var handlerThrew = (g && g.__oamFatalCode === 7) || (p && p.__oamFatalCode === 7); \
               if (p && !p._exiting) { \
                 try { \
                   p._exiting = true; p.exitCode = 1; \
                   if (!handlerThrew) p.emit('exit', p.exitCode); \
                 } catch (_) {} \
               } \
             })();",
            crate::AfterScript::Nothing,
        );
        let (thrown, from_promise) = self
            .isolate
            .get_slot_mut::<crate::modules::FatalThrown>()
            .and_then(|noted| noted.0.take())?;
        v8::scope_with_context!(let scope, &mut self.isolate, &self.context);
        v8::tc_scope!(let tc, scope);
        let context = tc.get_current_context();
        let global = context.global(tc);
        let key = v8::String::new(tc, "__oamSerializeWorkerError")?;
        let serialize = v8::Local::<v8::Function>::try_from(global.get(tc, key.into())?).ok()?;
        let recv: v8::Local<v8::Value> = v8::undefined(tc).into();
        let thrown = v8::Local::new(tc, &thrown);
        let from_promise: v8::Local<v8::Value> = v8::Boolean::new(tc, from_promise).into();
        let json = serialize.call(tc, recv, &[thrown, from_promise])?;
        json.is_string().then(|| json.to_rust_string_lossy(tc))
    }
}

/// node's `tryPackage` for an entry found as a directory (#287): when neither
/// `filename` nor `filename` with an extension is a file, node reads the
/// directory's package.json before looking for its `main` or index, and
///
/// * a package.json that is not a JSON object fails the entry with
///   `ERR_INVALID_PACKAGE_CONFIG`, even when an index.js is there;
/// * a non-empty string `main` that resolves to nothing, with no index to
///   fall back on, fails `MODULE_NOT_FOUND` naming `main`'s path and asking
///   to "verify that the package.json has a valid \"main\" entry", with own
///   props `path` (the package.json, namespaced as node's reader has it) and
///   `requestPath` -- not the plain "Cannot find module '<dir>'" with
///   `requireStack` a missing directory gives.
///
/// `found` is what resolve_require found; the package was consulted only
/// when that is inside the directory. node's DEP0128 warning, for a bad
/// `main` that falls back to the index, is not emitted (oam's require()
/// does not emit it either; docs/node-divergences.md).
fn directory_package_check(
    filename: &Path,
    found: Option<&PathBuf>,
) -> Result<(), oam_core::worker::WorkerError> {
    use oam_core::worker::WorkerError;
    let is_dir = std::fs::metadata(oam_loader::fs_os_path(filename)).is_ok_and(|m| m.is_dir());
    if !is_dir {
        return Ok(());
    }
    // node tries the path as a file, then with each extension, and only then
    // as a directory: a sibling file it takes first means the package was
    // never read. Decided on the unresolved names, not on where `found`
    // resolves to -- an index.js that is a link out of the directory is
    // still the directory's.
    if found.is_some() {
        let as_file =
            |p: &Path| std::fs::metadata(oam_loader::fs_os_path(p)).is_ok_and(|m| m.is_file());
        let with_ext = filename.as_os_str().to_owned();
        let taken_as_file = [".js", ".json", ".node"].iter().any(|ext| {
            let mut candidate = with_ext.clone();
            candidate.push(ext);
            as_file(Path::new(&candidate))
        });
        if taken_as_file {
            return Ok(());
        }
    }
    let manifest = filename.join("package.json");
    let Ok(bytes) = std::fs::read(oam_loader::fs_os_path(&manifest)) else {
        return Ok(());
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let shown_manifest = oam_loader::fs_os_path(&manifest).display().to_string();
    let Ok(serde_json::Value::Object(package)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        // node v22.22.2, measured: invalid JSON, `null`, `5`, `[]`, a string
        // and an empty file all fail so.
        return Err(WorkerError {
            name: "Error".to_string(),
            message: format!("Invalid package config {shown_manifest}."),
            props: vec![("code".to_string(), "ERR_INVALID_PACKAGE_CONFIG".into())],
        });
    };
    if found.is_some() {
        return Ok(());
    }
    // A `main` that is not a non-empty string is ignored (`5`, `""`): the
    // directory is then looked up by its index alone.
    let Some(main) = package
        .get("main")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty())
    else {
        return Ok(());
    };
    // path.resolve(requestPath, main): an absolute `main` replaces the
    // directory, and `.`/`..` and a trailing separator are dropped.
    let mut main_path = PathBuf::new();
    for component in filename.join(main).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                main_path.pop();
            }
            other => main_path.push(other.as_os_str()),
        }
    }
    Err(WorkerError {
        name: "Error".to_string(),
        message: format!(
            "Cannot find module '{}'. Please verify that the package.json has a valid \"main\" entry",
            main_path.display()
        ),
        props: vec![
            ("code".to_string(), "MODULE_NOT_FOUND".into()),
            ("path".to_string(), shown_manifest.into()),
            (
                "requestPath".to_string(),
                filename.to_string_lossy().into_owned().into(),
            ),
        ],
    })
}

/// node's `path.extname` of `path`'s file name: from its last dot, unless
/// that dot leads the name (`.hidden` has none) or the name is `..`. Unlike
/// `Path::extension` it keeps the dot, so `x.js.` gives `.` and `noext` an
/// empty string -- the two node tells apart (#287).
fn node_extname(path: &Path) -> &str {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return "";
    };
    match name.rfind('.') {
        Some(0) | None => "",
        Some(_) if name == ".." => "",
        Some(dot) => &name[dot..],
    }
}

/// The environment a worker thread's process.env starts as: node's Worker
/// `env` option, resolved by the JS Worker constructor (workerEnvOption).
/// Set as an isolate slot before the runtime globals are installed; op_env
/// reads it in place of the process environment.
pub(crate) struct WorkerEnv {
    /// The worker's own pairs (a copy of its creator's process.env, or the
    /// given object). Empty when `shared` is set.
    pub pairs: Vec<(String, String)>,
    /// SHARE_ENV: the id of the store shared with the creator.
    pub shared: Option<u64>,
    /// Whether names fold case (Windows, a store that leads back to the main
    /// thread's environment).
    pub fold: bool,
    /// SHARE_ENV of a store whose chain of SHARE_ENV workers starts at the
    /// main thread: the store is the process's real environment, which
    /// libuv reads for os.homedir() and for its additions to a child's
    /// environment. False for a store a worker with its own `env` shared.
    pub real: bool,
    /// The values libuv's Windows additions to a child's environment are
    /// read from: the creator's, when the worker was made.
    pub base: Vec<(String, String)>,
}

impl WorkerEnv {
    /// From the `env` member of workerNew's options JSON; `None` when it is
    /// absent or malformed.
    pub(crate) fn from_json(value: &serde_json::Value) -> Option<Self> {
        let pairs = |key: &str| -> Option<Vec<(String, String)>> {
            match value.get(key) {
                None | Some(serde_json::Value::Null) => Some(Vec::new()),
                Some(serde_json::Value::Array(items)) => items
                    .iter()
                    .map(|item| {
                        let pair = item.as_array()?;
                        match pair.as_slice() {
                            [name, value] => {
                                Some((name.as_str()?.to_string(), value.as_str()?.to_string()))
                            }
                            _ => None,
                        }
                    })
                    .collect(),
                Some(_) => None,
            }
        };
        let shared = match value.get("shared") {
            None | Some(serde_json::Value::Null) => None,
            Some(id) => Some(id.as_u64()?),
        };
        Some(Self {
            pairs: pairs("pairs")?,
            shared,
            fold: value.get("fold").and_then(serde_json::Value::as_bool) == Some(true),
            real: shared.is_some()
                && value.get("real").and_then(serde_json::Value::as_bool) == Some(true),
            base: pairs("base")?,
        })
    }

    /// The value of `name` in this environment: the worker's own pairs, or
    /// the shared store as it is now; folding case where the store does.
    pub(crate) fn get(&self, name: &str) -> Option<String> {
        let shared;
        let pairs = match self.shared {
            Some(id) => {
                shared = shared_env_read(id)?.1;
                &shared
            }
            None => &self.pairs,
        };
        pairs
            .iter()
            .find(|(key, _)| {
                if self.fold {
                    key.eq_ignore_ascii_case(name)
                } else {
                    key == name
                }
            })
            .map(|(_, value)| value.clone())
    }
}

/// An environment store shared between threads through SHARE_ENV. The
/// version moves on every write, so a thread re-reads the pairs only when
/// another has changed them.
struct SharedEnv {
    version: u64,
    pairs: Vec<(String, String)>,
}

static SHARED_ENVS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<u64, SharedEnv>>,
> = std::sync::LazyLock::new(Default::default);
static NEXT_SHARED_ENV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn shared_envs() -> std::sync::MutexGuard<'static, std::collections::HashMap<u64, SharedEnv>> {
    SHARED_ENVS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A new shared store holding `pairs`; returns its id. A store lives as long
/// as the process: a thread shares its environment at most once, and
/// every thread that shares it keeps using the same one.
pub(crate) fn shared_env_new(pairs: Vec<(String, String)>) -> u64 {
    let id = NEXT_SHARED_ENV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    shared_envs().insert(id, SharedEnv { version: 0, pairs });
    id
}

/// The store's version, or `None` for an unknown id.
pub(crate) fn shared_env_version(id: u64) -> Option<u64> {
    shared_envs().get(&id).map(|env| env.version)
}

/// The store's version and pairs, read together.
pub(crate) fn shared_env_read(id: u64) -> Option<(u64, Vec<(String, String)>)> {
    shared_envs()
        .get(&id)
        .map(|env| (env.version, env.pairs.clone()))
}

/// Set `name` (exactly as spelled: the caller has already folded case) to
/// `value`, or remove it with `None`. Returns the new version.
pub(crate) fn shared_env_set(id: u64, name: &str, value: Option<String>) -> Option<u64> {
    let mut envs = shared_envs();
    let env = envs.get_mut(&id)?;
    let at = env.pairs.iter().position(|(key, _)| key == name);
    match (at, value) {
        (Some(at), Some(value)) => env.pairs[at].1 = value,
        (None, Some(value)) => env.pairs.push((name.to_string(), value)),
        (Some(at), None) => {
            env.pairs.remove(at);
        }
        (None, None) => {}
    }
    env.version += 1;
    Some(env.version)
}

/// The stack every thread that runs a non-main isolate is spawned with (a
/// worker, a fork's prewarmed or cold-started isolate): 4 MiB, node's own
/// worker thread size (`kStackSize` in src/node_worker.cc, the default of
/// `resourceLimits.stackSizeMb`).
///
/// Rust's default for a spawned thread is 2 MiB. V8 puts its JS stack limit
/// ~984 KiB below where the isolate starts and checks only JS frames against
/// it, so the native frames of an op called at that limit get whatever lies
/// below. 4 MiB leaves ~3 MiB, so deep recursion through a sync op on a
/// worker ends in V8's RangeError and never in a native stack overflow that
/// kills the process (#395, the main thread's side is oam_cli/build.rs).
///
/// It is a reservation: pages are committed as the stack grows into them.
/// node additionally moves the worker's V8 limit down to 192 KiB above the
/// stack's end, giving worker JS ~3.8 MiB to recurse in where oam's keeps
/// V8's default; that depth difference is recorded in
/// docs/node-divergences.md.
pub(crate) const ISOLATE_THREAD_STACK_SIZE: usize = 4 * 1024 * 1024;

/// Spawn a thread that will run a non-main isolate, with
/// [`ISOLATE_THREAD_STACK_SIZE`]. Every such thread (a worker, a fork's
/// prewarmed isolate) goes through here, so the size is set in one place and
/// `isolate_threads_get_node_sized_stacks` below pins it.
pub(crate) fn spawn_isolate_thread<F>(
    name: String,
    f: F,
) -> std::io::Result<std::thread::JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .name(name)
        .stack_size(ISOLATE_THREAD_STACK_SIZE)
        .spawn(f)
}

/// What a worker thread is started with, beyond its entry and channels.
pub(crate) struct WorkerOptions {
    pub pipe_stdout: bool,
    pub pipe_stderr: bool,
    pub exec_argv: Vec<String>,
    /// `None` only for a caller that passed no `env` (the worker then reads
    /// the process environment, as before).
    pub env: Option<WorkerEnv>,
    /// The Worker was given neither `env` (or SHARE_ENV) nor `execArgv`:
    /// it runs with its creator's options, as node's does (#370).
    pub inherit_flags: bool,
    /// The creating worker's resolved options; `None` when the main thread
    /// (or oam.fork()) creates it.
    pub creator_flags: Option<crate::WorkerFlagsOptions>,
}

/// Spawn a worker thread and return its join handle, which the caller stores
/// with the worker's channels in the parent's registry. `Err` when the OS
/// refuses the thread (its thread or address-space limit): the callers are
/// V8 callbacks, where the failure has to become a thrown error and a panic
/// would end the process.
pub(crate) fn spawn_worker(
    script_path: PathBuf,
    worker_data: Option<String>,
    worker_id: u64,
    parent_rx: mpsc::Receiver<Vec<u8>>,
    worker_tx: mpsc::Sender<WorkerEvent>,
    options: WorkerOptions,
    permissions: std::sync::Arc<crate::permissions::Permissions>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    spawn_isolate_thread(format!("oam-worker-{worker_id}"), move || {
        let exit_code = run_worker(
            &script_path,
            worker_data,
            worker_id,
            parent_rx,
            worker_tx.clone(),
            options,
            permissions,
        );
        let _ = worker_tx.send(WorkerEvent::Exit(exit_code));
    })
}

fn run_worker(
    script_path: &Path,
    worker_data: Option<String>,
    thread_id: u64,
    from_parent: mpsc::Receiver<Vec<u8>>,
    to_parent: mpsc::Sender<WorkerEvent>,
    options: WorkerOptions,
    permissions: std::sync::Arc<crate::permissions::Permissions>,
) -> i32 {
    let WorkerOptions {
        pipe_stdout,
        pipe_stderr,
        exec_argv,
        env,
        inherit_flags,
        creator_flags,
    } = options;
    // Decided before `env` moves into the runtime: the flags read the
    // environment the worker starts with.
    let flags_js = crate::worker_flags_builder().map(|build| {
        let lookup = |name: &str| match &env {
            Some(env) => env.get(name),
            None => std::env::var(name).ok(),
        };
        build(creator_flags.as_ref(), inherit_flags, &exec_argv, &lookup)
    });
    // Worker isolate: no fork pool (same recursion hazard as the prewarm
    // path -- a worker that installed a pool would spawn prewarm threads that
    // each spawn more pools). A nested oam.fork() inside a worker cold-spawns
    // via op_fork_spawn's None branch.
    // INHERIT the spawning isolate's permissions: a worker used to run
    // all-granted, which made `new Worker(...)` a one-line escape from
    // --permission.
    let mut rt = super::JsRuntime::new_worker_thread_runtime(permissions, env);
    run_worker_on(
        &mut rt,
        script_path,
        worker_data,
        thread_id,
        from_parent,
        to_parent,
        WorkerStart {
            pipe_stdout,
            pipe_stderr,
            exec_argv,
            flags_js,
        },
    )
}

/// What [`run_worker_on`] needs of a worker's options once its isolate
/// exists: `env` went into the isolate, and the flags were decided from it.
pub(crate) struct WorkerStart {
    pub pipe_stdout: bool,
    pub pipe_stderr: bool,
    pub exec_argv: Vec<String>,
    /// The flags prelude and resolved options, `None` when no builder is
    /// registered (an embedder without the CLI).
    pub flags_js: Option<(String, crate::WorkerFlagsOptions)>,
}

impl WorkerStart {
    /// An `oam.fork()` isolate's start: the process environment, its
    /// creator's flags, no `execArgv`, the process's own stdio. The cold
    /// spawn's `WorkerOptions` (fork.rs `cold_spawn`) resolve to the same.
    pub(crate) fn for_fork() -> Self {
        let flags_js = crate::worker_flags_builder()
            .map(|build| build(None, true, &[], &|name: &str| std::env::var(name).ok()));
        Self {
            pipe_stdout: false,
            pipe_stderr: false,
            exec_argv: Vec::new(),
            flags_js,
        }
    }
}

/// The eval source a worker's `execArgv` names (`process._eval`): the source
/// of the LAST `-e` / `--eval` / `-p` / `--print` / `-pe` token pair, or of a
/// one-token `--eval=src`. Empty (or none) means no `_eval`, as node's
/// `addReadOnlyProcessAlias` defines it only for a truthy option value
/// (measured on v26.13.1: `-e 1` -> "1", `--eval=3` -> "3", `-p 4` -> "4",
/// `-e ""` and `--print=5` -> not defined).
///
/// A source token never starts with `-`: node's option parser refuses a
/// dash-led value as a missing argument and reads the token as another flag
/// instead (measured on v26.13.1's Worker: `execArgv: ['-p','-e','code']`
/// -> `_eval` "code", `['-p','--no-warnings']` -> not defined; `['-e',
/// '--no-warnings']` is refused with `ERR_WORKER_INVALID_EXEC_ARGV`, which
/// oam does not reject yet -- see docs/node-divergences.md).
pub(crate) fn eval_source_in(exec_argv: &[String]) -> Option<String> {
    let mut source: Option<&str> = None;
    let mut it = exec_argv.iter().peekable();
    while let Some(tok) = it.next() {
        let tok = tok.as_str();
        if matches!(tok, "-e" | "--eval" | "-p" | "--print" | "-pe" | "-ep") {
            if let Some(next) = it.peek()
                && !next.starts_with('-')
            {
                source = Some(next.as_str());
                it.next();
            }
        } else if let Some(v) = tok.strip_prefix("--eval=") {
            source = Some(v);
        }
    }
    source.filter(|s| !s.is_empty()).map(str::to_string)
}

/// Run a worker's entry on an isolate that already exists and return the
/// thread's exit code. Everything a worker does after its isolate is built
/// happens here, so a `new Worker` thread, a cold `oam.fork()` and a fork
/// served by a pre-warmed isolate (fork.rs) behave alike: flags, the startup
/// check, 'online', the entry's resolution, the fatal path and the worker's
/// own process 'exit'. The caller sends `WorkerEvent::Exit`.
pub(crate) fn run_worker_on(
    rt: &mut super::JsRuntime,
    script_path: &Path,
    worker_data: Option<String>,
    thread_id: u64,
    from_parent: mpsc::Receiver<Vec<u8>>,
    to_parent: mpsc::Sender<WorkerEvent>,
    start: WorkerStart,
) -> i32 {
    let WorkerStart {
        pipe_stdout,
        pipe_stderr,
        exec_argv,
        flags_js,
    } = start;
    rt.set_process_argv(vec![
        "oam".to_string(),
        script_path.to_string_lossy().into_owned(),
    ]);

    let ctx = WorkerContext {
        inbox: std::sync::Arc::new(std::sync::Mutex::new(Some(from_parent))),
        outbox: to_parent.clone(),
        thread_id,
        worker_data,
        pipe_stdout,
        pipe_stderr,
        exec_argv: exec_argv.clone(),
    };

    if !exec_argv.is_empty() {
        let json = serde_json::to_string(&exec_argv).unwrap_or_else(|_| "[]".into());
        let _ = rt.execute_script(
            "<worker-exec-argv>",
            &format!("globalThis.process.execArgv = {json};"),
        );
        // node's process._eval for a worker: the last eval source its own
        // execArgv names (worker_thread defines it from the option value when
        // non-empty; measured v26.13.1 -- `-e 1` -> "1", `--eval=3` -> "3",
        // `-p 4` -> "4", `-e ""` and `--print=5` -> not defined). fork() reads
        // it to strip the eval pair from an inherited execArgv.
        if let Some(source) = eval_source_in(&exec_argv) {
            let json = serde_json::to_string(&source).unwrap_or_else(|_| "\"\"".into());
            let _ = rt.execute_script(
                "<worker-eval>",
                &format!(
                    "Object.defineProperty(globalThis.process, '_eval', {{ value: {json}, writable: false, enumerable: true, configurable: true }});"
                ),
            );
        }
    }
    // The worker's process-level flags (--no-warnings etc.), decided by its
    // own `execArgv` and `env` as node decides them (#370); a fresh isolate
    // would otherwise start with none of them.
    match flags_js {
        Some((js, resolved)) => {
            if !js.is_empty() {
                let _ = rt.execute_script("<flags>", &js);
            }
            // An option the worker's own flags make it refuse (a bad
            // --dns-result-order): node fails such a worker as it starts
            // (initializeDns), its fatal report printed by the worker and no
            // 'error' event for the parent, which sees exit code 1 (measured
            // on v22.22.2). Its own --trace-uncaught applies to the report.
            rt.sync_trace_uncaught();
            if let Err(report) = rt.check_startup_options() {
                eprint!("{report}");
                return 1;
            }
            // What a Worker this one creates with neither `env` nor
            // `execArgv` inherits.
            rt.isolate.set_slot(crate::CreatorFlags(resolved));
        }
        // No builder registered (an embedder without the CLI): the parent's
        // flags, and the worker's own `execArgv: ["--no-warnings"]`.
        None => {
            if let Some(js) = crate::inherited_flags_js() {
                let _ = rt.execute_script("<flags>", js);
            }
            if exec_argv.iter().any(|arg| arg == "--no-warnings") {
                let _ = rt.execute_script(
                    "<worker-flags>",
                    "for (const f of globalThis.process.listeners('warning')) \
                       if (f.name === 'onWarning') globalThis.process.removeListener('warning', f);",
                );
            }
            // Its own `--trace-uncaught`, as the CLI's flags prelude defines
            // it (picked up below with the rest).
            if exec_argv.iter().any(|arg| arg == "--trace-uncaught") {
                let _ = rt.execute_script(
                    "<worker-flags>",
                    "Object.defineProperty(globalThis, '__oamTraceUncaught', \
                       { value: true, writable: false, enumerable: false, configurable: false });",
                );
            }
            // Its own `--trace-warnings` / `--trace-deprecation` /
            // `--throw-deprecation`, defined on
            // its process as the CLI defines them on the main thread's, which
            // is where the default printer reads them. (With a builder, the
            // worker's resolved options carry them.)
            for (flag, name) in [
                ("--trace-warnings", "traceProcessWarnings"),
                ("--trace-deprecation", "traceDeprecation"),
                ("--throw-deprecation", "throwDeprecation"),
            ] {
                if exec_argv.iter().any(|arg| arg == flag) {
                    let _ = rt.execute_script(
                        "<worker-flags>",
                        &format!(
                            "Object.defineProperty(globalThis.process, '{name}', \
                               {{ value: true, writable: false, enumerable: true, configurable: true }});"
                        ),
                    );
                }
            }
        }
    }
    rt.sync_trace_uncaught();
    // Up and running, as node's worker posts it before loading its entry:
    // the parent's 'online' (after any message it could not have sent yet).
    let _ = to_parent.send(WorkerEvent::Online);
    // The entry is looked for on the worker's own thread, as node's is
    // (#287): its failure is the thread's error, handed to the parent whole,
    // and the thread exits 1.
    let (entry, kind) = match rt.worker_entry(script_path) {
        Ok(entry) => entry,
        Err(error) => {
            let _ = to_parent.send(WorkerEvent::Error(error));
            return 1;
        }
    };
    if let Err(diagnostics) = rt.execute_worker_as(&entry, kind, ctx) {
        // The run failed fatally. node's worker ends as
        // workerOnGlobalUncaughtException has it (#399): 'exit' with 1 on the
        // worker's own process first, then the error itself -- serialized,
        // not a rendered report, and printed by no one but a parent that
        // leaves 'error' unhandled -- and the thread exits with the exitCode
        // the listeners leave. A failure no value was thrown for (a module
        // that cannot be found or linked, a top-level await that never
        // settles) is reported by its message.
        let event = match rt.worker_fatal_exit() {
            Some(serialized) => WorkerEvent::Thrown(serialized),
            None => WorkerEvent::Error(oam_core::worker::WorkerError::message(
                diagnostics
                    .first()
                    .map(|d| d.message.clone())
                    .unwrap_or_else(|| "unknown worker error".to_string()),
            )),
        };
        let _ = to_parent.send(event);
        return rt.process_exit_code().unwrap_or(1);
    }
    // Node emits 'exit' on the worker's own process object before the thread
    // ends, and re-reads exitCode after (a handler may set it).
    rt.emit_process_exit();
    rt.process_exit_code().unwrap_or(0)
}

#[cfg(test)]
mod stack_tests {
    use super::*;

    /// Use `frames` x 64 KiB of native stack, so the thread dies of a stack
    /// overflow if it has less than that.
    #[inline(never)]
    fn burn(frames: usize) -> u8 {
        let mut buf = [0u8; 64 * 1024];
        std::hint::black_box(&mut buf);
        if frames == 0 {
            buf[0]
        } else {
            burn(frames - 1).wrapping_add(std::hint::black_box(buf[1]))
        }
    }

    /// #395: an op called at V8's JS limit runs its native frames in what the
    /// thread has left under that limit (~984 KiB below where the isolate
    /// starts). An isolate thread must be node's 4 MiB worker size, not Rust's
    /// 2 MiB default. 3 MiB of native frames fit only in the former; under
    /// the default this test process dies of "has overflowed its stack".
    #[test]
    fn isolate_threads_get_node_sized_stacks() {
        assert_eq!(ISOLATE_THREAD_STACK_SIZE, 4 * 1024 * 1024);
        let handle = spawn_isolate_thread("oam-stack-test".to_string(), || {
            std::hint::black_box(burn(48));
        })
        .expect("isolate thread spawns");
        handle
            .join()
            .expect("3 MiB of frames fit an isolate thread");
    }
}

#[cfg(test)]
mod entry_tests {
    use super::*;

    #[test]
    fn node_extname_keeps_the_dot_and_skips_a_leading_one() {
        // node v22.22.2's path.extname, measured.
        for (name, ext) in [
            ("w.js", ".js"),
            ("w.js.", "."),
            ("x.txt", ".txt"),
            ("noext", ""),
            (".hidden", ""),
            ("..x", ".x"),
            ("...", "."),
            ("a.b.c", ".c"),
        ] {
            assert_eq!(node_extname(&Path::new("dir").join(name)), ext, "{name}");
        }
        assert_eq!(node_extname(Path::new("dir/..")), "");
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn worker_env_reads_the_constructor_json() {
        let json = serde_json::json!({
            "pairs": [["B", "2"], ["A", "1"]],
            "fold": false,
            "base": [["PATH", "p"]],
        });
        let env = WorkerEnv::from_json(&json).expect("well-formed");
        assert_eq!(env.pairs, pairs(&[("B", "2"), ("A", "1")]), "order kept");
        assert_eq!(env.shared, None);
        assert!(!env.fold);
        assert!(!env.real);
        assert_eq!(env.base, pairs(&[("PATH", "p")]));

        let shared = serde_json::json!({ "shared": 7, "fold": true, "real": true, "base": [] });
        let env = WorkerEnv::from_json(&shared).expect("well-formed");
        assert_eq!(env.shared, Some(7));
        assert!(env.fold);
        assert!(env.real);
        assert!(env.pairs.is_empty());

        // `real` describes a shared store: an own store is never the real
        // environment, whatever the JSON says.
        let own = serde_json::json!({ "pairs": [], "real": true });
        assert!(!WorkerEnv::from_json(&own).expect("well-formed").real);
        let unrooted = serde_json::json!({ "shared": 8, "base": [] });
        assert!(!WorkerEnv::from_json(&unrooted).expect("well-formed").real);

        for bad in [
            serde_json::json!({ "pairs": [["A"]] }),
            serde_json::json!({ "pairs": [["A", 1]] }),
            serde_json::json!({ "pairs": "A=1" }),
            serde_json::json!({ "shared": "7" }),
        ] {
            assert!(WorkerEnv::from_json(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_shared_env_store_versions_every_write() {
        let id = shared_env_new(pairs(&[("A", "1")]));
        assert_eq!(shared_env_version(id), Some(0));
        assert_eq!(shared_env_set(id, "B", Some("2".into())), Some(1));
        assert_eq!(shared_env_set(id, "A", Some("one".into())), Some(2));
        assert_eq!(shared_env_set(id, "a", None), Some(3), "names are exact");
        assert_eq!(
            shared_env_read(id),
            Some((3, pairs(&[("A", "one"), ("B", "2")])))
        );
        assert_eq!(shared_env_set(id, "A", None), Some(4));
        assert_eq!(shared_env_read(id), Some((4, pairs(&[("B", "2")]))));
        assert_eq!(shared_env_version(u64::MAX), None);
        assert_eq!(shared_env_set(u64::MAX, "A", None), None);
    }

    #[test]
    fn eval_source_in_reads_the_last_eval_pair_or_one_token_spelling() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // node v26.13.1: `-e 1` -> "1", `-p 4` -> "4", `--eval=3` -> "3",
        // repeated pairs take the last, empty source and `--print=5` define
        // no `_eval` (the option value is falsy).
        assert_eq!(eval_source_in(&v(&["-e", "1"])).as_deref(), Some("1"));
        assert_eq!(eval_source_in(&v(&["-p", "4"])).as_deref(), Some("4"));
        assert_eq!(eval_source_in(&v(&["--eval=3"])).as_deref(), Some("3"));
        assert_eq!(
            eval_source_in(&v(&["--no-warnings", "-e", "1", "-e", "2"])).as_deref(),
            Some("2")
        );
        assert_eq!(eval_source_in(&v(&["-e", ""])), None);
        assert_eq!(eval_source_in(&v(&["--print", "5"])).as_deref(), Some("5"));
        assert_eq!(eval_source_in(&v(&["--no-warnings"])), None);
        assert_eq!(eval_source_in(&[]), None);
        // A dash-led next token is another flag, not the source: node's
        // worker reads `['-p','-e','code']` as source "code" and
        // `['-p','--no-warnings']` as no eval at all (measured v26.13.1).
        assert_eq!(
            eval_source_in(&v(&["-p", "-e", "code"])).as_deref(),
            Some("code")
        );
        assert_eq!(eval_source_in(&v(&["-p", "--no-warnings"])), None);
        assert_eq!(
            eval_source_in(&v(&["-p", "-p", "code"])).as_deref(),
            Some("code")
        );
        assert_eq!(
            eval_source_in(&v(&["--print", "--print", "code"])).as_deref(),
            Some("code")
        );
        assert_eq!(eval_source_in(&v(&["-e", "--no-warnings"])), None);
        // The bundled spellings. `-pe` writes then prints, as node's does
        // (measured v26.13.1: worker execArgv ['-pe','5'] -> _eval "5");
        // `-ep` is accepted here where node refuses it in a Worker's
        // execArgv with ERR_WORKER_INVALID_EXEC_ARGV
        // (docs/node-divergences.md, entry 70).
        assert_eq!(eval_source_in(&v(&["-pe", "5"])).as_deref(), Some("5"));
        assert_eq!(eval_source_in(&v(&["-ep", "5"])).as_deref(), Some("5"));
        // A one-token `--eval=` names an empty source (defined but falsy ->
        // no _eval; node refuses it in a Worker's execArgv with
        // ERR_WORKER_INVALID_EXEC_ARGV); a one-token `--print=6` does not set
        // the option node reads _eval from (measured v26.13.1: worker
        // execArgv ['--print=6'] -> no _eval).
        assert_eq!(eval_source_in(&v(&["--eval="])), None);
        assert_eq!(eval_source_in(&v(&["--print=6"])), None);
    }
}
