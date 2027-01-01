//! The Promise <-> Future bridge.
//!
//! JS-side: the natives object installed here (`__oam`: sleep, fetch,
//! WebSocket, fork, record/replay, ...; the node: surface's natives are
//! node_ops.rs) carries the built-in async surface. An async call creates a
//! V8 PromiseResolver, spawns the op future onto oam_core's tokio runtime,
//! and parks the resolver in the PendingOps slot keyed by op id (a callback
//! op parks a function instead).
//! Loop-side: `settle_completion` maps each OpCompletion back to its
//! resolver on the isolate thread (Done -> undefined, Text -> string,
//! Failed -> reject with Error).

use oam_core::{CoreRuntime, HandleKey, OpCompletion, OpId, OpOutcome};
use std::collections::HashMap;
use std::future::Future;

#[derive(Default)]
pub(crate) struct PendingOps {
    promises: HashMap<OpId, v8::Global<v8::PromiseResolver>>,
    /// Callback ops ([`spawn_handle_callback_op`]): settled by CALLING the
    /// function, from the loop, rather than by resolving a promise.
    callbacks: HashMap<OpId, v8::Global<v8::Function>>,
}

impl PendingOps {
    fn park(&mut self, id: OpId, resolver: v8::Global<v8::PromiseResolver>) {
        self.promises.insert(id, resolver);
    }
}

/// What settling one completion did, for the loop's tick point after it.
pub(crate) enum Settled {
    /// A promise settled, or a callback returned: run the tick point.
    Ran,
    /// A callback threw and an 'uncaughtException' listener took the error.
    /// node's InternalCallbackScope skips its tick drain for a callback that
    /// failed (`if (failed_) return;` in Close), as the timer path here does:
    /// what the callback queued runs at the next tick point.
    ThrewHandled,
    /// A callback threw and nothing took it: the run ends with this report.
    Fatal(Vec<oam_diagnostics::Diagnostic>),
}

macro_rules! core_runtime {
    ($scope:expr) => {{
        if let Err(e) = crate::ensure_core_runtime_in_scope($scope) {
            crate::throw_runtime_start_error($scope, &e);
            return;
        }
        match $scope.get_slot::<CoreRuntime>() {
            Some(rt) => rt,
            None => {
                let msg = v8::String::new($scope, "internal: runtime not initialized").unwrap();
                let exc = v8::Exception::error($scope, msg);
                $scope.throw_exception(exc);
                return;
            }
        }
    }};
}

macro_rules! core_runtime_mut {
    ($scope:expr) => {{
        if let Err(e) = crate::ensure_core_runtime_in_scope($scope) {
            crate::throw_runtime_start_error($scope, &e);
            return;
        }
        match $scope.get_slot_mut::<CoreRuntime>() {
            Some(rt) => rt,
            None => {
                let msg = v8::String::new($scope, "internal: runtime not initialized").unwrap();
                let exc = v8::Exception::error($scope, msg);
                $scope.throw_exception(exc);
                return;
            }
        }
    }};
}

macro_rules! pending_ops_mut {
    ($scope:expr) => {
        match $scope.get_slot_mut::<PendingOps>() {
            Some(ops) => ops,
            None => {
                let msg = v8::String::new($scope, "internal: pending ops not initialized").unwrap();
                let exc = v8::Exception::error($scope, msg);
                $scope.throw_exception(exc);
                return;
            }
        }
    };
}

/// Install the `oam` namespace object onto the global.
pub(crate) fn install(scope: &mut v8::PinScope<'_, '_>, context: v8::Local<v8::Context>) {
    let global = context.global(scope);
    let oam = v8::Object::new(scope);

    let bindings: [(&str, v8::Local<v8::Function>); 2] = [
        ("sleep", v8::Function::new(scope, op_sleep).unwrap()),
        (
            "readTextFile",
            v8::Function::new(scope, op_read_text_file).unwrap(),
        ),
    ];
    for (name, function) in bindings {
        let key = v8::String::new(scope, name).unwrap();
        oam.set(scope, key.into(), function.into());
    }

    let version_key = v8::String::new(scope, "version").unwrap();
    let version = v8::String::new(scope, env!("CARGO_PKG_VERSION")).unwrap();
    oam.set(scope, version_key.into(), version.into());

    let oam_key = v8::String::new(scope, "oam").unwrap();
    global.set(scope, oam_key.into(), oam.into());

    // __oam: the internal op table consumed by js/bootstrap.js. Not public
    // API; the bootstrap wraps these in web-shaped surfaces (fetch, ...).
    let internal = v8::Object::new(scope);
    let internal_bindings: [(&str, v8::Local<v8::Function>); 24] = [
        ("fetch", v8::Function::new(scope, op_fetch).unwrap()),
        // A fetch whose dispatcher has a `connect.lookup` hook parks before
        // dialling a host name; JS runs the hook and resumes or drops it.
        (
            "fetchContinue",
            v8::Function::new(scope, op_fetch_continue).unwrap(),
        ),
        // A fetch whose dispatcher has a `connect` function parks before
        // every connection; JS calls it and resumes with its socket, piped.
        (
            "fetchSupply",
            v8::Function::new(scope, op_fetch_supply).unwrap(),
        ),
        (
            "fetchAbandon",
            v8::Function::new(scope, op_fetch_abandon).unwrap(),
        ),
        // A lookup hook that answered called back again with a failure:
        // abandon the connection its answer is opening, if not connected.
        (
            "fetchLookupFail",
            v8::Function::new(scope, op_fetch_lookup_fail).unwrap(),
        ),
        // An aborted fetch (or a destroyed http.request) with no response
        // head yet: take its request off the wire.
        (
            "fetchCancel",
            v8::Function::new(scope, op_fetch_cancel).unwrap(),
        ),
        (
            "fetchBodyRead",
            v8::Function::new(scope, op_fetch_body_read).unwrap(),
        ),
        (
            "fetchBodyCancel",
            v8::Function::new(scope, op_fetch_body_cancel).unwrap(),
        ),
        (
            "fetchBodyTrailers",
            v8::Function::new(scope, op_fetch_body_trailers).unwrap(),
        ),
        // `destroy()` / `resetAndDestroy()` on the req.socket of an
        // http.request the transport carries: close its connection.
        (
            "fetchConnClose",
            v8::Function::new(scope, op_fetch_conn_close).unwrap(),
        ),
        // `agent.destroy()` for an agent that runs on the shared fetch
        // transport: drop every connection it has pooled (divergence 38).
        (
            "httpTransportDestroy",
            v8::Function::new(scope, op_http_transport_destroy).unwrap(),
        ),
        (
            "wsConnect",
            v8::Function::new(scope, op_ws_connect).unwrap(),
        ),
        ("wsSend", v8::Function::new(scope, op_ws_send).unwrap()),
        ("wsRecv", v8::Function::new(scope, op_ws_recv).unwrap()),
        ("wsClose", v8::Function::new(scope, op_ws_close).unwrap()),
        ("wsDrop", v8::Function::new(scope, op_ws_drop).unwrap()),
        // oam.fork() -- pre-warmed pool spawn.
        (
            "forkSpawn",
            v8::Function::new(scope, op_fork_spawn).unwrap(),
        ),
        // Record-replay ops (installed unconditionally; no-ops when mode=off).
        (
            "recordRng",
            v8::Function::new(scope, op_record_rng).unwrap(),
        ),
        (
            "replayRng",
            v8::Function::new(scope, op_replay_rng).unwrap(),
        ),
        (
            "recordDateNow",
            v8::Function::new(scope, op_record_date_now).unwrap(),
        ),
        (
            "replayDateNow",
            v8::Function::new(scope, op_replay_date_now).unwrap(),
        ),
        (
            "recordPerfNow",
            v8::Function::new(scope, op_record_perf_now).unwrap(),
        ),
        (
            "replayPerfNow",
            v8::Function::new(scope, op_replay_perf_now).unwrap(),
        ),
        // Generated -> source position remap for transpiled files
        // (Error.prepareStackTrace in js/bootstrap.js is the consumer).
        (
            "mapPosition",
            v8::Function::new(scope, op_map_position).unwrap(),
        ),
    ];
    for (name, function) in internal_bindings {
        let key = v8::String::new(scope, name).unwrap();
        internal.set(scope, key.into(), function.into());
    }
    let internal_key = v8::String::new(scope, "__oam").unwrap();
    global.set(scope, internal_key.into(), internal.into());
}

/// The shared shape of every async binding (node_ops fs natives ride it
/// too): create the promise, hand the op to the runtime through `spawn`,
/// park the resolver under the op id it returns, return the promise via `rv`.
fn spawn_with(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    spawn: impl FnOnce(&mut CoreRuntime) -> OpId,
) {
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        let message = v8::String::new(scope, "failed to create promise").unwrap();
        let exception = v8::Exception::error(scope, message);
        scope.throw_exception(exception);
        return;
    };
    let promise = resolver.get_promise(scope);
    let resolver = v8::Global::new(scope, resolver);

    let id = spawn(core_runtime_mut!(scope));
    pending_ops_mut!(scope).park(id, resolver);

    rv.set(promise.into());
}

/// Spawn `op` and return its promise via `rv`.
pub(crate) fn spawn_op(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    op: impl Future<Output = OpOutcome> + Send + 'static,
) {
    spawn_with(scope, rv, |core| core.spawn_op(op));
}

/// Like `spawn_op`, for an op node runs on its libuv threadpool: fs,
/// `dns.lookup` / `dns.lookupService`, async zlib. On unix the loop runs the
/// V8 tasks its settling posts before anything else, as libuv's single
/// `uv__async_io` pass does (`oam_core::OpClass`, #503). Not for sockets,
/// pipes, child processes, c-ares resolves or timers: node delivers those
/// from the poller, and their tasks wait for the next poll.
pub(crate) fn spawn_threadpool_op(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    op: impl Future<Output = OpOutcome> + Send + 'static,
) {
    spawn_with(scope, rv, |core| core.spawn_threadpool_op(op));
}

/// [`spawn_threadpool_op`] for an op that can change the filesystem layout --
/// `fs.rename`, `symlink`, `link`, `unlink`, `rm`, `mkdir`, `mkdtemp`,
/// `writeFile`, and `fs.open` with a writing flag (a create or truncate) --
/// not plain fd writes, since a writing open already announced the create or
/// truncate: the resolver's realpath and package-scope memos are dropped
/// once the op's work is done, whether it succeeded, failed or panicked
/// partway (a partial `rm` is still a change). Announced from the op's task
/// once its work returns, not when it is spawned (the work may not have run
/// yet); the announce is process-wide
/// (`oam_loader::default_fs_layout_changed`), so the isolate thread dropping
/// its memos does not depend on which thread this ran on.
pub(crate) fn spawn_fs_layout_op(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    op: impl Future<Output = OpOutcome> + Send + 'static,
) {
    spawn_with(scope, rv, |core| {
        core.spawn_threadpool_op(async move {
            /// Announced on drop as well as at the end, so a panic inside the
            /// op's poll still drops stale memos left by a partial mutation.
            struct AnnounceOnDrop;
            impl Drop for AnnounceOnDrop {
                fn drop(&mut self) {
                    oam_loader::default_fs_layout_changed();
                }
            }
            let _announce = AnnounceOnDrop;
            op.await
        })
    });
}

/// Like `spawn_op`, but the op belongs to a handle JS can `ref()` /
/// `unref()` -- a socket's read, a server's accept, the stdin read: it keeps
/// the event loop alive only while the handle is referenced, and the runtime
/// remembers it under `key` so a later flip reaches it while it is still
/// blocked in the OS (see `CoreRuntime::spawn_handle_op`).
pub(crate) fn spawn_handle_op(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    key: HandleKey,
    op: impl Future<Output = OpOutcome> + Send + 'static,
) {
    spawn_with(scope, rv, |core| core.spawn_handle_op(key, op));
}

/// Like `spawn_handle_op`, but the op settles by calling `callback(err,
/// value)` from the event loop instead of through a promise: node's
/// MakeCallback, for a handle whose every event is its own callback (an
/// `fs.watch` watcher's `onchange`). A promise reaction runs inside a
/// microtask checkpoint, so what a listener queued with `process.nextTick`
/// ran after its promise jobs, and a listener's throw rejected the reaction's
/// promise -- an 'unhandledRejection' where node has an 'uncaughtException'.
/// `err` and `value` are what the promise form would reject or resolve with.
pub(crate) fn spawn_handle_callback_op(
    scope: &mut v8::PinScope<'_, '_>,
    key: HandleKey,
    op: impl Future<Output = OpOutcome> + Send + 'static,
    callback: v8::Local<'_, v8::Function>,
) {
    let callback = v8::Global::new(scope, callback);
    let id = core_runtime_mut!(scope).spawn_handle_op(key, op);
    pending_ops_mut!(scope).callbacks.insert(id, callback);
}

/// Like `spawn_op`, but the op does NOT keep the event loop alive. For
/// passive watchers whose trigger may never arrive.
pub(crate) fn spawn_op_unref(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    op: impl Future<Output = OpOutcome> + Send + 'static,
) {
    spawn_with(scope, rv, |core| core.spawn_op_unref(op));
}

/// `__oam.mapPosition(file, line, column) -> [line, column] | null`:
/// generated -> source position through the loader's source-map registry.
/// `line` and `column` are 1-based on both sides (the JS `CallSite`
/// convention; the registry speaks 0-based columns, converted here). Null
/// when the file has no registered map or the position has no mapping --
/// the caller keeps the generated position.
fn op_map_position(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    rv.set(v8::null(scope).into());
    let Some(file) = args.get(0).to_string(scope) else {
        return;
    };
    let file = file.to_rust_string_lossy(scope);
    let line = args.get(1).uint32_value(scope).unwrap_or(0);
    let column = args.get(2).uint32_value(scope).unwrap_or(0);
    if line == 0 || column == 0 {
        return;
    }
    let Some((src_line, src_col)) = oam_loader::sourcemap::lookup(&file, line, column - 1) else {
        return;
    };
    let out = v8::Array::new(scope, 2);
    let line_v8 = v8::Number::new(scope, f64::from(src_line));
    let col_v8 = v8::Number::new(scope, f64::from(src_col + 1));
    out.set_index(scope, 0, line_v8.into());
    out.set_index(scope, 1, col_v8.into());
    rv.set(out.into());
}

fn op_sleep(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let ms = args.get(0).number_value(scope).unwrap_or(0.0);
    let ms = if ms.is_finite() && ms > 0.0 {
        ms as u64
    } else {
        0
    };
    spawn_op(scope, &mut rv, oam_core::ops::sleep(ms));
}

fn op_read_text_file(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = args.get(0).to_string(scope) else {
        let message = v8::String::new(scope, "readTextFile requires a path").unwrap();
        let exception = v8::Exception::type_error(scope, message);
        scope.throw_exception(exception);
        return;
    };
    // The path as an fs op takes it (`FsPath`: namespaced on Windows), so
    // the path the permission check judges is the path that is read.
    let path = oam_core::FsPath::new(path.to_rust_string_lossy(scope));
    if let Err(denial) = crate::node_ops::permissions_of(scope).check_read_path(&path) {
        crate::node_ops::throw_permission_denied(scope, &denial);
        return;
    }
    spawn_threadpool_op(scope, &mut rv, oam_core::ops::read_text_file(path));
}

fn op_fetch(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(wire) = args.get(0).to_string(scope) else {
        let message = v8::String::new(scope, "fetch op requires a request payload").unwrap();
        let exception = v8::Exception::type_error(scope, message);
        scope.throw_exception(exception);
        return;
    };
    let wire = wire.to_rust_string_lossy(scope);
    let mut request = match oam_core::ops::parse_fetch_request(&wire) {
        Ok(request) => request,
        Err(message) => {
            let message = v8::String::new(scope, &message).unwrap();
            let exception = v8::Exception::type_error(scope, message);
            scope.throw_exception(exception);
            return;
        }
    };
    // Net permission gate. The same check goes into the transport's loop,
    // which asks it again about every host the fetch is about to dial:
    // checking only the URL JS passed in let a granted host's 302 lead the
    // fetch anywhere (a host the grant never named, loopback, a metadata
    // address). Here it is asked about the initial URL synchronously, so a
    // refused URL throws before anything starts; `None` = every host granted.
    let permissions = crate::node_ops::permissions_of(scope);
    let net_check = crate::permissions::fetch_net_check(&permissions);
    if let Some(check) = &net_check {
        let parsed = ada_url::Url::parse(&request.url, None).ok();
        let host = parsed
            .as_ref()
            .map(|u| u.hostname().to_string())
            .unwrap_or_default();
        let port = parsed
            .as_ref()
            .map(crate::permissions::url_net_port)
            .unwrap_or_default();
        let target = oam_core::http_client::NetTarget { host: &host, port };
        if let Err(denial) = check(&target) {
            let exception =
                crate::node_ops::access_denied_error(scope, &denial.permission, &denial.resource);
            scope.throw_exception(exception);
            return;
        }
    }
    // The id JS will cancel this fetch by (`fetchCancel`), if it passed one.
    // Registered here, before the op is spawned, so a cancel in the same
    // tick as the call finds it.
    let cancel_id = args.get(1);
    let cancel_id = cancel_id
        .is_number()
        .then(|| cancel_id.number_value(scope).unwrap_or(0.0) as u64);
    let core = core_runtime!(scope);
    let transport = core.http_client();
    let bodies = core.bodies();
    let ids = core.body_ids();
    let outbound = core.outbound_bodies();
    let continuations = core.fetch_continuations();
    // http.request's sent signal: its sending half rides with the request.
    if let Some(handle) = request.sent_signal {
        request.dispatched = oam_core::http_client::sent::take(&core.sent_signals(), handle);
    }
    let cancel =
        cancel_id.map(|id| oam_core::ops::FetchCancel::register(&core.fetch_cancels(), id));
    // A connect.lookup dispatcher's pool, claimed now, while JS waits: its
    // close() in the same tick as this fetch must find the pool to drop.
    request.claim_agent_pool(&transport);
    spawn_op(
        scope,
        &mut rv,
        oam_core::ops::fetch(
            transport,
            request,
            bodies,
            ids,
            outbound,
            continuations,
            net_check,
            cancel,
        ),
    );
}

/// `__oam.fetchContinue(token, answerJson)`: resume the fetch parked under
/// `token` with its lookup hook's answer (`{"ips": [...]}`). Settles like
/// `fetch`: a response, a failure, or the next hop's lookup request. The
/// hop's HOST was checked against the `--permission` net grant before it
/// parked (the parked loop carries the check from `op_fetch`, and asks it
/// about every later hop too).
///
/// Every address the hook hands back IS checked here, because the hook
/// decides where the grant's host is dialled. The check before the park sees
/// only the host NAME, so `--allow-net=granted.invalid` plus a hook answering
/// `127.0.0.1` used to be a grant to connect ANYWHERE -- to loopback, to a
/// link-local metadata address, to an RFC 1918 host -- while the wire still
/// carried the granted name. An address is checked exactly as a URL naming it
/// directly would be ([`crate::permissions::lookup_answer_resource`]: an IPv6
/// answer bracketed and canonical) on the parked hop's port, so
/// `--allow-net=127.0.0.1` still admits a hook that answers `127.0.0.1`,
/// `--allow-net=[::1]` one that answers `::1`, `--allow-net=127.0.0.1:8080`
/// a `127.0.0.1` answer for a hop to port 8080 (and no other port), and
/// `--allow-net` (all) costs nothing.
///
/// A refused answer drops the parked fetch before the op throws. The op is
/// what consumes the entry, and bootstrap.js does not abandon after a throw,
/// so without that the fetch's state stayed parked for the rest of the run.
fn op_fetch_continue(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let token = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let Some(answer) = args.get(1).to_string(scope) else {
        let message = v8::String::new(scope, "fetchContinue requires a lookup answer").unwrap();
        let exception = v8::Exception::type_error(scope, message);
        scope.throw_exception(exception);
        return;
    };
    let answer = answer.to_rust_string_lossy(scope);
    let permissions = crate::node_ops::permissions_of(scope);
    if !matches!(permissions.net, crate::permissions::PermValue::All) {
        // The shape the op itself parses (`resume_with_answer`'s `Lookup`).
        #[derive(serde::Deserialize)]
        struct Answer {
            ips: Vec<String>,
        }
        // The hop's port comes from the parked fetch, never from JS. A token
        // that parks nothing (the outer `None`) has no port and dials
        // nothing: the op fails it. A malformed answer is not this gate's
        // business either: the op itself reports it, with its own message.
        let continuations = core_runtime!(scope).fetch_continuations();
        let parked = oam_core::ops::fetch_parked_port(token, &continuations);
        if let (Some(port), Ok(parsed)) = (parked, serde_json::from_str::<Answer>(&answer)) {
            for ip in &parsed.ips {
                let resource = crate::permissions::lookup_answer_resource(ip);
                // A hop that is parked but has no port to name (neither its
                // own nor its scheme's default) cannot be matched against a
                // grant, and the op would still resume it with these
                // addresses: none is admitted for it.
                let verdict = match port {
                    Some(port) => permissions.check_net_target(&resource, port),
                    None => Err(crate::permissions::PermissionDenial {
                        permission: "Net",
                        resource,
                    }),
                };
                if let Err(denial) = verdict {
                    oam_core::ops::fetch_abandon(token, &continuations);
                    crate::node_ops::throw_permission_denied(scope, &denial);
                    return;
                }
            }
        }
    }
    let core = core_runtime!(scope);
    let bodies = core.bodies();
    let ids = core.body_ids();
    let continuations = core.fetch_continuations();
    spawn_op(
        scope,
        &mut rv,
        oam_core::ops::fetch_continue(token, answer, bodies, ids, continuations),
    );
}

/// `__oam.fetchSupply(token, pipeId, h2)`: resume the connector-mode fetch
/// parked under `token` with the connection its dispatcher's `connect`
/// function returned -- the near end of pipe `pipeId` (a `tlsPipeOpen` pipe),
/// which JS pumps to and from that socket. Settles like `fetch`. The hop's host was
/// checked against the `--permission` net grant before it parked, and the
/// socket itself was opened through net / tls, which check what they dial.
/// A pipe that is gone fails the op and drops the parked fetch.
fn op_fetch_supply(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let token = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let pipe_id = args.get(1).number_value(scope).unwrap_or(-1.0);
    let h2 = args.get(2).boolean_value(scope);
    let core = core_runtime!(scope);
    let continuations = core.fetch_continuations();
    let io = if pipe_id >= 0.0 {
        oam_core::byte_pipe::take_near(&core.tls_pipes(), pipe_id as u64)
    } else {
        None
    };
    let Some(io) = io else {
        oam_core::ops::fetch_abandon(token, &continuations);
        let message = format!("fetch: connection pipe {pipe_id} is gone");
        spawn_op(scope, &mut rv, async move {
            oam_core::OpOutcome::Failed(message)
        });
        return;
    };
    let bodies = core.bodies();
    let ids = core.body_ids();
    spawn_op(
        scope,
        &mut rv,
        oam_core::ops::fetch_supply(token, io, h2, bodies, ids, continuations),
    );
}

/// `__oam.fetchAbandon(token)`, synchronous: drop the fetch parked under
/// `token` (its hook failed or the fetch was aborted). Returns whether it was
/// still parked; an untaken streamed request body is released with it.
fn op_fetch_abandon(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let token = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let continuations = core_runtime!(scope).fetch_continuations();
    let dropped = oam_core::ops::fetch_abandon(token, &continuations);
    rv.set(v8::Boolean::new(scope, dropped).into());
}

/// `__oam.fetchLookupFail(token)`, synchronous: the `connect.lookup` hook
/// that answered lookup `token` called back again with a failure (#169).
/// Abandons the connection that answer is opening if it has not connected
/// yet, and returns whether it did; JS then fails the fetch with the hook's
/// failure as the cause. Once connected, the hook's later callbacks are
/// ignored, as node ignores them (`HttpTransport::fail_lookup`).
fn op_fetch_lookup_fail(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let token = args.get(0).number_value(scope).unwrap_or(-1.0);
    let failed = token >= 0.0
        && token.fract() == 0.0
        && token <= u64::MAX as f64
        && core_runtime!(scope).http_client().fail_lookup(token as u64);
    rv.set(v8::Boolean::new(scope, failed).into());
}

/// `__oam.fetchCancel(id)`, synchronous: cancel the fetch started as
/// `__oam.fetch(request, id)` if it has no response head yet -- its request
/// comes off the wire (the connection closes, or the h2 stream resets) and
/// its op fails. Returns whether there was such a fetch; one that already has
/// its head is not touched (its body has its own cancel).
fn op_fetch_cancel(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let cancels = core_runtime!(scope).fetch_cancels();
    let cancelled = oam_core::ops::fetch_cancel(id, &cancels);
    rv.set(v8::Boolean::new(scope, cancelled).into());
}

/// `httpTransportDestroy()`: drop every connection the shared fetch transport
/// has pooled -- `agent.destroy()` for an agent that runs on it (divergence
/// 38). The owned pool (#216) evicts promptly where hyper-util's could not.
fn op_http_transport_destroy(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    core_runtime!(scope).http_client().destroy_pool();
}

/// `__oam.fetchConnClose(connection, reset, lease)`, synchronous: close the
/// transport connection a response named as `socket.connection` -- with a
/// reset (SO_LINGER 0) when `reset` -- whether it is carrying that response
/// or idle in the pool after it. One already gone, or taken since by
/// another request (its checkout is no longer `socket.lease`), is left
/// alone.
fn op_fetch_conn_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let connection = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let reset = args.get(1).is_true();
    let lease = args.get(2);
    let lease = lease
        .is_number()
        .then(|| lease.number_value(scope).unwrap_or(0.0) as u64);
    oam_core::http_client::close_connection(connection, reset, lease);
}

fn op_fetch_body_read(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let bodies = core_runtime!(scope).bodies();
    let cancelled = core_runtime!(scope).cancelled_bodies();
    let cancel_signal = core_runtime!(scope).body_cancel_signal();
    spawn_op(
        scope,
        &mut rv,
        oam_core::ops::fetch_body_read(bodies, cancelled, cancel_signal, handle),
    );
}

/// Synchronous: `fetchBodyTrailers(handle)` -> JSON `[[name, value], ...]`
/// of the trailer section of a body read to its end, or undefined when it
/// had none (`oam_core::ops::fetch_body_trailers`). http.request's response
/// fills `trailers` / `rawTrailers` from it.
fn op_fetch_body_trailers(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = args.get(0).number_value(scope).unwrap_or(-1.0);
    if handle < 0.0 {
        return;
    }
    let bodies = core_runtime!(scope).bodies();
    let Some(pairs) = oam_core::ops::fetch_body_trailers(&bodies, handle as u64) else {
        return;
    };
    let json = serde_json::to_string(&pairs).unwrap_or_else(|_| "[]".to_string());
    if let Some(value) = v8::String::new(scope, &json) {
        rv.set(value.into());
    }
}

/// Synchronous: drop the stored body (connection closes). Safe to call
/// on an already-drained handle, which leaves nothing behind. A handle absent
/// from the registry because its read is IN FLIGHT (remove-await-reinsert)
/// is tombstoned and its read woken, so the returning read drops the body
/// instead of reviving it (`oam_core::ops::fetch_body_cancel`).
fn op_fetch_body_cancel(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let bodies = core_runtime!(scope).bodies();
    let cancelled = core_runtime!(scope).cancelled_bodies();
    let cancel_signal = core_runtime!(scope).body_cancel_signal();
    oam_core::ops::fetch_body_cancel(&bodies, &cancelled, &cancel_signal, handle);
}

fn op_ws_connect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(wire) = args.get(0).to_string(scope) else {
        let message = v8::String::new(scope, "wsConnect requires a JSON payload").unwrap();
        let exception = v8::Exception::type_error(scope, message);
        scope.throw_exception(exception);
        return;
    };
    let wire = wire.to_rust_string_lossy(scope);
    let parsed: serde_json::Value = match serde_json::from_str(&wire) {
        Ok(v) => v,
        Err(e) => {
            let message =
                v8::String::new(scope, &format!("wsConnect: malformed payload: {e}")).unwrap();
            let exception = v8::Exception::type_error(scope, message);
            scope.throw_exception(exception);
            return;
        }
    };
    let url = parsed["url"].as_str().unwrap_or("").to_string();
    let protocols: Vec<String> = parsed["protocols"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    // `WebSocketInit.headers`, as [name, value] pairs.
    let headers: Vec<(String, String)> = parsed["headers"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|pair| {
                    Some((
                        pair.get(0)?.as_str()?.to_string(),
                        pair.get(1)?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();

    {
        // `host:port`, as fetch and net.connect are checked: a port-scoped
        // grant admits a socket to its own port (80 for ws:, 443 for wss:).
        let parsed = ada_url::Url::parse(&url, None).ok();
        let host = parsed
            .as_ref()
            .map(|u| u.hostname().to_string())
            .unwrap_or_default();
        let port = parsed
            .as_ref()
            .map(crate::permissions::url_net_port)
            .unwrap_or_default();
        if let Err(denial) = crate::node_ops::permissions_of(scope).check_net_target(&host, port) {
            crate::node_ops::throw_permission_denied(scope, &denial);
            return;
        }
    }
    let core = core_runtime!(scope);
    // The near end of the pipe JS pumps a dispatcher's connection through
    // (`pipe`, a `tlsPipeOpen` pipe), when a `connect` function made it.
    let supplied = match parsed["pipe"].as_u64() {
        Some(pipe) => match oam_core::byte_pipe::take_near(&core.tls_pipes(), pipe) {
            Some(io) => Some(io),
            None => {
                let message = format!("WebSocket: connection pipe {pipe} is gone");
                spawn_op(scope, &mut rv, async move {
                    oam_core::OpOutcome::Failed(message)
                });
                return;
            }
        },
        None => None,
    };
    let registry = core.ws();
    let ids = core.body_ids();
    let connect = oam_core::websocket::WsConnect {
        url,
        protocols,
        headers,
        supplied,
    };
    spawn_op(
        scope,
        &mut rv,
        oam_core::websocket::ws_connect(registry, ids, connect),
    );
}

fn op_ws_send(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let is_binary = args.get(2).boolean_value(scope);
    let message = if is_binary {
        if let Ok(ab) = v8::Local::<v8::ArrayBufferView>::try_from(args.get(1)) {
            let len = ab.byte_length();
            let mut buf = vec![0u8; len];
            ab.copy_contents(&mut buf);
            tokio_tungstenite::tungstenite::Message::Binary(buf)
        } else {
            let text = args
                .get(1)
                .to_string(scope)
                .map(|s| s.to_rust_string_lossy(scope))
                .unwrap_or_default();
            tokio_tungstenite::tungstenite::Message::Binary(text.into_bytes())
        }
    } else {
        let text = args
            .get(1)
            .to_string(scope)
            .map(|s| s.to_rust_string_lossy(scope))
            .unwrap_or_default();
        tokio_tungstenite::tungstenite::Message::Text(text)
    };
    let registry = core_runtime!(scope).ws();
    if let Err(msg) = oam_core::websocket::ws_send_sync(&registry, handle, message) {
        let msg_v8 = v8::String::new(scope, &msg).unwrap();
        let exception = v8::Exception::error(scope, msg_v8);
        scope.throw_exception(exception);
    }
}

fn op_ws_recv(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let registry = core_runtime!(scope).ws();
    spawn_op(
        scope,
        &mut rv,
        oam_core::websocket::ws_recv(registry, handle),
    );
}

fn op_ws_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let code = args.get(1).number_value(scope).unwrap_or(1000.0) as u16;
    let reason = args
        .get(2)
        .to_string(scope)
        .map(|s| s.to_rust_string_lossy(scope))
        .unwrap_or_default();
    let registry = core_runtime!(scope).ws();
    spawn_op(
        scope,
        &mut rv,
        oam_core::websocket::ws_close(registry, handle, code, reason),
    );
}

fn op_ws_drop(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let registry = core_runtime!(scope).ws();
    oam_core::websocket::ws_drop(&registry, handle);
}

/// Settle one completed op against its parked resolver. Runs on the isolate
/// thread inside the event loop's TryCatch.
pub(crate) fn settle_completion(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    completion: OpCompletion,
) -> Settled {
    // A V8 foreground-task wake (platform.rs): it only had to interrupt the
    // loop's wait; the loop runs the queued tasks itself.
    if completion.id == oam_core::PLATFORM_TASK_OP_ID {
        return Settled::Ran;
    }
    // Inbound OS signal: no parked resolver (it was never a spawn_op). Emit the
    // named event on `process` so JS listeners fire; a present listener also
    // means the OS default was already suppressed at install time. If nothing
    // listens, emit is a benign no-op (a signal watcher can outlive its last
    // listener by a turn on the remove path).
    if completion.id == oam_core::SIGNAL_OP_ID {
        if let OpOutcome::Signal(name) = completion.outcome {
            crate::modules::emit_process_event(tc, &name, &[]);
        }
        return Settled::Ran;
    }
    let parked = tc.get_slot_mut::<PendingOps>().and_then(|pending| {
        if let Some(resolver) = pending.promises.remove(&completion.id) {
            Some((Some(resolver), None))
        } else {
            pending
                .callbacks
                .remove(&completion.id)
                .map(|callback| (None, Some(callback)))
        }
    });
    let Some((resolver, callback)) = parked else {
        // Op from a previous execute_module run whose map was reset: ignore.
        return Settled::Ran;
    };
    let resolver = match resolver {
        Some(resolver) => v8::Local::new(tc, &resolver),
        // A callback op settles through a promise of its own that nothing
        // observes, so every outcome below is shaped exactly as an awaited
        // op's. Marked handled BEFORE it can reject: an unobserved rejection
        // would otherwise reach the unhandled-rejection tracker.
        None => {
            let Some(resolver) = v8::PromiseResolver::new(tc) else {
                return Settled::Ran;
            };
            resolver.get_promise(tc).mark_as_handled();
            resolver
        }
    };
    settle_outcome(tc, resolver, completion.outcome);
    let Some(callback) = callback else {
        return Settled::Ran;
    };
    // node's MakeCallback shape: the callback is called from the loop, not
    // from a promise reaction, so what it queues drains in node's order at
    // the tick point after it (process.nextTick first, then microtasks) and
    // a throw is an uncaught exception, not a rejection.
    let promise = resolver.get_promise(tc);
    let undefined: v8::Local<v8::Value> = v8::undefined(tc).into();
    let args = match promise.state() {
        v8::PromiseState::Fulfilled => [undefined, promise.result(tc)],
        v8::PromiseState::Rejected => [promise.result(tc), undefined],
        // A Signal outcome on a non-signal id (see settle_outcome): nothing
        // to report.
        v8::PromiseState::Pending => return Settled::Ran,
    };
    let callback = v8::Local::new(tc, &callback);
    if callback.call(tc, undefined, &args).is_none() {
        return match crate::modules::handle_uncaught_throw(tc, "callback") {
            None => Settled::ThrewHandled,
            Some(failure) => Settled::Fatal(failure),
        };
    }
    Settled::Ran
}

/// Resolve or reject `resolver` with what `outcome` carries.
fn settle_outcome(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    resolver: v8::Local<'_, v8::PromiseResolver>,
    outcome: OpOutcome,
) {
    match outcome {
        OpOutcome::Done => {
            let value: v8::Local<v8::Value> = v8::undefined(tc).into();
            resolver.resolve(tc, value);
        }
        OpOutcome::Text(text) => match v8::String::new(tc, &text) {
            Some(value) => {
                resolver.resolve(tc, value.into());
            }
            None => {
                let message = v8::String::new(tc, "op result too long for V8 string").unwrap();
                let exception = v8::Exception::error(tc, message);
                resolver.reject(tc, exception);
            }
        },
        OpOutcome::Json(json) => {
            let parsed = v8::String::new(tc, &json).and_then(|s| v8::json::parse(tc, s));
            match parsed {
                Some(value) => {
                    resolver.resolve(tc, value);
                }
                None => {
                    let message =
                        v8::String::new(tc, "op produced an unparseable payload").unwrap();
                    let exception = v8::Exception::error(tc, message);
                    resolver.reject(tc, exception);
                }
            }
        }
        OpOutcome::Stat(record) => match crate::node_ops::stat_record_array(tc, &record) {
            Some(value) => {
                resolver.resolve(tc, value);
            }
            None => {
                let message = v8::String::new(tc, "op produced an unviewable stat").unwrap();
                let exception = v8::Exception::error(tc, message);
                resolver.reject(tc, exception);
            }
        },
        OpOutcome::Listing(listing) => match crate::node_ops::listing_value(tc, &listing) {
            Some(value) => {
                resolver.resolve(tc, value);
            }
            None => {
                let message = v8::String::new(tc, "op result too long for V8 string").unwrap();
                let exception = v8::Exception::error(tc, message);
                resolver.reject(tc, exception);
            }
        },
        OpOutcome::Bytes(bytes) => {
            let len = bytes.len();
            let store = v8::ArrayBuffer::new_backing_store_from_bytes(bytes.into_boxed_slice())
                .make_shared();
            let buffer = v8::ArrayBuffer::with_backing_store(tc, &store);
            match v8::Uint8Array::new(tc, buffer, 0, len) {
                Some(array) => {
                    resolver.resolve(tc, array.into());
                }
                None => {
                    let message =
                        v8::String::new(tc, "op produced an unviewable byte payload").unwrap();
                    let exception = v8::Exception::error(tc, message);
                    resolver.reject(tc, exception);
                }
            }
        }
        OpOutcome::Failed(message) => {
            let message = v8::String::new(tc, &message)
                .unwrap_or_else(|| v8::String::new(tc, "op failed").unwrap());
            let exception = v8::Exception::error(tc, message);
            resolver.reject(tc, exception);
        }
        OpOutcome::NodeFailed {
            code,
            message,
            syscall,
            path,
            errno,
            hostname,
            address,
            port,
            dest,
            win_error,
        } => {
            let fields = SysFields {
                code: &code,
                message: &message,
                errno,
                syscall: syscall.as_deref(),
                path: path.as_deref(),
                dest: dest.as_deref(),
                hostname: hostname.as_deref(),
                address: address.as_deref(),
                port,
                win_error,
            };
            let error = sys_error(tc, &fields);
            let error = v8::Local::new(tc, &error);
            resolver.reject(tc, error);
        }
        OpOutcome::NodeAggregateFailed { errors } => {
            let error = aggregate_error(tc, &errors);
            let error = v8::Local::new(tc, &error);
            resolver.reject(tc, error);
        }
        // A TLS certificate refusal carrying the peer's chain (#198): the same
        // coded error a `NodeFailed` builds, with the two base64 chains hung
        // on it for tls.connect's JS to read into the socket before it builds
        // `err.cert`. The JS deletes them, so the error's own keys stay node's.
        OpOutcome::NodeCertRefused {
            code,
            message,
            peer_certificates,
            store_issuers,
        } => {
            let fields = SysFields {
                code: &code,
                message: &message,
                errno: None,
                syscall: None,
                path: None,
                dest: None,
                hostname: None,
                address: None,
                port: None,
                win_error: None,
            };
            let error = sys_error(tc, &fields);
            let error = v8::Local::new(tc, &error);
            if let Ok(obj) = v8::Local::<v8::Object>::try_from(error) {
                set_string_array(tc, obj, "peerCertificates", &peer_certificates);
                set_string_array(tc, obj, "storeIssuers", &store_issuers);
            }
            resolver.reject(tc, error);
        }
        // A connection its peer closed under an HTTP client request: an
        // `UND_ERR_SOCKET` error with the socket's facts hung on it as
        // `socket` (undici's keys), from which the JS builds the error its
        // caller reports -- undici's SocketError for fetch, node's `socket
        // hang up` / `aborted` for http.request.
        OpOutcome::SocketClosed { message, socket } => {
            let fields = SysFields {
                code: "UND_ERR_SOCKET",
                message: &message,
                errno: None,
                syscall: None,
                path: None,
                hostname: None,
                address: None,
                port: None,
                dest: None,
                win_error: None,
            };
            let error = sys_error(tc, &fields);
            let error = v8::Local::new(tc, &error);
            if let Ok(obj) = v8::Local::<v8::Object>::try_from(error)
                && let Ok(json) = serde_json::to_string(&socket)
                && let Some(text) = v8::String::new(tc, &json)
                && let Some(value) = v8::json::parse(tc, text)
                && let Some(key) = v8::String::new(tc, "socket")
            {
                obj.create_data_property(tc, key.into(), value);
            }
            resolver.reject(tc, error);
        }
        // The error a synchronous gate throws, rejected instead: a refusal
        // the op raised mid-flight must read exactly like one raised at entry.
        OpOutcome::AccessDenied(denial) => {
            let error =
                crate::node_ops::access_denied_error(tc, &denial.permission, &denial.resource);
            resolver.reject(tc, error);
        }
        // Handled by the SIGNAL_OP_ID early return above; a Signal outcome on a
        // non-signal id would be a logic error — drop it rather than resolve.
        OpOutcome::Signal(_) => {}
    }
}

/// One system error's fields, borrowed from a `NodeFailed` or a
/// `NodeSysError` (which has no path).
struct SysFields<'a> {
    code: &'a str,
    message: &'a str,
    errno: Option<i32>,
    syscall: Option<&'a str>,
    path: Option<&'a str>,
    /// A two-path fs call's second path (`err.dest`).
    dest: Option<&'a str>,
    hostname: Option<&'a str>,
    address: Option<&'a str>,
    port: Option<u16>,
    /// The Win32 code behind an `UNKNOWN` (#450): a non-enumerable `winError`
    /// on the error, as the sync natives' `keep_win32_code` sets it.
    win_error: Option<u32>,
}

impl<'a> SysFields<'a> {
    fn of(err: &'a oam_core::NodeSysError) -> Self {
        SysFields {
            code: &err.code,
            message: &err.message,
            errno: err.errno,
            syscall: err.syscall.as_deref(),
            path: None,
            dest: None,
            hostname: err.hostname.as_deref(),
            address: err.address.as_deref(),
            port: err.port,
            win_error: err.win_error,
        }
    }
}

/// Look up one of the locked error factories bootstrap.js defines on the
/// global (`__oamMakeSysError` / `__oamMakeAggregateError`). They are
/// snapshotted JS, not part of `__oam` -- that object does not exist when the
/// snapshot is taken and ops::install replaces it after restore -- and they are
/// non-writable and non-configurable, so user code cannot swap them out. None
/// only if the global is somehow absent (a stripped build).
fn locked_factory<'s>(
    tc: &mut v8::PinnedRef<'s, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    name: &str,
) -> Option<v8::Local<'s, v8::Function>> {
    let context = tc.get_current_context();
    let global = context.global(tc);
    let key = v8::String::new(tc, name)?;
    v8::Local::<v8::Function>::try_from(global.get(tc, key.into())?).ok()
}

/// A factory call threw (or the lookup did): clear it so the settle path
/// leaves the loop's TryCatch as it found it. A termination is never cleared.
fn clear_factory_throw(tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>) {
    if tc.has_caught() && !tc.has_terminated() {
        tc.reset();
    }
}

/// Set a string array as an own data property on an error object -- the
/// base64 certificate chains a `NodeCertRefused` carries (#198).
fn set_string_array(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    obj: v8::Local<v8::Object>,
    name: &str,
    items: &[String],
) {
    let mut elems: Vec<v8::Local<v8::Value>> = Vec::with_capacity(items.len());
    for item in items {
        if let Some(value) = v8::String::new(tc, item) {
            elems.push(value.into());
        }
    }
    let array = v8::Array::new_with_elements(tc, &elems);
    if let Some(key) = v8::String::new(tc, name) {
        obj.create_data_property(tc, key.into(), array.into());
    }
}

/// Build the error a `NodeFailed` rejects with.
///
/// The JS factory `__oamMakeSysError` is preferred: it builds node's classes
/// (`ExceptionWithHostPort` for an address / port, `DNSException` for a
/// hostname, a plain Error otherwise) and, being JS, gives the connect and DNS
/// classes a stack frame. An error built here with no JS on the stack has none,
/// and both node's and oam's util.inspect then bracket it (`[Error: ...] {`)
/// where node prints a connect or DNS error unbracketed with its frames. The
/// plain-Error (fs) shape is left frameless by the factory on purpose: node's
/// fs callback errors have no frames either. The native build below is the
/// fallback, with the same own properties in the same order.
///
/// Property order is observable (`Object.keys(err)`): errno, code, syscall,
/// path, dest, hostname, address, port -- errno FIRST, as on the sync path
/// (throw_node_error) and in node. Setting it last once gave async rejections
/// ["code","syscall","errno"]. `path` is absent (not empty) for an fd
/// operation (OpOutcome::node_failed_at); `port` only when non-zero, as node's
/// `if (port)`.
fn sys_error(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    fields: &SysFields<'_>,
) -> v8::Global<v8::Value> {
    let message = v8::String::new(tc, fields.message)
        .unwrap_or_else(|| v8::String::new(tc, fields.code).unwrap());
    let mut props: Vec<(&str, v8::Local<v8::Value>)> = Vec::with_capacity(7);
    // errno is a Number (node's negative libuv code), not a string.
    if let Some(errno) = fields.errno {
        props.push(("errno", v8::Integer::new(tc, errno).into()));
    }
    let strings = [
        ("code", Some(fields.code)),
        ("syscall", fields.syscall),
        ("path", fields.path),
        ("dest", fields.dest),
        ("hostname", fields.hostname),
        ("address", fields.address),
    ];
    for (name, value) in strings {
        if let Some(value) = value.and_then(|v| v8::String::new(tc, v)) {
            props.push((name, value.into()));
        }
    }
    if let Some(port) = fields.port.filter(|port| *port != 0) {
        props.push((
            "port",
            v8::Integer::new_from_unsigned(tc, u32::from(port)).into(),
        ));
    }
    // The Win32 code behind an UNKNOWN (#450) is not one of node's properties:
    // the factory gets it as one more record field and defines it
    // non-enumerable, last; the fallback below does the same itself.
    let win_error = fields
        .win_error
        .map(|win32| v8::Integer::new_from_unsigned(tc, win32));

    if let Some(factory) = locked_factory(tc, "__oamMakeSysError") {
        // A null-prototype record: the factory tests fields for presence, and
        // an Object.prototype a user script extended must not answer for an
        // absent one.
        let mut names: Vec<v8::Local<v8::Name>> = Vec::with_capacity(props.len() + 2);
        let mut values: Vec<v8::Local<v8::Value>> = Vec::with_capacity(props.len() + 2);
        names.push(v8::String::new(tc, "message").unwrap().into());
        values.push(message.into());
        for (name, value) in &props {
            names.push(v8::String::new(tc, name).unwrap().into());
            values.push(*value);
        }
        if let Some(win32) = win_error {
            names.push(v8::String::new(tc, "winError").unwrap().into());
            values.push(win32.into());
        }
        let null = v8::null(tc).into();
        let record = v8::Object::with_prototype_and_properties(tc, null, &names, &values);
        let recv = v8::undefined(tc).into();
        if let Some(error) = factory.call(tc, recv, &[record.into()]) {
            return v8::Global::new(tc, error);
        }
    }
    clear_factory_throw(tc);

    // The factory is locked, so the realistic way to get here is a user
    // accessor on Error.prototype (a throwing `code` setter, say) that threw
    // inside it. The own properties are therefore DEFINED, not assigned: an
    // assignment would run that same setter again and leave the error
    // half-shaped. On an untouched prototype the two are indistinguishable
    // (same order; enumerable, writable, configurable).
    let exception = v8::Exception::error(tc, message);
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
        for (name, value) in props {
            if let Some(key) = v8::String::new(tc, name) {
                obj.create_data_property(tc, key.into(), value);
            }
        }
        // Non-enumerable and last, as `keep_win32_code` (node_ops.rs) sets it on
        // the sync natives' errors (#442, #450).
        if let Some(win32) = win_error
            && let Some(key) = v8::String::new(tc, "winError")
        {
            obj.define_own_property(
                tc,
                key.into(),
                win32.into(),
                v8::PropertyAttribute::DONT_ENUM,
            );
        }
    }
    // Defining on a fresh extensible Error does not throw; clear defensively
    // so the loop's TryCatch is never left holding anything. The promise is
    // rejected regardless.
    clear_factory_throw(tc);
    v8::Global::new(tc, exception)
}

/// Build the error a `NodeAggregateFailed` rejects with: node's
/// `NodeAggregateError` through `__oamMakeAggregateError`, each child through
/// `sys_error`. The fallback is a plain Error with no message, the children as
/// a non-enumerable own `errors` and the first child's `code` -- AggregateError's
/// observable surface without its class.
fn aggregate_error(
    tc: &mut v8::PinnedRef<'_, v8::TryCatch<'_, '_, v8::HandleScope<'_>>>,
    errors: &[oam_core::NodeSysError],
) -> v8::Global<v8::Value> {
    let mut children: Vec<v8::Global<v8::Value>> = Vec::with_capacity(errors.len());
    for error in errors {
        children.push(sys_error(tc, &SysFields::of(error)));
    }
    let children: Vec<v8::Local<v8::Value>> = children
        .iter()
        .map(|child| v8::Local::new(tc, child))
        .collect();
    let array = v8::Array::new_with_elements(tc, &children);

    if let Some(factory) = locked_factory(tc, "__oamMakeAggregateError") {
        let recv = v8::undefined(tc).into();
        if let Some(error) = factory.call(tc, recv, &[array.into()]) {
            return v8::Global::new(tc, error);
        }
    }
    clear_factory_throw(tc);

    let empty = v8::String::empty(tc);
    let exception = v8::Exception::error(tc, empty);
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
        if let Some(key) = v8::String::new(tc, "errors") {
            obj.define_own_property(
                tc,
                key.into(),
                array.into(),
                v8::PropertyAttribute::DONT_ENUM,
            );
        }
        if let Some(first) = errors.first()
            && let (Some(key), Some(code)) = (
                v8::String::new(tc, "code"),
                v8::String::new(tc, &first.code),
            )
        {
            obj.create_data_property(tc, key.into(), code.into());
        }
    }
    clear_factory_throw(tc);
    v8::Global::new(tc, exception)
}

// ---------------------------------------------------------------------------
// oam.fork() -- pre-warmed pool spawn
// ---------------------------------------------------------------------------

/// Spawn a worker via the pre-warmed fork pool (or fall back to a cold spawn).
/// Returns the numeric worker_id synchronously; events arrive via
/// workerRecvMessage just like a regular worker_threads.Worker.
///
/// JS signature: `__oam.forkSpawn(scriptPath: string, workerData: string | null) -> number`
fn op_fork_spawn(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(script_path) = args.get(0).to_string(scope) else {
        let msg = v8::String::new(scope, "forkSpawn requires a script path").unwrap();
        let exc = v8::Exception::type_error(scope, msg);
        scope.throw_exception(exc);
        return;
    };
    let script_path = script_path.to_rust_string_lossy(scope);

    // oam.fork() starts a child ISOLATE -- same class as worker_threads, and
    // gated by the same permission. The child inherits `permissions` below,
    // so this is a gate on starting one at all, not on what it may do.
    if !crate::node_ops::check_worker_perm(scope, &script_path) {
        return;
    }
    let permissions = crate::node_ops::permissions_of(scope);

    let worker_data = if args.get(1).is_null_or_undefined() {
        None
    } else {
        args.get(1)
            .to_string(scope)
            .map(|s| s.to_rust_string_lossy(scope))
    };

    // A missing script throws here, synchronously -- unlike `new Worker`,
    // which never looks for its entry (`op_worker_new`, #287) and leaves a
    // missing one to the started thread's MODULE_NOT_FOUND 'error' event.
    // Tested on the namespaced path the child's loader opens. Only when fs
    // read is granted for that path: the worker gate admits starting a
    // child, not learning whether a path is a file, so under a read grant
    // that refuses the path the probe is skipped and the child's own loader
    // (which inherits these permissions) reports it.
    let path = std::path::PathBuf::from(&script_path);
    let fs_path = oam_core::FsPath::new(script_path.clone());
    if permissions.check_read_path(&fs_path).is_ok()
        && !std::path::Path::new(fs_path.os()).is_file()
    {
        let msg = v8::String::new(
            scope,
            &format!("forkSpawn: script not found: {script_path}"),
        )
        .unwrap();
        let exc = v8::Exception::type_error(scope, msg);
        scope.throw_exception(exc);
        return;
    }

    if let Err(e) = crate::ensure_core_runtime_in_scope(scope) {
        crate::throw_runtime_start_error(scope, &e);
        return;
    }
    let workers = match scope.get_slot::<oam_core::CoreRuntime>() {
        Some(core) => core.workers(),
        None => {
            let msg = v8::String::new(scope, "internal: runtime not initialized").unwrap();
            let exc = v8::Exception::error(scope, msg);
            scope.throw_exception(exc);
            return;
        }
    };

    let worker_id = workers.lock().unwrap_or_else(|e| e.into_inner()).next_id();

    let (parent_to_worker_tx, parent_to_worker_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let (worker_to_parent_tx, worker_to_parent_rx) =
        std::sync::mpsc::channel::<oam_core::worker::WorkerEvent>();

    let pool = scope
        .get_slot::<std::sync::Arc<crate::fork::ForkPool>>()
        .cloned();

    let spawned = match pool {
        Some(pool) => pool.fork(
            path,
            worker_data,
            worker_id,
            worker_to_parent_tx,
            parent_to_worker_rx,
        ),
        None => {
            // Slot not set (e.g. worker thread that didn't initialize a pool):
            // fall back to a cold spawn.
            crate::worker::spawn_worker(
                path,
                worker_data,
                worker_id,
                parent_to_worker_rx,
                worker_to_parent_tx.clone(),
                crate::worker::WorkerOptions {
                    pipe_stdout: false,
                    pipe_stderr: false,
                    exec_argv: Vec::new(),
                    // oam.fork() reads the process environment.
                    env: None,
                    inherit_flags: true,
                    creator_flags: None,
                },
                permissions,
            )
            // Not joined: the registry holds a fork's channels only.
            .map(drop)
        }
    };
    // The OS refused the thread: an error for the caller to catch, with
    // nothing registered for a fork that never started.
    if let Err(e) = spawned {
        let text = format!("forkSpawn: could not start a thread: {e}");
        let msg = v8::String::new(scope, &text).unwrap();
        let exc = v8::Exception::error(scope, msg);
        scope.throw_exception(exc);
        return;
    }

    {
        let mut guard = workers.lock().unwrap_or_else(|e| e.into_inner());
        guard.handles.insert(
            worker_id,
            oam_core::worker::WorkerHandle {
                to_worker: parent_to_worker_tx,
                thread: None,
            },
        );
        guard.receivers.insert(worker_id, worker_to_parent_rx);
    }

    rv.set(v8::Number::new(scope, worker_id as f64).into());
}

// ---------------------------------------------------------------------------
// Record-replay native ops
// ---------------------------------------------------------------------------

fn op_record_rng(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let value = args.get(0).number_value(scope).unwrap_or(0.0);
    if let Some(state) = scope.get_slot_mut::<crate::replay::ReplayState>()
        && let Some(recorder) = &mut state.recorder
    {
        let seq = recorder.next_seq();
        recorder.push(crate::replay::ReplayEvent::Rng { seq, value });
    }
    rv.set(args.get(0));
}

fn op_replay_rng(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(state) = scope.get_slot_mut::<crate::replay::ReplayState>()
        && let Some(replayer) = &mut state.replayer
        && let Some(v) = replayer.next_rng()
    {
        rv.set(v8::Number::new(scope, v).into());
        return;
    }
    rv.set(args.get(0));
}

fn op_record_date_now(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let value = args.get(0).integer_value(scope).unwrap_or(0);
    if let Some(state) = scope.get_slot_mut::<crate::replay::ReplayState>()
        && let Some(recorder) = &mut state.recorder
    {
        let seq = recorder.next_seq();
        recorder.push(crate::replay::ReplayEvent::DateNow { seq, value });
    }
    rv.set(args.get(0));
}

fn op_replay_date_now(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(state) = scope.get_slot_mut::<crate::replay::ReplayState>()
        && let Some(replayer) = &mut state.replayer
        && let Some(v) = replayer.next_date_now()
    {
        rv.set(v8::Number::new(scope, v as f64).into());
        return;
    }
    rv.set(args.get(0));
}

fn op_record_perf_now(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let value = args.get(0).number_value(scope).unwrap_or(0.0);
    if let Some(state) = scope.get_slot_mut::<crate::replay::ReplayState>()
        && let Some(recorder) = &mut state.recorder
    {
        let seq = recorder.next_seq();
        recorder.push(crate::replay::ReplayEvent::PerfNow { seq, value });
    }
    rv.set(args.get(0));
}

fn op_replay_perf_now(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(state) = scope.get_slot_mut::<crate::replay::ReplayState>()
        && let Some(replayer) = &mut state.replayer
        && let Some(v) = replayer.next_perf_now()
    {
        rv.set(v8::Number::new(scope, v).into());
        return;
    }
    rv.set(args.get(0));
}
