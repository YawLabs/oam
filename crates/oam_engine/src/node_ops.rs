//! Native bindings for the node: compat layer: `__oam.node`.
//!
//! The JS half (js/node_compat.js factories) is pure and lives in the
//! snapshot; everything here is installed after restore. Sync fs natives
//! call std::fs directly on the isolate thread (that is what Sync means);
//! async fs natives ride the oam_core op channel like fetch does. All fs
//! failures throw/reject Errors carrying Node's `.code` (ENOENT, ...) —
//! the ecosystem branches on codes, not messages.

use crate::buffer_ops::{
    op_buffer_aligned_offset, op_buffer_decode, op_buffer_set_detach_key, op_buffer_utf8_length,
};
use crate::crypto_mac::{
    op_crypto_argon2_sync, op_crypto_mac_create, op_crypto_mac_final, op_crypto_mac_update,
};
use crate::crypto_ops::{
    op_crypto_check_prime, op_crypto_cipher_create, op_crypto_cipher_final,
    op_crypto_cipher_final_gcm, op_crypto_cipher_get_auth_tag, op_crypto_cipher_set_aad,
    op_crypto_cipher_set_auth_tag, op_crypto_cipher_set_auto_padding, op_crypto_cipher_update,
    op_crypto_dh_check, op_crypto_dh_compute_secret, op_crypto_dh_generate_keys,
    op_crypto_diffie_hellman, op_crypto_ec_jwk_export, op_crypto_ec_jwk_import,
    op_crypto_ecdh_compute_secret, op_crypto_ecdh_generate_keys, op_crypto_ecdh_get_public_key,
    op_crypto_extract_public_pem, op_crypto_gcm_one_shot, op_crypto_generate_keypair,
    op_crypto_generate_prime, op_crypto_handle_free, op_crypto_hash_copy, op_crypto_hash_create,
    op_crypto_hash_digest, op_crypto_hash_update, op_crypto_hkdf_sync, op_crypto_hmac_create,
    op_crypto_okp_components, op_crypto_pbkdf2_sync, op_crypto_private_decrypt,
    op_crypto_private_encrypt, op_crypto_public_decrypt, op_crypto_public_encrypt,
    op_crypto_random_fill, op_crypto_rsa_jwk_components, op_crypto_scrypt_sync, op_crypto_sign,
    op_crypto_sign_pss, op_crypto_timing_safe_equal, op_crypto_verify, op_crypto_verify_pss,
    op_crypto_x509_parse,
};
use crate::timers::{timer_immediate, timer_pending, timer_ref, timer_unref};
use crate::urlpattern_ops::{op_url_pattern_match_input, op_url_pattern_parse};
use crate::vm_context::{
    op_vm_compile, op_vm_create_context, op_vm_is_context, op_vm_run_in_context,
    op_vm_run_in_this_context,
};
use crate::vm_module::{
    op_vm_module_compile, op_vm_module_error, op_vm_module_evaluate, op_vm_module_instantiate,
    op_vm_module_link, op_vm_module_namespace, op_vm_module_release, op_vm_module_requests,
    op_vm_module_status,
};
use oam_core::{node_error_code, node_error_message};
use std::path::PathBuf;
use std::time::Instant;

/// Process-start anchor for performance.now() / process.uptime().
static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

pub(crate) fn install(scope: &mut v8::PinScope<'_, '_>, context: v8::Local<v8::Context>) {
    START.get_or_init(Instant::now);

    let global = context.global(scope);
    let internal_key = v8::String::new(scope, "__oam").unwrap();
    let internal = global
        .get(scope, internal_key.into())
        .expect("__oam installed by ops::install");
    let internal = v8::Local::<v8::Object>::try_from(internal).expect("__oam is an object");

    let node = v8::Object::new(scope);

    // Constant data properties.
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let data: [(&str, v8::Local<v8::Value>); 11] = [
        ("platform", v8::String::new(scope, platform).unwrap().into()),
        ("arch", v8::String::new(scope, arch).unwrap().into()),
        (
            // The Node release oam claims (process.version and friends):
            // `.node-version`, the parity target, read by build.rs.
            "nodeVersion",
            v8::String::new(scope, env!("OAM_NODE_VERSION"))
                .unwrap()
                .into(),
        ),
        (
            "nodeLts",
            v8::String::new(scope, env!("OAM_NODE_LTS")).unwrap().into(),
        ),
        (
            "oamVersion",
            v8::String::new(scope, env!("CARGO_PKG_VERSION"))
                .unwrap()
                .into(),
        ),
        (
            "v8Version",
            v8::String::new(scope, v8::VERSION_STRING).unwrap().into(),
        ),
        (
            // process.execPath is the REAL path of the running binary, not
            // argv[0]: launched through a symlink, Node still reports the
            // resolved target (argv[0] keeps the invoked name, and that is
            // what process.argv0 is for). Canonicalized on unix only --
            // on Windows it would add a \\?\ verbatim prefix that nothing
            // else in the ecosystem expects.
            "execPath",
            {
                let exe = std::env::current_exe().unwrap_or_default();
                #[cfg(unix)]
                let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
                v8::String::new(scope, &exe.to_string_lossy())
                    .unwrap_or_else(|| v8::String::empty(scope))
                    .into()
            },
        ),
        (
            // Real shipped dependency versions (JSON), read from Cargo.lock
            // by build.rs -- the honest tail of process.versions.
            "depVersions",
            v8::String::new(scope, env!("OAM_DEP_VERSIONS"))
                .unwrap()
                .into(),
        ),
        (
            // The host's POSIX errno numbers (JSON), resolved per-target by
            // the compiler -- the single source behind os.constants.errno and
            // the libuv error table in js/node_compat.js.
            "posixErrno",
            v8::String::new(scope, &posix_errno_json()).unwrap().into(),
        ),
        (
            "pid",
            v8::Number::new(scope, std::process::id() as f64).into(),
        ),
        ("ppid", v8::Number::new(scope, parent_pid() as f64).into()),
    ];
    for (name, value) in data {
        let key = v8::String::new(scope, name).unwrap();
        node.set(scope, key.into(), value);
    }
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let key = v8::String::new(scope, "cpuCount").unwrap();
    let value = v8::Number::new(scope, cpu_count as f64);
    node.set(scope, key.into(), value.into());

    // Each binding must be a distinct fn ITEM (zero-sized) — rusty_v8's
    // MapFnTo rejects fn POINTERS, so no table-driven loop here.
    macro_rules! bind {
        ($(($name:literal, $f:ident)),+ $(,)?) => {
            $(
                let key = v8::String::new(scope, $name).unwrap();
                let func = v8::Function::new(scope, $f).unwrap();
                node.set(scope, key.into(), func.into());
            )+
        };
    }
    bind!(
        ("env", op_env),
        ("envHidden", op_env_hidden),
        ("forkIpcPort", op_fork_ipc_port),
        ("forkIpcQueue", op_fork_ipc_queue),
        ("forkIpcQueueClear", op_fork_ipc_queue_clear),
        ("envWorker", op_env_worker),
        ("envShareNew", op_env_share_new),
        ("envSharedVersion", op_env_shared_version),
        ("envSharedRead", op_env_shared_read),
        ("envSharedSet", op_env_shared_set),
        ("argv", op_argv),
        ("argv0", op_argv0),
        ("cwd", op_cwd),
        ("chdir", op_chdir),
        ("exit", op_exit),
        ("stdoutWrite", op_stdout_write),
        ("stderrWrite", op_stderr_write),
        ("isTTY", op_is_tty),
        ("ttyInit", op_tty_init),
        // TTY raw-mode + window-size for interactive TUIs (process.stdin/stdout).
        ("ttySetRawMode", op_tty_set_raw_mode),
        ("ttyGetWinSize", op_tty_get_win_size),
        ("vmCompile", op_vm_compile),
        ("vmModuleCompile", op_vm_module_compile),
        ("vmModuleRequests", op_vm_module_requests),
        ("vmModuleLink", op_vm_module_link),
        ("vmModuleInstantiate", op_vm_module_instantiate),
        ("vmModuleEvaluate", op_vm_module_evaluate),
        ("vmModuleNamespace", op_vm_module_namespace),
        ("vmModuleStatus", op_vm_module_status),
        ("vmModuleError", op_vm_module_error),
        ("vmModuleRelease", op_vm_module_release),
        ("vmCreateContext", op_vm_create_context),
        ("vmIsContext", op_vm_is_context),
        ("vmRunInContext", op_vm_run_in_context),
        ("vmRunInThisContext", op_vm_run_in_this_context),
        ("v8Is", op_v8_is),
        ("arrayBufferViewHasBuffer", op_array_buffer_view_has_buffer),
        ("getProxyDetails", op_get_proxy_details),
        // POSIX identity. Real syscalls -- a hardcoded uid of 0 would claim
        // the process is root, which is both false and load-bearing (code
        // branches on `getuid() === 0`). On Windows the ops answer
        // "unsupported" and the JS layer never installs the `process.*`
        // functions, which Node does not define there at all.
        ("posixGetId", op_posix_get_id),
        ("posixSetId", op_posix_set_id),
        ("posixGetGroups", op_posix_get_groups),
        ("posixSetGroups", op_posix_set_groups),
        ("posixInitGroups", op_posix_init_groups),
        ("posixLookupId", op_posix_lookup_id),
        ("setTimeZone", op_set_timezone),
        ("processExecve", op_process_execve),
        ("nowMs", op_now_ms),
        ("hrtimeNanos", op_hrtime_nanos),
        // The same clock under its second name (process.uptime, libuv's
        // loop time): one function, so the two cannot drift apart.
        ("uptimeMs", op_now_ms),
        ("homedir", op_homedir),
        ("windowsDirectory", op_windows_directory),
        ("hostname", op_hostname),
        ("username", op_username),
        ("makeRequire", op_make_require),
        // node:module's compile-cache API over code_cache.rs.
        ("compileCacheState", op_compile_cache_state),
        ("compileCacheEnable", op_compile_cache_enable),
        ("compileCacheFlush", op_compile_cache_flush),
        ("requireCache", op_require_cache),
        // WHATWG URL (ada parser, same as Node.js): parse + mutation.
        // urlParseHref: validate + return canonical href (no component extraction).
        // urlPart: one component parsed on demand (the lazy URL getters).
        ("urlParseHref", op_url_parse_href),
        ("urlCanParse", op_url_can_parse),
        ("urlPart", op_url_part),
        ("urlUpdate", op_url_update),
        // UTS #46 IDNA, straight off the same ada_idna the URL parser uses --
        // so `url.domainToASCII` / `domainToUnicode` and the legacy
        // `url.parse()` hostname step agree with `new URL()` by construction.
        // Both return "" on invalid input, which is what Node's
        // encoding_binding.toASCII does and what its callers branch on.
        ("idnaToASCII", op_idna_to_ascii),
        ("idnaToUnicode", op_idna_to_unicode),
        // url.domainToASCII / domainToUnicode: the host-parser route, not
        // bare IDNA -- see domain_via_host_parser.
        ("urlDomainToASCII", op_url_domain_to_ascii),
        ("urlDomainToUnicode", op_url_domain_to_unicode),
        // AsyncLocalStorage substrate: V8's continuation-preserved embedder
        // data, propagated across promise continuations by V8 itself.
        ("getContinuationData", op_get_continuation_data),
        ("setContinuationData", op_set_continuation_data),
        // The queueMicrotask wrapper's catch: the uncaught ladder, with a
        // fatal outcome noted for the throw that follows (#398).
        ("dispatchMicrotaskThrow", op_dispatch_microtask_throw),
        // Timer ref/unref: flip the native TimerQueue ref flag so an unref'd
        // timer no longer keeps the event loop alive (Node Timeout#ref/#unref).
        ("timerRef", timer_ref),
        ("timerUnref", timer_unref),
        // setImmediate: due at once, never an OS timer wait.
        ("timerImmediate", timer_immediate),
        // libuv's pending requests: the loop's next turn, ahead of timers
        // and immediates (a shutdown finished in the call, reported later).
        ("timerPending", timer_pending),
        // Inbound OS signals: install/remove native delivery of a Node signal
        // name (SIGTERM/SIGINT/SIGHUP/...). Gated JS-side on process
        // listenerCount so start fires on the FIRST listener and stop on the
        // LAST (js/node_compat.js newListener/removeListener wiring).
        ("startSignal", op_start_signal),
        ("stopSignal", op_stop_signal),
        // V8 Object::GetConstructorName -- used by util.inspect for null-proto labels.
        ("getConstructorName", op_get_constructor_name),
        // V8 Promise::MarkAsHandled -- util.markPromiseAsHandled and the
        // binding util.debounce / util.throttle use.
        ("promiseMarkAsHandled", op_promise_mark_as_handled),
        // Buffer#toString / *Slice for utf8, latin1, ascii and ucs2: V8's own
        // decoders, the ones node calls (buffer_ops.rs).
        ("bufferDecode", op_buffer_decode),
        ("bufferUtf8Length", op_buffer_utf8_length),
        // The aligned pool and Buffer.allocUnsafe(size, alignment), and the
        // pool's detach key (markAsUntransferable).
        ("bufferAlignedOffset", op_buffer_aligned_offset),
        ("bufferSetDetachKey", op_buffer_set_detach_key),
        // fs sync
        ("fsReadFileSync", op_fs_read_file_sync),
        ("fsReadFileUtf8Sync", op_fs_read_file_utf8_sync),
        ("fsWriteFileSync", op_fs_write_file_sync),
        ("fsExistsSync", op_fs_exists_sync),
        ("fsOsPathOf", op_fs_os_path_of),
        ("fsShownPathOf", op_fs_shown_path_of),
        ("fsStatSync", op_fs_stat_sync),
        // fs.watch: OS change notifications (oam_core::fs_watch).
        ("fsWatchStart", op_fs_watch_start),
        ("fsWatchNext", op_fs_watch_next),
        ("fsWatchClose", op_fs_watch_close),
        ("fsWatchSetRef", op_fs_watch_set_ref),
        ("fsStatfsSync", op_fs_statfs_sync),
        ("fsReaddirSync", op_fs_readdir_sync),
        ("fsMkdirSync", op_fs_mkdir_sync),
        ("fsRmSync", op_fs_rm_sync),
        ("fsRenameSync", op_fs_rename_sync),
        ("fsCopyFileSync", op_fs_copy_file_sync),
        ("fsUnlinkSync", op_fs_unlink_sync),
        ("fsAccessSync", op_fs_access_sync),
        ("fsRealpathSync", op_fs_realpath_sync),
        // fs async (promise-returning, settled by the event loop)
        ("fsReadFile", op_fs_read_file),
        ("fsWriteFile", op_fs_write_file),
        ("fsStat", op_fs_stat),
        ("fsFstat", op_fs_fstat),
        ("fsStatfs", op_fs_statfs),
        ("fsReaddir", op_fs_readdir),
        ("fsMkdir", op_fs_mkdir),
        ("fsRm", op_fs_rm),
        ("fsRename", op_fs_rename),
        ("fsCopyFile", op_fs_copy_file),
        ("fsUnlink", op_fs_unlink),
        ("fsAccess", op_fs_access),
        ("fsRealpath", op_fs_realpath),
        ("fsMkdtemp", op_fs_mkdtemp),
        ("fsSymlink", op_fs_symlink),
        ("fsReadlink", op_fs_readlink),
        ("fsLink", op_fs_link),
        ("fsChmod", op_fs_chmod),
        // fs sync (new batch)
        ("fsSymlinkSync", op_fs_symlink_sync),
        ("fsReadlinkSync", op_fs_readlink_sync),
        ("fsLinkSync", op_fs_link_sync),
        ("fsChmodSync", op_fs_chmod_sync),
        ("fsMkdtempSync", op_fs_mkdtemp_sync),
        // fs streams (createReadStream/createWriteStream)
        ("fsOpen", op_fs_open),
        ("fsReadChunk", op_fs_read_chunk),
        ("fsWriteChunk", op_fs_write_chunk),
        ("fsClose", op_fs_close),
        // fs classic synchronous fd ops (openSync/readSync/writeSync/...)
        ("fsOpenSync", op_fs_open_sync),
        ("fsReadSync", op_fs_read_sync),
        ("fsWriteSync", op_fs_write_sync),
        ("fsCloseSync", op_fs_close_sync),
        ("fsFstatSync", op_fs_fstat_sync),
        // fs fd-based ops (fsync/ftruncate/fchmod/fchown/futimes families)
        ("fsFsync", op_fs_fsync),
        ("fsOpenFlagBits", op_fs_open_flag_bits),
        ("fsFdatasync", op_fs_fdatasync),
        ("fsFtruncate", op_fs_ftruncate),
        ("fsFchmod", op_fs_fchmod),
        ("fsFchown", op_fs_fchown),
        ("fsFutimes", op_fs_futimes),
        ("fsFsyncSync", op_fs_fsync_sync),
        ("fsFdatasyncSync", op_fs_fdatasync_sync),
        ("fsFtruncateSync", op_fs_ftruncate_sync),
        ("fsFchmodSync", op_fs_fchmod_sync),
        ("fsFchownSync", op_fs_fchown_sync),
        ("fsFutimesSync", op_fs_futimes_sync),
        // fs path-based ownership/time (chown/lchown/utimes/lutimes/lchmod)
        ("fsChown", op_fs_chown),
        ("fsLchown", op_fs_lchown),
        ("fsUtimes", op_fs_utimes),
        ("fsLutimes", op_fs_lutimes),
        ("fsLchmod", op_fs_lchmod),
        ("fsChownSync", op_fs_chown_sync),
        ("fsLchownSync", op_fs_lchown_sync),
        ("fsUtimesSync", op_fs_utimes_sync),
        ("fsLutimesSync", op_fs_lutimes_sync),
        ("fsLchmodSync", op_fs_lchmod_sync),
        // node:zlib (one-shot)
        ("zlibSync", op_zlib_sync),
        ("zlibAsync", op_zlib_async),
        // node:zlib streaming (incremental Transform backing)
        ("zlibStreamCreate", op_zlib_stream_create),
        ("zlibStreamWrite", op_zlib_stream_write),
        ("zlibStreamFlush", op_zlib_stream_flush),
        ("zlibStreamParams", op_zlib_stream_params),
        ("zlibStreamClose", op_zlib_stream_close),
        // node:zlib handle (sync incremental, for ssh2/native binding compat)
        ("zlibHandleCreate", op_zlib_handle_create),
        ("zlibHandleWriteSync", op_zlib_handle_write_sync),
        // node:zlib zstd handle (node's ZstdCompress/ZstdDecompress binding)
        ("zstdHandleCreate", op_zstd_handle_create),
        ("zstdHandleWriteSync", op_zstd_handle_write_sync),
        ("zstdHandleWrite", op_zstd_handle_write),
        ("zstdHandleReset", op_zstd_handle_reset),
        // HTTP server
        ("httpServe", op_http_serve),
        // The same server on a named pipe / Unix domain socket (#282).
        ("httpPipeServe", op_http_pipe_serve),
        ("httpAccept", op_http_accept),
        ("httpRequestBody", op_http_request_body),
        ("httpRespond", op_http_respond),
        ("httpRespondStream", op_http_respond_stream),
        ("httpBodyPush", op_http_body_push),
        ("httpBodyTrailers", op_http_body_trailers),
        ("httpBodyEnd", op_http_body_end),
        ("httpStreamClosed", op_http_stream_closed),
        ("httpRequestBodyRead", op_http_request_body_read),
        ("fetchBodyChannelNew", op_fetch_body_channel_new),
        ("fetchBodyChannelWrite", op_fetch_body_channel_write),
        ("fetchBodyChannelEnd", op_fetch_body_channel_end),
        ("fetchBodyChannelTrailers", op_fetch_body_channel_trailers),
        ("fetchBodyChannelCancel", op_fetch_body_channel_cancel),
        ("fetchSentOpen", op_fetch_sent_open),
        ("fetchSentWait", op_fetch_sent_wait),
        ("fetchSentClose", op_fetch_sent_close),
        ("httpTransportDropAgent", op_http_transport_drop_agent),
        ("httpRequestBodyCancel", op_http_request_body_cancel),
        ("httpAbort", op_http_abort),
        ("httpClose", op_http_close),
        // node's server timeouts (headersTimeout, keepAliveTimeout, ...)
        ("httpServerTimeouts", op_http_server_timeouts),
        ("httpServerExpire", op_http_server_expire),
        ("httpServerMaxConnections", op_http_server_max_connections),
        ("httpServerUpgrades", op_http_server_upgrades),
        ("httpConnSetTimeout", op_http_conn_set_timeout),
        ("httpConnDestroy", op_http_conn_destroy),
        ("httpConnReset", op_http_conn_reset),
        ("httpConnResume", op_http_conn_resume),
        // --max-http-header-size / --insecure-http-parser, as the CLI set them
        ("httpMaxHeaderSize", op_http_max_header_size),
        ("httpInsecureParser", op_http_insecure_parser),
        // HTTP/2 cleartext server (h2c — same accept/respond ops)
        ("http2Serve", op_http2_serve),
        // The same server on a named pipe / Unix domain socket (#282).
        ("http2PipeServe", op_http2_pipe_serve),
        // http2.createSecureServer: a node:tls connection served as h2 / h1
        ("http2ServeTls", op_http2_serve_tls),
        // HTTPS server (TLS-wrapped HTTP, same accept/respond ops)
        ("httpsServe", op_https_serve),
        // The same server on a named pipe / Unix domain socket (#282).
        ("httpsPipeServe", op_https_pipe_serve),
        ("httpsServerTls", op_https_server_tls),
        // TCP sockets (node:net)
        ("tcpConnect", op_tcp_connect),
        ("netResolve", op_net_resolve),
        // http.request over an agent's socket (oam_core http_client::bridge)
        ("httpBridgeStart", op_http_bridge_start),
        ("httpBridgeResponse", op_http_bridge_response),
        ("httpBridgeOut", op_http_bridge_out),
        ("httpBridgeProgress", op_http_bridge_progress),
        ("httpBridgeIn", op_http_bridge_in),
        ("httpBridgeInEnd", op_http_bridge_in_end),
        ("httpBridgeClose", op_http_bridge_close),
        ("httpEnvProxied", op_http_env_proxied),
        // http2.connect sessions over a pipe (tlsPipe*; http_client::h2_session)
        ("http2SessionOpen", op_http2_session_open),
        ("http2SessionRequest", op_http2_session_request),
        ("http2SessionWait", op_http2_session_wait),
        ("http2SessionGoaway", op_http2_session_goaway),
        ("http2SessionSendGoaway", op_http2_session_send_goaway),
        ("http2SessionPing", op_http2_session_ping),
        ("http2SessionClose", op_http2_session_close),
        ("http2SessionDestroy", op_http2_session_destroy),
        ("netCheck", op_net_check),
        ("netResolveDrop", op_net_resolve_drop),
        ("tcpRead", op_tcp_read),
        ("tcpWrite", op_tcp_write),
        ("tcpClose", op_tcp_close),
        ("tcpReset", op_tcp_reset),
        ("tcpShutdown", op_tcp_shutdown),
        ("tcpListen", op_tcp_listen),
        ("tcpAccept", op_tcp_accept),
        ("tcpAcceptTake", op_tcp_accept_take),
        ("tcpServerClose", op_tcp_server_close),
        ("tcpSetRef", op_tcp_set_ref),
        ("tcpLingerAtExit", op_tcp_linger_at_exit),
        ("tcpReadAhead", op_tcp_read_ahead),
        ("tcpServerSetRef", op_tcp_server_set_ref),
        // Pipes (node:net's `path`): named pipes / Unix domain sockets,
        // whose streams and servers then take the tcp* ops above.
        ("pipeConnect", op_pipe_connect),
        ("pipeListen", op_pipe_listen),
        // UDP sockets (node:dgram)
        ("udpBind", op_udp_bind),
        ("udpSend", op_udp_send),
        ("udpRecv", op_udp_recv),
        ("udpClose", op_udp_close),
        // node:crypto (crypto_ops.rs)
        ("cryptoHashCreate", op_crypto_hash_create),
        ("cryptoHmacCreate", op_crypto_hmac_create),
        ("cryptoHashUpdate", op_crypto_hash_update),
        ("cryptoHashDigest", op_crypto_hash_digest),
        ("cryptoHashCopy", op_crypto_hash_copy),
        // Releases a hash / HMAC / cipher handle dropped before its final.
        ("cryptoHandleFree", op_crypto_handle_free),
        ("cryptoRandomFill", op_crypto_random_fill),
        ("cryptoTimingSafeEqual", op_crypto_timing_safe_equal),
        // node:crypto wave 2: key derivation + symmetric ciphers
        ("cryptoPbkdf2Sync", op_crypto_pbkdf2_sync),
        ("cryptoScryptSync", op_crypto_scrypt_sync),
        // node 26: crypto.argon2 / argon2Sync and crypto.createMac.
        ("cryptoArgon2Sync", op_crypto_argon2_sync),
        ("cryptoMacCreate", op_crypto_mac_create),
        ("cryptoMacUpdate", op_crypto_mac_update),
        ("cryptoMacFinal", op_crypto_mac_final),
        // node 26: URLPattern's parser (urlpattern_ops.rs).
        ("urlPatternParse", op_url_pattern_parse),
        ("urlPatternMatchInput", op_url_pattern_match_input),
        ("cryptoHkdfSync", op_crypto_hkdf_sync),
        ("cryptoCipherCreate", op_crypto_cipher_create),
        ("cryptoCipherUpdate", op_crypto_cipher_update),
        ("cryptoCipherFinal", op_crypto_cipher_final),
        ("cryptoCipherFinalGcm", op_crypto_cipher_final_gcm),
        ("cryptoGcmOneShot", op_crypto_gcm_one_shot),
        ("cryptoCipherSetAad", op_crypto_cipher_set_aad),
        ("cryptoCipherGetAuthTag", op_crypto_cipher_get_auth_tag),
        ("cryptoCipherSetAuthTag", op_crypto_cipher_set_auth_tag),
        (
            "cryptoCipherSetAutoPadding",
            op_crypto_cipher_set_auto_padding
        ),
        // node:crypto wave 3: asymmetric sign/verify (RSA, ECDSA, Ed25519)
        ("cryptoSign", op_crypto_sign),
        ("cryptoVerify", op_crypto_verify),
        ("cryptoGenerateKeyPair", op_crypto_generate_keypair),
        // node:crypto wave 4: RSA encrypt/decrypt
        ("cryptoPublicEncrypt", op_crypto_public_encrypt),
        ("cryptoPrivateDecrypt", op_crypto_private_decrypt),
        ("cryptoPrivateEncrypt", op_crypto_private_encrypt),
        ("cryptoPublicDecrypt", op_crypto_public_decrypt),
        ("cryptoExtractPublicPem", op_crypto_extract_public_pem),
        ("cryptoRsaJwkComponents", op_crypto_rsa_jwk_components),
        // node:crypto wave 9: EC JWK import/export + RSA-PSS
        ("cryptoEcJwkImport", op_crypto_ec_jwk_import),
        ("cryptoEcJwkExport", op_crypto_ec_jwk_export),
        ("cryptoSignPss", op_crypto_sign_pss),
        ("cryptoVerifyPss", op_crypto_verify_pss),
        // node:crypto wave 5: ECDH key agreement
        ("cryptoEcdhGenerateKeys", op_crypto_ecdh_generate_keys),
        ("cryptoEcdhComputeSecret", op_crypto_ecdh_compute_secret),
        ("cryptoEcdhGetPublicKey", op_crypto_ecdh_get_public_key),
        // #489: crypto.diffieHellman and Ed25519 / X25519 key components
        ("cryptoDiffieHellman", op_crypto_diffie_hellman),
        ("cryptoOkpComponents", op_crypto_okp_components),
        ("cryptoDhGenerateKeys", op_crypto_dh_generate_keys),
        ("cryptoDhComputeSecret", op_crypto_dh_compute_secret),
        ("cryptoDhCheck", op_crypto_dh_check),
        ("cryptoX509Parse", op_crypto_x509_parse),
        ("cryptoGeneratePrime", op_crypto_generate_prime),
        ("cryptoCheckPrime", op_crypto_check_prime),
        // TLS sockets (node:tls)
        ("tlsConnect", op_tls_connect),
        ("tlsConnectOver", op_tls_connect_over),
        ("tlsPipeOpen", op_tls_pipe_open),
        ("tlsPipeOut", op_tls_pipe_out),
        ("tlsPipeIn", op_tls_pipe_in),
        ("tlsPipeInEnd", op_tls_pipe_in_end),
        ("tlsPipeClose", op_tls_pipe_close),
        ("tlsRead", op_tls_read),
        ("tlsWrite", op_tls_write),
        ("tlsClose", op_tls_close),
        ("tlsShutdown", op_tls_shutdown),
        ("tlsSetRef", op_tls_set_ref),
        ("tlsAcceptWrap", op_tls_accept_wrap),
        ("tlsServerContext", op_tls_server_context),
        ("tlsServerContextFree", op_tls_server_context_free),
        ("tlsClientContext", op_tls_client_context),
        ("tlsClientContextFree", op_tls_client_context_free),
        ("tlsCaCertificates", op_tls_ca_certificates),
        (
            "tlsSetDefaultCaCertificates",
            op_tls_set_default_ca_certificates
        ),
        ("tlsCanonicalizeIp", op_tls_canonicalize_ip),
        // oam:permissions query surface
        ("permissionsQuery", op_permissions_query),
        ("permissionEnabled", op_permission_enabled),
        // worker_threads
        ("workerNew", op_worker_new),
        ("workerPostMessage", op_worker_post_message),
        ("workerRecvMessage", op_worker_recv_message),
        ("workerTerminate", op_worker_terminate),
        ("parentPortPostMessage", op_parent_port_post_message),
        ("parentPortRecvMessage", op_parent_port_recv_message),
        ("parentPortSetRef", op_parent_port_set_ref),
        ("workerThreadId", op_worker_thread_id),
        ("workerIsMainThread", op_worker_is_main_thread),
        ("workerGetData", op_worker_get_data),
        // child_process
        ("spawnSync", op_spawn_sync),
        ("spawnAsync", op_spawn_async),
        ("spawnKill", op_spawn_kill),
        ("spawnReadStdout", op_spawn_read_stdout),
        ("spawnReadStderr", op_spawn_read_stderr),
        ("spawnWrite", op_spawn_write),
        ("spawnCloseStdin", op_spawn_close_stdin),
        ("spawnWait", op_spawn_wait),
        ("spawnSetRef", op_spawn_set_ref),
        ("spawnForget", op_spawn_forget),
        // Windows extra-fd stdio (CDP-over-pipe for browsers). Real on Windows,
        // platform-error stubs elsewhere.
        ("spawnExtra", op_spawn_extra),
        ("spawnExtraRead", op_spawn_extra_read),
        ("spawnExtraWrite", op_spawn_extra_write),
        ("spawnExtraCloseFd", op_spawn_extra_close_fd),
        ("spawnExtraWait", op_spawn_extra_wait),
        ("spawnExtraKill", op_spawn_extra_kill),
        // cluster
        ("clusterFork", op_cluster_fork),
        ("clusterWorkerWait", op_cluster_worker_wait),
        ("clusterWorkerKill", op_cluster_worker_kill),
        ("clusterIsWorker", op_cluster_is_worker),
        // dns
        ("dnsLookup", op_dns_lookup),
        ("dnsLookupService", op_dns_lookup_service),
        ("dnsResolve", op_dns_resolve),
        ("dnsReverse", op_dns_reverse),
        ("dnsGetServers", op_dns_get_servers),
        ("dnsSetServers", op_dns_set_servers),
        ("dnsResolverNew", op_dns_resolver_new),
        ("dnsResolverFree", op_dns_resolver_free),
        ("dnsCancel", op_dns_cancel),
        ("dnsSetLocalAddress", op_dns_set_local_address),
        // stdin
        ("stdinRead", op_stdin_read),
        ("stdinSetRef", op_stdin_set_ref),
        ("stdinHandleType", op_stdin_handle_type),
        // os extended
        ("osRelease", op_os_release),
        ("osTotalMem", op_os_total_mem),
        ("osFreeMem", op_os_free_mem),
        ("osLoadavg", op_os_loadavg),
        ("osUptime", op_os_uptime),
        ("osGetPriority", op_os_get_priority),
        ("osSetPriority", op_os_set_priority),
        // v8 heap / process memory
        ("heapStatistics", op_heap_statistics),
        // v8.getHeapSnapshot / writeHeapSnapshot
        ("heapSnapshot", op_heap_snapshot),
        ("fsWriteHeapSnapshot", op_fs_write_heap_snapshot),
        ("heapSnapshotSeq", op_heap_snapshot_seq),
        ("processRss", op_process_rss),
        // cpu info (os.cpus(): model, speed and times per CPU)
        ("cpuInfo", op_cpu_info),
        // network interfaces
        ("networkInterfaces", op_network_interfaces),
        // process.cpuUsage / process.kill
        ("processCpuUsage", op_process_cpu_usage),
        ("processKill", op_process_kill),
        ("osSignals", op_os_signals),
        ("processUmask", op_process_umask),
    );

    let node_key = v8::String::new(scope, "node").unwrap();
    internal.set(scope, node_key.into(), node.into());
}

// ----------------------------------------------------------------- helpers

// Both now live in the js facade; the old paths stay for unconverted ops.
pub(crate) use crate::js::{arg_string, throw_type_error};

/// A port, as argument `index` of a socket op: an integer from 0 to 65535,
/// or nothing at all (undefined), which is 0 -- "any port" for a bind. JS
/// validates the port as node does before it gets here (`validatePort` in
/// node_compat.js); this is the backstop under it, so that no caller can
/// reach a DIFFERENT port than the one it named. An `as u16` cast did just
/// that (#163): it saturated 65536 and 70000 to 65535, truncated 1.5 to 1 and
/// turned `'abc'` into 0, and the net grant was then asked about the wrong
/// port too. Throws a RangeError and returns `None` for any value whose
/// ToNumber is not such an integer.
///
/// The value goes through ToNumber first, as an `as u16` cast's input did:
/// a numeric string names its number (`'80'` is 80) and `null`, `''`,
/// `false` and `[]` read as 0, `true` as 1. That is not a refusal of
/// non-numbers -- those spellings are left to `validatePort` above it, which
/// refuses them before any op runs.
fn port_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
    op: &str,
) -> Option<u16> {
    let value = args.get(index);
    if value.is_undefined() {
        return Some(0);
    }
    match value.number_value(scope).and_then(port_from_number) {
        Some(port) => Some(port),
        None => {
            let message = format!("{op}: the port must be an integer from 0 to 65535");
            let message = v8::String::new(scope, &message).unwrap();
            let exception = v8::Exception::range_error(scope, message);
            scope.throw_exception(exception);
            None
        }
    }
}

/// The port a JS number names, when it names one: no fraction, no NaN, no
/// infinity, nothing below 0 or above 65535.
fn port_from_number(n: f64) -> Option<u16> {
    (n.fract() == 0.0 && (0.0..=65535.0).contains(&n)).then_some(n as u16)
}

/// The id no handle has: what [`handle_id_arg`] answers for an argument that
/// names none. The shared id counter counts up from
/// `oam_core::FIRST_HANDLE_ID` and cannot reach it. (File descriptors are not
/// handle ids: they take [`fd_arg`] and resolve in the descriptor table only.)
const NO_HANDLE: u64 = u64::MAX;

/// A handle id, as argument `index` of an op that goes on to look the handle
/// up: the id when the argument is a non-negative integer, else
/// [`NO_HANDLE`], which every registry misses -- so a missing, NaN, negative
/// or fractional argument is "no such handle", as the ops' sync twins treat
/// it with their `id >= 0.0` guard. `unwrap_or(-1.0) as u64` saturated all of
/// those to id 0 instead: a real id's spelling, harmless only for as long as
/// no counter issues 0.
///
/// The argument goes through ToNumber first, so a non-number that coerces
/// to an integer names that id: `null`, `false` and `''` read as 0, which
/// the shared counter does not issue (it starts at
/// `oam_core::FIRST_HANDLE_ID`), and `'70'` as 70. The JS callers pass the
/// id the op handed them.
fn handle_id_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> u64 {
    args.get(index)
        .number_value(scope)
        .and_then(handle_id_from_number)
        .unwrap_or(NO_HANDLE)
}

/// The length argument of a read op (tcpRead, tlsRead, udpRecv,
/// fsReadChunk): 65536 when it is not a number or is NaN, else the number
/// cast to usize (negatives and fractions as the cast takes them). The ops
/// used `number_value(..).unwrap_or(65536.0)`, whose default fired only when
/// the conversion threw: an absent length read as NaN, so 0.
fn read_len_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> usize {
    let value = args.get(index);
    read_len_from(
        value
            .is_number()
            .then(|| value.number_value(scope))
            .flatten(),
    )
}

/// [`read_len_arg`]'s reading of the number, when there is one.
fn read_len_from(n: Option<f64>) -> usize {
    match n {
        Some(n) if !n.is_nan() => n as usize,
        _ => 65536,
    }
}

/// The handle id a JS number names, when it names one: an integer from 0 up
/// to the largest a JS number holds exactly (2^53 - 1).
fn handle_id_from_number(n: f64) -> Option<u64> {
    (n.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&n)).then_some(n as u64)
}

#[cfg(test)]
mod handle_id_arg_tests {
    use super::handle_id_from_number;

    #[test]
    fn only_a_non_negative_integer_names_a_handle() {
        assert_eq!(handle_id_from_number(0.0), Some(0));
        assert_eq!(handle_id_from_number(64.0), Some(64));
        assert_eq!(
            handle_id_from_number(9_007_199_254_740_991.0),
            Some(9_007_199_254_740_991)
        );
        // Each of these used to come out as id 0.
        assert_eq!(handle_id_from_number(-1.0), None);
        assert_eq!(handle_id_from_number(f64::NAN), None);
        assert_eq!(handle_id_from_number(1.5), None);
        assert_eq!(handle_id_from_number(f64::INFINITY), None);
        assert_eq!(handle_id_from_number(f64::NEG_INFINITY), None);
    }
}

#[cfg(test)]
mod read_len_arg_tests {
    use super::read_len_from;

    #[test]
    fn a_missing_or_nan_length_reads_the_default_window() {
        // An absent length reached the ops as NaN, which the old cast made 0.
        assert_eq!(read_len_from(None), 65536);
        assert_eq!(read_len_from(Some(f64::NAN)), 65536);
        assert_eq!(read_len_from(Some(4096.0)), 4096);
        assert_eq!(read_len_from(Some(0.0)), 0);
        assert_eq!(read_len_from(Some(-1.0)), 0);
    }
}

#[cfg(test)]
mod port_arg_tests {
    use super::port_from_number;

    /// #163: every value the old `as u16` cast turned into some OTHER port
    /// is refused, and every port is itself.
    #[test]
    fn only_a_port_is_a_port() {
        for (n, port) in [(0.0, 0), (-0.0, 0), (1.0, 1), (80.0, 80), (65535.0, 65535)] {
            assert_eq!(port_from_number(n), Some(port), "{n}");
        }
        for n in [
            -1.0,
            65536.0,
            70000.0,
            1.5,
            0.5,
            65535.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            4294967376.0, // 2^32 + 80: wraps to 80 under a u32 cast
        ] {
            assert_eq!(port_from_number(n), None, "{n}");
        }
    }
}

macro_rules! core_runtime {
    ($scope:expr) => {{
        if let Err(e) = crate::ensure_core_runtime_in_scope($scope) {
            crate::throw_runtime_start_error($scope, &e);
            return;
        }
        match $scope.get_slot::<oam_core::CoreRuntime>() {
            Some(rt) => rt,
            None => {
                throw_type_error($scope, "internal: runtime not initialized");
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
        match $scope.get_slot_mut::<oam_core::CoreRuntime>() {
            Some(rt) => rt,
            None => {
                throw_type_error($scope, "internal: runtime not initialized");
                return;
            }
        }
    }};
}

/// Node's `err.errno`. Single source of truth lives in oam_core so the
/// child-spawn failure body can use the same table; see its doc comment.
fn node_errno(code: &str, error: &std::io::Error) -> Option<i32> {
    oam_core::node_errno(code, error)
}

/// Throw node's system-error shape for a PATH operation.
///
/// `path` is reported verbatim, including when it is genuinely empty:
/// `fs.openSync("")` gives node `ENOENT: no such file or directory, open ''`
/// with `path: ''` present. For an operation on a descriptor, which has no
/// path at all, use `throw_fd_error` -- inferring "no path" from `path == ""`
/// conflated the two and stripped the quotes off every empty-path error.
///
/// The path shown is the op's OS path with the prefix taken off
/// (`FsPath::shown`), as node's `StringFromPath` shows it: on Windows the
/// resolved path (`stat 'C:\cwd\x'`), never the OS path resolved again.
fn throw_node_error(
    scope: &mut v8::PinScope<'_, '_>,
    syscall: &str,
    path: &oam_core::FsPath,
    error: &std::io::Error,
) {
    throw_node_error_as_passed(scope, syscall, &path.shown(), error);
}

/// `throw_node_error` naming `path` exactly as given: for mkdtemp, whose
/// template node does not resolve, and a path already shown.
fn throw_node_error_as_passed(
    scope: &mut v8::PinScope<'_, '_>,
    syscall: &str,
    path: &str,
    error: &std::io::Error,
) {
    let code = node_error_code(error);
    let message = node_error_message(code, syscall, path, error);
    throw_system_error(scope, code, &message, syscall, Some(path), error);
}

/// node's system error for a TWO-path operation (rename, copyfile, link,
/// symlink): `'path' -> 'dest'` in the message, and a `dest` property after
/// `path`. The caller passes both as they are to be shown.
fn throw_node_error_dest(
    scope: &mut v8::PinScope<'_, '_>,
    syscall: &str,
    path: &str,
    dest: &str,
    error: &std::io::Error,
) {
    let code = node_error_code(error);
    let message = oam_core::node_error_message_dest(code, syscall, path, dest, error);
    let exception = system_error(
        scope,
        code,
        &message,
        syscall,
        Some(path),
        Some(dest),
        error,
    );
    scope.throw_exception(exception);
}

/// `throw_node_error` for an operation with call-site error rules: the
/// syscall a failure names and whether it carries the path can depend on the
/// operation (see `oam_core::fs_error_at`).
fn throw_fs_error(
    scope: &mut v8::PinScope<'_, '_>,
    site: oam_core::FsSite,
    syscall: &'static str,
    path: &oam_core::FsPath,
    error: &std::io::Error,
) {
    let failure = oam_core::fs_error_at(site, syscall, path.os(), error);
    let shown = path.shown();
    let message = oam_core::fs_error_message(failure, &shown, error);
    throw_system_error(
        scope,
        failure.code,
        &message,
        failure.syscall,
        failure.has_path.then_some(&*shown),
        error,
    );
}

/// Throw a failed whole-file operation (readFile / writeFile / appendFile) as
/// node does: the open half names syscall `open` and the path, the read or
/// write half names `read` / `write` and no path (`oam_core::whole_file_error`).
fn throw_whole_file_error(
    scope: &mut v8::PinScope<'_, '_>,
    site: oam_core::FsSite,
    path: &oam_core::FsPath,
    error: &oam_core::WholeFileError,
) {
    let failure = oam_core::whole_file_error(site, path.os(), error);
    let shown = path.shown();
    let message = oam_core::fs_error_message(failure, &shown, error.io());
    throw_system_error(
        scope,
        failure.code,
        &message,
        failure.syscall,
        failure.has_path.then_some(&*shown),
        error.io(),
    );
}

/// Throw node's system-error shape for an operation on an ALREADY-OPEN
/// descriptor: no `path` property, no path segment in the message, and a
/// wrong-mode denial reported as EBADF rather than EACCES (see
/// `oam_core::fd_error_code`).
fn throw_fd_error(scope: &mut v8::PinScope<'_, '_>, syscall: &str, error: &std::io::Error) {
    let code = oam_core::fd_error_code(error);
    let message = oam_core::node_error_message_fd(code, syscall, error);
    throw_system_error(scope, code, &message, syscall, None, error);
}

/// A failed fd operation other than a read or write (fstat, fsync, ftruncate,
/// fchmod, fchown, futimes): the error's own code (a read/write's access
/// failure is EBADF, these keep EPERM), and no path. These were thrown with an
/// empty path, which node never sets: `path: ''` and `, fsync ''` in the
/// message.
fn throw_fd_op_error(scope: &mut v8::PinScope<'_, '_>, syscall: &str, error: &std::io::Error) {
    let code = oam_core::node_error_code(error);
    let message = oam_core::node_error_message_fd(code, syscall, error);
    throw_system_error(scope, code, &message, syscall, None, error);
}

fn throw_system_error(
    scope: &mut v8::PinScope<'_, '_>,
    code: &str,
    message: &str,
    syscall: &str,
    path: Option<&str>,
    error: &std::io::Error,
) {
    let exception = system_error(scope, code, message, syscall, path, None, error);
    scope.throw_exception(exception);
}

/// node's system-error object, built and handed back rather than thrown: for
/// an op that returns a failure to its JS caller (see `stdio_write_failed`).
/// `dest` is the second path of a two-path call (rename, copyfile, link,
/// symlink), set after `path` as node sets it; `None` for every other call.
fn system_error<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    code: &str,
    message: &str,
    syscall: &str,
    path: Option<&str>,
    dest: Option<&str>,
    error: &std::io::Error,
) -> v8::Local<'s, v8::Value> {
    let message_v8 =
        v8::String::new(scope, message).unwrap_or_else(|| v8::String::new(scope, code).unwrap());
    let exception = v8::Exception::error(scope, message_v8);
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
        // ORDER IS PART OF THE SHAPE. `Object.keys(err)` is observable, and
        // node's fs errors enumerate errno, code, syscall, path -- measured on
        // a closed-fd readSync: node gives ["errno","code","syscall"] where oam
        // gave ["code","syscall","errno"]. Anything that snapshots or diffs an
        // error object (a test, a serialiser, a reporter) sees the difference,
        // so errno is set FIRST rather than appended after the string props.
        if let Some(errno) = node_errno(code, error)
            && let Some(key) = v8::String::new(scope, "errno")
        {
            // A Number, not a string: node's negative libuv error number.
            let val = v8::Integer::new(scope, errno);
            obj.set(scope, key.into(), val.into());
        }
        // `path` is present only for a path operation. An fd error has no path
        // in node at all -- it is not an empty one -- and emitting `path: ''`
        // put a fourth key on `Object.keys(err)` that node never has. `dest`
        // follows `path` for a two-path call, in node's order.
        let props = [
            Some(("code", code)),
            Some(("syscall", syscall)),
            path.map(|p| ("path", p)),
            dest.map(|d| ("dest", d)),
        ];
        for (name, value) in props.into_iter().flatten() {
            let key = v8::String::new(scope, name).unwrap();
            if let Some(value) = v8::String::new(scope, value) {
                obj.set(scope, key.into(), value.into());
            }
        }
        keep_win32_code(scope, obj, oam_core::unknown_win32_error(code, error));
    }
    exception
}

/// The Win32 code behind an `UNKNOWN`, kept on the error as a non-enumerable
/// own `winError` (#442; docs/node-divergences.md #59). libuv calls a code
/// UNKNOWN when its table has no row for it, and node's error then says
/// nothing about which code it was; this keeps the code where a catch can
/// read it -- `err.winError`, `util.inspect(err, { showHidden: true })`,
/// `Object.getOwnPropertyNames` -- without touching the node-facing shape:
/// `Object.keys`, `JSON.stringify`, `assert.deepStrictEqual` and plain
/// `util.inspect` see enumerable keys only. Defined LAST, so node's own-name
/// order is a prefix of oam's; writable and configurable, as an assignment
/// would leave it. `None` -- a named code, no OS code, or not Windows -- adds
/// nothing.
fn keep_win32_code<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    obj: v8::Local<'s, v8::Object>,
    win_error: Option<u32>,
) {
    if let Some(raw) = win_error
        && let Some(key) = v8::String::new(scope, "winError")
    {
        let value = v8::Integer::new_from_unsigned(scope, raw);
        obj.define_own_property(
            scope,
            key.into(),
            value.into(),
            v8::PropertyAttribute::DONT_ENUM,
        );
    }
}

/// A read / write position argument as node's binding reads one (GetOffset):
/// an integer number is the position (pread/pwrite) -- negative ones
/// included, which `oam_core::file_offset` resolves per platform -- anything
/// else (absent, null, a fraction, NaN) is the current cursor. Shared by the
/// read/write natives so the coercion cannot drift between them.
fn optional_position(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> Option<i64> {
    let value = args.get(index);
    if !value.is_number() {
        return None;
    }
    let p = value.number_value(scope).unwrap_or(f64::NAN);
    (p.is_finite() && p.fract() == 0.0).then_some(p as i64)
}

/// Bytes from a write payload: ArrayBufferView copies, anything else goes
/// through ToString as UTF-8 (Node coerces the same way for strings).
pub(crate) fn arg_bytes(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> Option<Vec<u8>> {
    let value = args.get(index);
    if value.is_undefined() || value.is_null() {
        return None;
    }
    if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(value) {
        let mut bytes = vec![0u8; view.byte_length()];
        let copied = view.copy_contents(&mut bytes);
        bytes.truncate(copied);
        return Some(bytes);
    }
    let text = value.to_string(scope)?.to_rust_string_lossy(scope);
    Some(text.into_bytes())
}

pub(crate) fn bytes_to_uint8array<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    bytes: Vec<u8>,
) -> Option<v8::Local<'s, v8::Value>> {
    let len = bytes.len();
    let store = v8::ArrayBuffer::new_backing_store_from_bytes(bytes.into_boxed_slice());
    let store = store.make_shared();
    let buffer = v8::ArrayBuffer::with_backing_store(scope, &store);
    let array = v8::Uint8Array::new(scope, buffer, 0, len)?;
    Some(array.into())
}

fn return_json(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    json: &str,
) {
    if let Some(text) = v8::String::new(scope, json)
        && let Some(value) = v8::json::parse(scope, text)
    {
        rv.set(value);
    }
}

/// The bytes a stat takes in an ArrayBuffer: its doubles, then its integers
/// (see `oam_core::ops::StatRecord`). The JS side's STAT_RECORD_BYTES.
const STAT_RECORD_BYTES: usize = (oam_core::ops::STAT_NUMBERS + oam_core::ops::STAT_EXACT) * 8;

/// Writes `record` into the first STAT_RECORD_BYTES of `cells`, in the
/// platform's byte order, which is the order a typed array reads.
fn write_stat_record(cells: &[std::cell::Cell<u8>], record: &oam_core::ops::StatRecord) {
    let doubles = record.numbers.iter().map(|value| value.to_ne_bytes());
    let integers = record.exact.iter().map(|value| value.to_ne_bytes());
    for (slot, bytes) in cells.as_chunks::<8>().0.iter().zip(doubles.chain(integers)) {
        for (cell, byte) in slot.iter().zip(bytes) {
            cell.set(byte);
        }
    }
}

/// An async stat's result: a Float64Array over a buffer of its own, since
/// the promise's reaction runs after other stats may have completed. The
/// JS side reads the integers through a BigInt64Array over the same buffer.
pub(crate) fn stat_record_array<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    record: &oam_core::ops::StatRecord,
) -> Option<v8::Local<'s, v8::Value>> {
    let buffer = v8::ArrayBuffer::new(scope, STAT_RECORD_BYTES);
    write_stat_record(&buffer.get_backing_store(), record);
    let array = v8::Float64Array::new(scope, buffer, 0, oam_core::ops::STAT_NUMBERS)?;
    Some(array.into())
}

/// The Float64Array a sync stat writes into: the caller's, reused across
/// calls, as node's sync stats fill its binding's one `statValues` array and
/// the JS side constructs the Stats from it at once -- no allocation, and no
/// JSON for V8 to parse, per stat. Throws a TypeError (and answers None)
/// when the argument is not one with room for a whole record past its
/// offset, or is a view over a SharedArrayBuffer.
fn stat_values_arg<'a>(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'a>,
    index: i32,
) -> Option<v8::Local<'a, v8::Float64Array>> {
    let array = v8::Local::<v8::Float64Array>::try_from(args.get(index))
        .ok()
        .filter(|array| {
            array.buffer(scope).is_some_and(|buffer| {
                buffer.byte_length() >= array.byte_offset() + STAT_RECORD_BYTES
            })
        });
    if array.is_none() {
        throw_type_error(
            scope,
            "stat values must be a Float64Array with room for a stat",
        );
        return None;
    }
    // Shared memory: the write below goes through the backing store as
    // `&[Cell<u8>]`, which promises nothing else writes those bytes for the
    // borrow's life -- a promise a SharedArrayBuffer cannot keep, since a
    // Worker may store into it while the record is written (the same hazard
    // bufferDecode declines). The sync stat's only caller is oam's own JS
    // side, which always passes a buffer of its own; a shared view is
    // refused rather than raced.
    let shared = array
        .and_then(|array| array.buffer(scope))
        .is_some_and(|buffer| buffer.get_backing_store().is_shared());
    if shared {
        throw_type_error(scope, "stat values must not be a SharedArrayBuffer view");
        return None;
    }
    array
}

/// Writes `record` into `values` (from stat_values_arg) and returns it.
///
/// Unreachable arms: `stat_values_arg` already required a non-detached,
/// non-shared buffer with room, so `buffer`/`cells.get(..)` cannot fail here;
/// the early returns are defensive, not a silent `undefined` contract.
fn return_stat_record(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    values: v8::Local<'_, v8::Float64Array>,
    record: &oam_core::ops::StatRecord,
) {
    let Some(buffer) = values.buffer(scope) else {
        return;
    };
    let store = buffer.get_backing_store();
    let cells: &[std::cell::Cell<u8>] = &store;
    let start = values.byte_offset();
    if let Some(cells) = cells.get(start..start + STAT_RECORD_BYTES) {
        write_stat_record(cells, record);
        rv.set(values.into());
    }
}

/// A listing's `[names, kinds]`: two arrays of strings, the kinds as the
/// JS side names them (`EntryKind::name`: "file", "dir", "symlink",
/// "fifo", "socket", "char", "block"), internalized, so a
/// `kind === "dir"` against a literal compares one pointer. Built here in
/// place of a JSON array of `{name, kind}` objects V8 had to parse back.
pub(crate) fn listing_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    listing: &oam_core::ops::DirListing,
) -> Option<v8::Local<'s, v8::Value>> {
    use oam_core::ops::EntryKind;
    // Indexed by discriminant: `EntryKind::ALL` holds every kind in that
    // order.
    let kind_names = EntryKind::ALL
        .into_iter()
        .map(|kind| {
            v8::String::new_from_one_byte(
                scope,
                kind.name().as_bytes(),
                v8::NewStringType::Internalized,
            )
            .map(v8::Local::<v8::Value>::from)
        })
        .collect::<Option<Vec<_>>>()?;
    let names = listing
        .names
        .iter()
        .map(|name| v8::String::new(scope, name).map(v8::Local::<v8::Value>::from))
        .collect::<Option<Vec<_>>>()?;
    let kinds: Vec<v8::Local<v8::Value>> = listing
        .kinds
        .iter()
        .map(|kind| kind_names[*kind as usize])
        .collect();
    let names = v8::Array::new_with_elements(scope, &names);
    let kinds = v8::Array::new_with_elements(scope, &kinds);
    Some(v8::Array::new_with_elements(scope, &[names.into(), kinds.into()]).into())
}

/// The URL component order this helper emits, and the JS `URL` class indexes
/// (`_c` in `js/node_compat.js`): href, protocol, username, password,
/// hostname, port, host, pathname, search, hash, origin. Used by
/// [`op_url_update`], whose answer replaces every component at once (a
/// mutation may move the host, the path and the origin together).
///
/// A flat array of 11 strings, not an object with 11 named properties: the
/// object form spent one `v8::String::new` per key plus one `obj.set` call
/// per property inside the op, which measured ~55 ms per 20k parses against
/// ~5 ms for the parse itself. The read path (`URL` getters) does not come
/// through here at all any more: it asks [`op_url_part`] for one component
/// at a time.
fn return_url_array(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    parsed: &ada_url::Url,
) {
    let origin = parsed.origin();
    let values: [&str; 11] = [
        parsed.href(),
        parsed.protocol(),
        parsed.username(),
        parsed.password(),
        parsed.hostname(),
        parsed.port(),
        parsed.host(),
        parsed.pathname(),
        parsed.search(),
        parsed.hash(),
        &origin,
    ];
    let mut items: [v8::Local<v8::Value>; 11] = [v8::undefined(scope).into(); 11];
    let mut filled = 0usize;
    for (slot, val) in items.iter_mut().zip(values) {
        match v8::String::new(scope, val) {
            Some(v) => {
                *slot = v.into();
                filled += 1;
            }
            None => break,
        }
    }
    if filled == 11 {
        let array = v8::Array::new_with_elements(scope, &items);
        rv.set(array.into());
    }
}

// ----------------------------------------------------- process / os natives

fn op_env(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // Filter by the `env` permission rather than throwing on a denied read.
    // process.env is handed to JS as a snapshot object, so there is no
    // per-property hook to throw from; a denied variable is simply absent and
    // reads as undefined. That also avoids leaking the names of variables the
    // script may not see, which an exception message would do.
    //
    // Collected before the object is built because get_permissions borrows the
    // scope immutably while v8::String::new needs it mutably.
    //
    // A Windows name that starts with '=' (the hidden per-drive cwds `=C:`,
    // and `=ExitCode`, `=::`) is left out: node's enumerator skips them
    // (node_env_var.cc), so Object.keys(process.env) never lists one and a
    // child handed process.env does not get one. A read of such a name goes
    // to the live process environment instead -- see op_env_hidden.
    //
    // A worker thread's environment is the one its Worker's `env` option
    // gave it (crate::worker::WorkerEnv), not the process environment, and
    // it is not filtered again: what it holds came from the creator's
    // process.env, already filtered, or from an object the script built
    // itself. A shared store (SHARE_ENV) is read by the JS layer directly.
    let allowed: Vec<(String, String)> =
        if let Some(env) = scope.get_slot::<crate::worker::WorkerEnv>() {
            env.pairs.clone()
        } else {
            let perms = get_permissions(scope);
            // vars_os, decoded lossily: std::env::vars() PANICS on the first
            // name or value that is not valid Unicode (a raw 0xFF byte on
            // unix, a lone surrogate on Windows), and a panic inside a V8
            // callback takes the process down. Node exposes such an entry
            // lossily; here what does not decode becomes U+FFFD.
            std::env::vars_os()
                .map(|(name, value)| {
                    let name = name.to_string_lossy().into_owned();
                    (name, value.to_string_lossy().into_owned())
                })
                .filter(|(name, _)| !is_hidden_env_name(name) && perms.check_env(name).is_ok())
                .collect()
        };
    let env = v8::Object::new(scope);
    for (name, value) in allowed {
        let Some(key) = v8::String::new(scope, &name) else {
            continue;
        };
        let Some(value) = v8::String::new(scope, &value) else {
            continue;
        };
        env.set(scope, key.into(), value.into());
    }
    rv.set(env.into());
}

/// A name Windows keeps out of sight in the environment block: one that starts
/// with '=' (`=C:` holds drive C's cwd). There is no such thing on POSIX, where
/// '=' cannot start a name.
fn is_hidden_env_name(name: &str) -> bool {
    cfg!(windows) && name.starts_with('=')
}

/// `__oam.node.envHidden(name, remove)`: the live value of a hidden Windows
/// variable (`=C:`), or undefined; with `remove`, the variable is removed first
/// and undefined returned.
///
/// node reads every process.env name through GetEnvironmentVariableW at the
/// time of the read, so `process.env['=C:']` after `process.chdir('C:\\Users')`
/// reads `C:\Users` (libuv's uv_chdir updates `=C:`); the snapshot op_env
/// takes cannot, so the process.env proxy routes these names here. Removal is
/// node's `delete process.env['=C:']` (uv_os_unsetenv). An assignment is not
/// offered: node's setter ignores a name that starts with '=' (measured on
/// v22.22.2: the value reads back unchanged). Any other name is refused, so
/// this is no general environment writer; a name the env permission denies
/// reads as undefined and is left in place, as op_env leaves it out.
fn op_env_hidden(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(name) = arg_string(scope, &args, 0) else {
        return;
    };
    if !is_hidden_env_name(&name) || get_permissions(scope).check_env(&name).is_err() {
        return;
    }
    if args.get(1).is_true() {
        set_process_env(&name, None);
        return;
    }
    if let Some(value) = std::env::var_os(&name)
        && let Some(value) = v8::String::new(scope, &value.to_string_lossy())
    {
        rv.set(value.into());
    }
}

/// The variable child_process.fork() names its IPC channel in: the port, and
/// after a `:` the per-child token the child presents on connecting
/// (`<port>:<token>`; the JS side splits it).
const FORK_IPC_PORT_VAR: &str = "OAM_FORK_IPC_PORT";

/// `__oam.node.forkIpcPort()`: the value of the IPC channel this process was
/// forked with, or `undefined`. It is taken out of the environment as it is
/// read, as node's setupChildProcessIpcChannel deletes NODE_CHANNEL_FD: a
/// forked child's process.env does not hold it, so neither do its own
/// children nor its workers, which would otherwise connect to the same
/// parent. Read from the real environment, not through process.env: the
/// channel is oam's own plumbing, so the --allow-env grant (which decides
/// what the script may read) does not decide whether a forked child has
/// its channel.
fn op_fork_ipc_port(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(port) = std::env::var_os(FORK_IPC_PORT_VAR) else {
        return;
    };
    set_process_env(FORK_IPC_PORT_VAR, None);
    let port = port.to_string_lossy();
    // Kept natively too: an exit with messages still queued behind the
    // channel's connect sends them itself (oam_core::fork_ipc).
    oam_core::fork_ipc::set_channel(&port);
    if let Some(port) = v8::String::new(scope, &port) {
        rv.set(port.into());
    }
}

/// `__oam.node.forkIpcQueue(frame)`: a `process.send()` message queued
/// behind the IPC channel's connect, as it will go on the wire. Held
/// natively as well as in JS so that an exit before the connect is up still
/// sends it (oam_core::fork_ipc); a no-op in a process with no channel.
fn op_fork_ipc_queue(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(frame) = arg_bytes(scope, &args, 0) else {
        throw_type_error(scope, "forkIpcQueue requires data");
        return;
    };
    oam_core::fork_ipc::queue_unsent(&frame);
}

/// `__oam.node.forkIpcQueueClear()`: the queue [`op_fork_ipc_queue`] built
/// is JS's again -- written to the connected channel, or failed with it.
fn op_fork_ipc_queue_clear(
    _scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    oam_core::fork_ipc::clear_unsent();
}

/// `__oam.node.envWorker()`: `null` on the main thread; on a worker thread
/// `{ shared, fold, real, base }` from its [`crate::worker::WorkerEnv`] --
/// the SHARE_ENV store's id (absent for a worker with its own store),
/// whether names fold case, whether the shared store is the real (main
/// thread's) environment, and `base`, as an object: the values its creator's
/// environment had when the worker was made of libuv's Windows additions
/// (USERPROFILE among them) and, off Windows, HOME -- what the worker reads
/// for os.homedir() and for libuv's additions to a child it spawns, unless
/// `real` (then it reads the shared store, live).
fn op_env_worker(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some((shared, fold, real, base)) = scope
        .get_slot::<crate::worker::WorkerEnv>()
        .map(|env| (env.shared, env.fold, env.real, env.base.clone()))
    else {
        rv.set_null();
        return;
    };
    let info = v8::Object::new(scope);
    if let Some(id) = shared {
        let key = v8::String::new(scope, "shared").unwrap();
        let value = v8::Number::new(scope, id as f64);
        info.set(scope, key.into(), value.into());
    }
    let key = v8::String::new(scope, "fold").unwrap();
    let value = v8::Boolean::new(scope, fold);
    info.set(scope, key.into(), value.into());
    let key = v8::String::new(scope, "real").unwrap();
    let value = v8::Boolean::new(scope, real);
    info.set(scope, key.into(), value.into());
    let base_obj = v8::Object::new(scope);
    for (name, value) in base {
        let (Some(name), Some(value)) = (
            v8::String::new(scope, &name),
            v8::String::new(scope, &value),
        ) else {
            continue;
        };
        base_obj.set(scope, name.into(), value.into());
    }
    let key = v8::String::new(scope, "base").unwrap();
    info.set(scope, key.into(), base_obj.into());
    rv.set(info.into());
}

/// The id argument of the envShared* ops.
fn shared_env_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
) -> u64 {
    handle_id_arg(scope, args, 0)
}

/// `__oam.node.envShareNew(json)`: a new SHARE_ENV store holding the
/// `[[name, value], ...]` pairs in `json`; returns its id.
fn op_env_share_new(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let pairs: Vec<(String, String)> = arg_string(scope, &args, 0)
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let id = crate::worker::shared_env_new(pairs);
    rv.set(v8::Number::new(scope, id as f64).into());
}

/// `__oam.node.envSharedVersion(id)`: the store's version (-1 for an
/// unknown id, which never matches a version read).
fn op_env_shared_version(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = shared_env_id(scope, &args);
    let version = crate::worker::shared_env_version(id).map_or(-1.0, |v| v as f64);
    rv.set(v8::Number::new(scope, version).into());
}

/// `__oam.node.envSharedRead(id)`: `{"version": n, "pairs": [[name, value],
/// ...]}` as JSON, read together.
fn op_env_shared_read(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = shared_env_id(scope, &args);
    let (version, pairs) = crate::worker::shared_env_read(id).unwrap_or_default();
    let json = serde_json::json!({ "version": version, "pairs": pairs }).to_string();
    if let Some(json) = v8::String::new(scope, &json) {
        rv.set(json.into());
    }
}

/// `__oam.node.envSharedSet(id, name, value)`: set `name` in the store, or
/// remove it when `value` is undefined; returns the new version (-1 for an
/// unknown id).
fn op_env_shared_set(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = shared_env_id(scope, &args);
    let Some(name) = arg_string(scope, &args, 1) else {
        return;
    };
    let value = if args.get(2).is_undefined() {
        None
    } else {
        arg_string(scope, &args, 2)
    };
    let version = crate::worker::shared_env_set(id, &name, value).map_or(-1.0, |v| v as f64);
    rv.set(v8::Number::new(scope, version).into());
}

fn op_argv(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // The embedder declares argv explicitly (JsRuntime::set_process_argv) —
    // re-deriving it from env::args() leaked oam's own flag VALUES into
    // script args and displaced argv[1]. No slot = embedded context: just
    // [exe], like a Node REPL.
    let argv: Vec<String> = scope
        .get_slot::<crate::ProcessArgv>()
        .map(|slot| slot.0.clone())
        .unwrap_or_else(|| {
            vec![
                std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "oam".to_string()),
            ]
        });
    let elements: Vec<v8::Local<v8::Value>> = argv
        .iter()
        .filter_map(|a| v8::String::new(scope, a).map(Into::into))
        .collect();
    let array = v8::Array::new_with_elements(scope, &elements);
    rv.set(array.into());
}

/// `natives.argv0() -> string`: node's bootstrap `process.argv0`, captured once
/// from the OS command line's first token before node overwrites `argv[0]`
/// with execPath. That token is what a spawn's `argv0` sets, and node's
/// `process.argv0` reports it while `process.argv[0]` stays execPath -- so
/// this reads the raw token, NOT the embedder-declared argv (whose [0] IS
/// execPath), keeping the two properties independent as node keeps them.
/// std's `args_os` on Windows parses `GetCommandLineW`'s first token exactly
/// as the CRT does; on unix it is the raw argv[0].
fn op_argv0(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let raw = std::env::args_os().next().unwrap_or_default();
    let s =
        v8::String::new(scope, &raw.to_string_lossy()).unwrap_or_else(|| v8::String::empty(scope));
    rv.set(s.into());
}

fn op_cwd(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string());
    if let Some(value) = v8::String::new(scope, &cwd) {
        rv.set(value.into());
    }
}

fn op_chdir(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    // The cwd is the process's, not the isolate's: a chdir on a Worker's
    // thread would move it under the main thread and every other worker.
    // node refuses process.chdir() in a worker (ERR_WORKER_UNSUPPORTED_OPERATION);
    // this keeps the op from doing it whoever calls it.
    if scope
        .get_slot::<oam_core::worker::WorkerContext>()
        .is_some()
    {
        let message =
            v8::String::new(scope, "process.chdir() is not supported in workers").unwrap();
        let exception = v8::Exception::type_error(scope, message);
        if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
            let key = v8::String::new(scope, "code").unwrap();
            let code = v8::String::new(scope, "ERR_WORKER_UNSUPPORTED_OPERATION").unwrap();
            obj.create_data_property(scope, key.into(), code.into());
        }
        scope.throw_exception(exception);
        return;
    }
    let Some(dir) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "chdir requires a path");
        return;
    };
    if let Err(e) = std::env::set_current_dir(&dir) {
        throw_node_error_as_passed(scope, "chdir", &oam_core::fs_error_path(&dir), &e);
        return;
    }
    record_drive_cwd();
}

/// Record the new cwd in its drive's hidden `=X:` variable, as libuv's
/// uv_chdir does after SetCurrentDirectoryW (src/win/util.c, v1.51.0):
/// SetCurrentDirectoryW leaves `=X:` alone, and node's resolve -- the one
/// `oam_core::FsPath` runs -- reads `=X:` before the cwd for a drive-relative
/// `X:name`, so without this every such path resolved against the directory
/// the process was launched with. The value is GetCurrentDirectoryW's, with
/// a trailing separator dropped unless it is a drive root (`C:\`); a cwd
/// with no drive letter (a UNC share) sets nothing, and the letter is upper
/// case.
#[cfg(windows)]
fn record_drive_cwd() {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let mut wide: Vec<u16> = cwd.as_os_str().encode_wide().collect();
    let is_root = wide.len() == 3 && wide[1] == u16::from(b':');
    if wide.last() == Some(&u16::from(b'\\')) && !is_root {
        wide.pop();
    }
    let letter = match wide.first().copied().and_then(|c| u8::try_from(c).ok()) {
        Some(c) if wide.get(1) == Some(&u16::from(b':')) && c.is_ascii_alphabetic() => {
            c.to_ascii_uppercase()
        }
        _ => return,
    };
    let name = format!("={}:", char::from(letter));
    set_process_env(&name, Some(&std::ffi::OsString::from_wide(&wide)));
}

/// Only Windows keeps a per-drive cwd, so elsewhere a chdir has nothing to
/// record. The twin keeps `op_chdir` the same on every target: without it the
/// error arm's `return` is the function's last statement on unix, and clippy
/// 1.97 rejects it as `needless_return` (the 0.18.0 mac release leg).
#[cfg(not(windows))]
fn record_drive_cwd() {}

/// Set a variable in the process environment, or remove it with `None`: the
/// one place the ops change the real environment, each as node's own binding
/// does. The callers, all op bodies on an isolate thread:
///  - op_set_timezone: `process.env.TZ` set or deleted (main thread, or a
///    worker whose store is the real environment);
///  - record_drive_cwd: a chdir's `=X:` (Windows);
///  - op_env_hidden: `delete process.env['=X:']` (Windows);
///  - op_fork_ipc_port: OAM_FORK_IPC_PORT taken out as it is read;
///  - the cluster worker-id removal (`oam_core::cluster::WORKER_ID_VAR`).
///
/// The last two run during bootstrap: the main thread's call takes its
/// variable out before the script can have made a Worker, so a worker's own
/// bootstrap finds nothing to remove.
///
/// The name and the value stop at their first NUL, as libuv's
/// uv_os_setenv / uv_os_unsetenv read them (C strings): std's set_var and
/// remove_var panic on a NUL, and a panic in a V8 callback takes the
/// process down, so `process.env.TZ = 'a\0b'` aborted the process where
/// node sets TZ to `a`. A name that is empty there, is a lone `=`, or holds
/// a `=` past its first character (anywhere, on POSIX) is left alone
/// ([`env_name_for_os`]): no variable has such a
/// name, and std would panic on the OS refusing it (node ignores that
/// refusal).
fn set_process_env(name: &str, value: Option<&std::ffi::OsStr>) {
    let Some(name) = env_name_for_os(name) else {
        return;
    };
    let value = value.map(env_value_until_nul);
    let value = value.as_deref();
    // SAFETY: edition 2024 marks env mutation unsafe because on POSIX it
    // races other threads calling getenv. On Windows the environment block
    // is guarded by the process's own lock, which makes the mutation sound
    // on any thread (std::env::set_var's docs). On POSIX std's env lock
    // serialises this against every Rust reader and writer (std::env::var,
    // vars_os, another isolate's call here), but NOT against C code reading
    // `environ` directly: a getaddrinfo or localtime/tzset running on a
    // Worker's isolate thread or a runtime pool thread at the same moment.
    // That residue is not excluded here; it is the exposure node itself has
    // (its TZ setter and uv_os_setenv mutate the same block with libuv's
    // threadpool running), accepted so that `process.env.TZ = ...` takes
    // effect mid-run as it does there. The callers are the op bodies named
    // in the doc above, each on an isolate thread; the two bootstrap
    // removals change the environment only before any Worker's thread
    // exists.
    unsafe {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

/// The name [`set_process_env`] hands the OS: `name` up to its first NUL,
/// or `None` when that is empty, is a lone `=`, or holds a `=` past its
/// first character (Windows' hidden `=X:` names start with one). On POSIX a
/// `=` anywhere is refused: setenv/unsetenv answer EINVAL for it, which std
/// turns into a panic.
fn env_name_for_os(name: &str) -> Option<&str> {
    let name = name.split('\0').next().unwrap_or_default();
    let leading_eq_allowed = usize::from(cfg!(windows));
    let settable =
        !name.is_empty() && name != "=" && !name.chars().skip(leading_eq_allowed).any(|c| c == '=');
    settable.then_some(name)
}

/// `value` up to its first NUL.
fn env_value_until_nul(value: &std::ffi::OsStr) -> std::borrow::Cow<'_, std::ffi::OsStr> {
    use std::borrow::Cow;
    let bytes = value.as_encoded_bytes();
    let Some(end) = bytes.iter().position(|&b| b == 0) else {
        return Cow::Borrowed(value);
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Cow::Borrowed(std::ffi::OsStr::from_bytes(&bytes[..end]))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let _ = end;
        let wide: Vec<u16> = value.encode_wide().take_while(|&c| c != 0).collect();
        Cow::Owned(std::ffi::OsString::from_wide(&wide))
    }
}

#[cfg(test)]
mod set_process_env_tests {
    use super::{env_name_for_os, env_value_until_nul};
    use std::ffi::OsStr;

    #[test]
    fn a_name_stops_at_its_first_nul_and_an_unsettable_one_is_refused() {
        assert_eq!(env_name_for_os("TZ"), Some("TZ"));
        assert_eq!(env_name_for_os("TZ\0junk"), Some("TZ"));
        #[cfg(windows)]
        {
            assert_eq!(env_name_for_os("=C:"), Some("=C:"));
            assert_eq!(env_name_for_os("=C:\0junk"), Some("=C:"));
        }
        #[cfg(unix)]
        assert_eq!(env_name_for_os("=C:"), None);
        // std panics on each of these.
        assert_eq!(env_name_for_os(""), None);
        assert_eq!(env_name_for_os("\0TZ"), None);
        assert_eq!(env_name_for_os("=\0"), None);
        assert_eq!(env_name_for_os("A=B"), None);
        assert_eq!(env_name_for_os("=C:=x"), None);
        assert_eq!(env_name_for_os("\u{e9}=x"), None);
    }

    #[test]
    fn a_value_stops_at_its_first_nul() {
        assert_eq!(&*env_value_until_nul(OsStr::new("a\0b")), OsStr::new("a"));
        assert_eq!(&*env_value_until_nul(OsStr::new("\0")), OsStr::new(""));
        assert_eq!(
            &*env_value_until_nul(OsStr::new("Europe/Paris")),
            OsStr::new("Europe/Paris")
        );
    }
}

fn op_exit(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let code = args.get(0).int32_value(scope).unwrap_or(0);
    // node writes its compile cache on the way out of process.exit(); the
    // ESM entries still waiting for their post-evaluate store, and the CJS
    // wrappers whose body is running (this call among them), would be lost
    // here otherwise (see modules::flush_code_cache).
    crate::modules::flush_code_cache(scope);
    // No runtime drops on this path, so no addon is unloaded and no addon
    // env is freed; closing the envs keeps a destructor the C runtime runs
    // on the way out from getting back into V8 (napi::close_for_exit).
    #[cfg(feature = "napi")]
    crate::napi::close_for_exit(scope);
    // The hard exit itself: nothing JS runs after this. Emitting 'exit' is
    // the caller's job -- process.exit() emits it (and re-reads exitCode)
    // before process.reallyExit reaches this op; process.abort() takes the
    // op without it (documented divergence).
    oam_core::exit_process(code);
}

/// `__oam.node.compileCacheState()`: what node:module's compile-cache API
/// needs to answer, as `[disabledBy, directory, defaultDirectory,
/// versionDir]` -- `disabledBy` is the variable that turned the cache off
/// or undefined, `directory` the enabled API directory or undefined (see
/// code_cache::api_dir).
fn op_compile_cache_state(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // undefined for None, a string otherwise (undefined too in the
    // impossible case that V8 refuses a path-sized string).
    fn text<'s>(scope: &mut v8::PinScope<'s, '_>, s: Option<&str>) -> v8::Local<'s, v8::Value> {
        match s.and_then(|s| v8::String::new(scope, s)) {
            Some(s) => s.into(),
            None => v8::undefined(scope).into(),
        }
    }
    let disabled_by = text(scope, crate::code_cache::disabled_by());
    let directory = crate::code_cache::api_dir(scope);
    let directory = text(
        scope,
        directory.as_deref().map(|d| d.to_string_lossy()).as_deref(),
    );
    let default_dir = text(
        scope,
        Some(&crate::code_cache::default_dir().to_string_lossy()),
    );
    let version_dir = text(scope, Some(&crate::code_cache::api_version_dir()));
    let out =
        v8::Array::new_with_elements(scope, &[disabled_by, directory, default_dir, version_dir]);
    rv.set(out.into());
}

/// `__oam.node.compileCacheEnable(root)`: move this isolate's bytecode cache
/// to `root` (already created by the caller). Returns false when this
/// isolate chose a root already -- the caller then answers ALREADY_ENABLED.
/// A worker's call moves only the worker's cache, as in node.
fn op_compile_cache_enable(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(root) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "compileCacheEnable requires a directory");
        return;
    };
    let won = crate::code_cache::enable_at(scope, std::path::PathBuf::from(root));
    rv.set(v8::Boolean::new(scope, won).into());
}

/// `__oam.node.compileCacheFlush()`: `module.flushCompileCache()`.
fn op_compile_cache_flush(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    crate::modules::flush_code_cache(scope);
}

/// `__oam.node.stdoutWrite(chunk)`: `undefined`, or the error the write
/// failed with (see [`stdio_write_failed`]).
fn op_stdout_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // arg_bytes: views pass through VERBATIM (binary pipes stay binary),
    // strings encode as UTF-8.
    if let Some(bytes) = arg_bytes(scope, &args, 0) {
        // In a worker started with { stdout: true }, output belongs to the
        // parent's worker.stdout stream, not the shared process fd.
        if let Some(ctx) = scope.get_slot::<oam_core::worker::WorkerContext>()
            && ctx.pipe_stdout
        {
            let _ = ctx
                .outbox
                .send(oam_core::worker::WorkerEvent::Stdout(bytes));
            return;
        }
        if let Err(e) = stdout_write_whole(&bytes) {
            stdio_write_failed(scope, &mut rv, &e);
        }
    }
}

/// What a failed stdout or stderr write does.
///
/// A reader that went away ends the program, quietly, with exit 0 -- `oam
/// run x | head`. node emits EPIPE there instead; this is oam's divergence,
/// and it is kept for everything node would call EPIPE. std's BrokenPipe is
/// EPIPE, ERROR_BROKEN_PIPE and ERROR_NO_DATA; libuv also names
/// ERROR_PIPE_NOT_CONNECTED EPIPE, and that is what a pipe server's
/// DisconnectNamedPipe leaves the writer with (node reported
/// `EPIPE: broken pipe, write`, errno -4047, for it on v22.22.2).
///
/// Any other failure goes back to JS as the op's result, node's error for a
/// write to that descriptor -- `EBADF: bad file descriptor, write` with
/// errno, code and syscall, the shape node's fs.writeSync throws -- and the
/// caller delivers it the way node does: process.stdout's write callback and
/// 'error' event, fs.writeSync's throw. console.log ignores it. (node's
/// console swallows the first failed write too, but on a stdout that fails
/// synchronously a second failing console.log dies of an unhandled 'error';
/// oam's console.log does not write through process.stdout, so it stays
/// quiet.) The error used to be dropped here: a write that failed reported
/// success and its bytes were gone without a sign. Measured on node v22.22.2
/// (Windows) and v22.23.2 (Linux): a stdout opened read-only fails EBADF, a
/// pipe's read end on Windows EBADF, /dev/full ENOSPC, each with that shape.
/// A write to a named pipe's server end before any client has opened it fails
/// ERROR_PIPE_LISTENING, which libuv's table does not name: `UNKNOWN: unknown
/// error, write`, errno -4094, on node and oam alike -- and oam keeps the
/// Win32 code as `err.winError` (`keep_win32_code`, #442).
///
/// Not raised at all, as in node: a stdout that was never there. A NULL or
/// invalid handle cannot be duplicated, so the write goes through std's
/// stdout, which reports a write to it as done (`handle_ebadf`) -- node and
/// oam both run silently to exit 0 with a NULL, invalid or detached stdout
/// (measured) -- and a closed fd 1 or 2 on unix is /dev/null by the time
/// main runs (std reopens it, as node does).
fn stdio_write_failed(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    error: &std::io::Error,
) {
    let code = oam_core::fd_error_code(error);
    if error.kind() == std::io::ErrorKind::BrokenPipe || code == "EPIPE" {
        oam_core::exit_process(0);
    }
    let message = oam_core::node_error_message_fd(code, "write", error);
    let failure = system_error(scope, code, &message, "write", None, None, error);
    rv.set(failure);
}

/// One JS write, one OS write, as node's is.
///
/// `std::io::stdout()` is a `LineWriter`. Handed "rows\n...restore", it writes
/// everything through the LAST newline at once and buffers the tail until the
/// flush, so a single `process.stdout.write()` reached the OS as two writes a
/// few milliseconds apart. A terminal renders what it has in between, and for
/// a TUI frame -- hide the cursor, move, rewrite the rows, restore the cursor
/// -- that is the half-frame with the cursor hidden: flicker on every
/// keystroke. node writes each JS write whole: libuv hands a console the whole
/// payload through WriteConsoleW (in chunks of at most 8192 UTF-16 units) and
/// anything else through one WriteFile / write(2).
///
/// std's lock is held throughout, so a write from another thread -- a worker
/// that shares the process's stdout -- cannot land inside this one, and std's
/// own buffer is flushed first so anything written through it keeps its place.
///
/// A stdout the program closed (`fs.closeSync(1)`, unix) is EBADF, as node's
/// write(2) gets -- checked first, so nothing reaches whatever the OS gave
/// descriptor 1 to since.
fn stdout_write_whole(bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(e) = oam_core::closed_stdio_error(1) {
        return Err(e);
    }
    if bytes.is_empty() {
        return Ok(());
    }
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    lock.flush()?;
    #[cfg(windows)]
    if let Some(done) = win_console_write(ConsoleStream::Stdout, bytes) {
        return done;
    }
    let raw = raw_stdout();
    match raw.as_ref().and_then(Option::as_ref) {
        Some(file) => write_whole(file, bytes),
        // No handle of our own to write through (a detached process with no
        // stdout): std's path, as before.
        None => write_whole(&mut lock, bytes).and_then(|()| lock.flush()),
    }
}

/// The payload to a sink with no line buffering in front of it, in one OS
/// write for any payload the OS takes whole.
///
/// A sink that is not ready -- a pipe someone else put in non-blocking mode,
/// full because its reader is slow -- is waited out and written again, the
/// rest of the payload after what it took. That is what node's
/// process.stdout amounts to (libuv queues the write and finishes it as the
/// pipe drains): on Linux, a 1 MiB write to an O_NONBLOCK stdout pipe behind
/// a reader that sleeps 2s arrives whole, with no error, measured on node
/// v22.23.2. `write_all` gave up at the first EAGAIN, part-way through, and
/// the tail was lost -- and reported now, it would crash a program node runs.
/// The wait is a sleep that backs off to 50ms, not a poll(2): the same
/// outcome with no FFI.
fn write_whole(mut sink: impl std::io::Write, mut bytes: &[u8]) -> std::io::Result<()> {
    use std::io::ErrorKind;
    const FIRST_PAUSE: std::time::Duration = std::time::Duration::from_millis(1);
    const LONGEST_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);
    let mut pause = FIRST_PAUSE;
    while !bytes.is_empty() {
        match sink.write(bytes) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => {
                bytes = &bytes[n.min(bytes.len())..];
                pause = FIRST_PAUSE;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The process's stdout as a plain `File`: a duplicate of the descriptor /
/// handle, so the writes skip std's `LineWriter` and still reach the same pipe,
/// file or terminal. Made on first use; `None` when there is no stdout to
/// duplicate, and from the moment the program closes descriptor 1
/// (`forget_raw_stdout`). Taken under std's stdout lock by every user, the
/// closer included, so the mutex itself is never contended: whoever waits,
/// waits on the stdout lock.
static RAW_STDOUT: std::sync::Mutex<Option<Option<std::fs::File>>> = std::sync::Mutex::new(None);

fn raw_stdout() -> std::sync::MutexGuard<'static, Option<Option<std::fs::File>>> {
    let mut raw = RAW_STDOUT.lock().unwrap_or_else(|e| e.into_inner());
    if raw.is_none() {
        #[cfg(unix)]
        let owned = {
            use std::os::fd::AsFd;
            std::io::stdout().as_fd().try_clone_to_owned()
        };
        #[cfg(windows)]
        let owned = {
            use std::os::windows::io::AsHandle;
            std::io::stdout().as_handle().try_clone_to_owned()
        };
        *raw = Some(owned.ok().map(std::fs::File::from));
    }
    raw
}

/// Close the duplicate of a stdout the program has closed, so that it is
/// really closed: a pipe's reader sees EOF at `fs.closeSync(1)`, as under
/// node, not when the process exits.
fn forget_raw_stdout() {
    // Under std's stdout lock like every writer (it is re-entrant, so a
    // caller already holding it is fine): the one lock order, stdout then
    // RAW_STDOUT. A close from another thread (a Worker's fs.closeSync(1))
    // therefore waits for a write in flight to finish, write_whole's
    // not-ready pauses included, and only then drops the duplicate.
    let _stdout = std::io::stdout().lock();
    *RAW_STDOUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(None);
}

/// `oam_core::close_descriptor`, plus what closing the process's stdout
/// means for the runtime's own copy of it (unix only: on Windows 0-2 stay
/// open).
fn close_fd(files: &oam_core::FileRegistry, fd: u64) -> bool {
    let closed = oam_core::close_descriptor(files, fd);
    if closed && fd == 1 && oam_core::closed_stdio_error(1).is_some() {
        forget_raw_stdout();
    }
    closed
}

/// A Windows console gets UTF-16 through WriteConsoleW, as std and libuv give
/// it: WriteFile would hand it bytes to read in the console's code page, which
/// is not UTF-8 unless someone set it so. `None` when the stream is not a
/// console -- a pipe, a file, or the pipe an msys/mintty "pty" is made of --
/// and the caller writes the bytes as they are.
///
/// For stdout and for stderr, each with its own verdict and its own carried
/// bytes. stderr used to go to std's `Stderr` as bytes, and std's console
/// writer refuses a chunk that does not start with valid UTF-8
/// (`InvalidData`): `process.stderr.write(Buffer.from([0xff]))`, or a
/// child's code-page output piped to process.stderr, failed the write on a
/// console where node prints U+FFFD and goes on.
///
/// The caller holds std's lock on `stream`, which is what serialises the
/// carried bytes between threads.
#[cfg(windows)]
fn win_console_write(stream: ConsoleStream, bytes: &[u8]) -> Option<std::io::Result<()>> {
    use std::io::{IsTerminal, Write};
    use std::sync::atomic::{AtomicU8, Ordering};
    // What the stream turned out to be; it does not change during a run.
    const UNKNOWN: u8 = 0;
    const CONSOLE: u8 = 1;
    const NOT_CONSOLE: u8 = 2;
    static KINDS: [AtomicU8; 2] = [AtomicU8::new(UNKNOWN), AtomicU8::new(UNKNOWN)];
    static CARRIES: ConsoleCarries = ConsoleCarries::new();
    let (kind_of, fd) = (&KINDS[stream.slot()], stream.fd());

    let kind = kind_of.load(Ordering::Relaxed);
    if kind == NOT_CONSOLE {
        return None;
    }
    let h = win_std_handle(fd);
    let is_terminal = || match stream {
        ConsoleStream::Stdout => std::io::stdout().is_terminal(),
        ConsoleStream::Stderr => std::io::stderr().is_terminal(),
    };
    if kind == UNKNOWN && (h == 0 || h == -1 || !is_terminal()) {
        kind_of.store(NOT_CONSOLE, Ordering::Relaxed);
        return None;
    }
    let mut carry = CARRIES.of(stream);
    let ConsolePending {
        pending,
        wide,
        rest,
    } = console_pending(&carry, bytes);
    if wide.is_empty() {
        // Nothing to hand the console yet -- the whole write is the start of
        // one character. It is carried, and the stream's kind stays as it
        // was: only a WriteConsoleW that took units can vouch for a console,
        // and an msys/mintty "pty" (is_terminal says yes, WriteConsoleW
        // refuses the pipe) must not be taken for one on a write that never
        // asked.
        *carry = rest;
        return Some(Ok(()));
    }
    match win_write_console(h, &wide) {
        Ok(()) => {
            kind_of.store(CONSOLE, Ordering::Relaxed);
            *carry = rest;
            Some(Ok(()))
        }
        // The first write is where a "terminal" that is really a pipe (msys,
        // mintty) shows itself: WriteConsoleW refuses it before writing
        // anything, and the bytes go out as they are from then on -- with
        // whatever earlier partial character was being carried put back in
        // front of them.
        Err(_) if kind == UNKNOWN => {
            kind_of.store(NOT_CONSOLE, Ordering::Relaxed);
            *carry = Vec::new();
            // std's stdout and stderr locks are reentrant, so taking one
            // again under the caller's is fine.
            Some(match stream {
                ConsoleStream::Stdout => match raw_stdout().as_ref().and_then(Option::as_ref) {
                    Some(file) => write_whole(file, &pending),
                    None => {
                        let stdout = std::io::stdout();
                        let mut lock = stdout.lock();
                        write_whole(&mut lock, &pending).and_then(|()| lock.flush())
                    }
                },
                ConsoleStream::Stderr => {
                    let stderr = std::io::stderr();
                    let mut lock = stderr.lock();
                    write_whole(&mut lock, &pending).and_then(|()| lock.flush())
                }
            })
        }
        Err(e) => Some(Err(e)),
    }
}

/// Which of the process's two output streams a console write is for.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsoleStream {
    Stdout,
    Stderr,
}

#[cfg(any(windows, test))]
impl ConsoleStream {
    /// Where this stream's state sits in a two-entry per-stream table.
    const fn slot(self) -> usize {
        match self {
            ConsoleStream::Stdout => 0,
            ConsoleStream::Stderr => 1,
        }
    }

    /// The stream's file descriptor number, as `win_std_handle` takes it.
    const fn fd(self) -> i32 {
        match self {
            ConsoleStream::Stdout => 1,
            ConsoleStream::Stderr => 2,
        }
    }
}

/// The incomplete UTF-8 sequence each console stream's last write ended on,
/// completed by that stream's next write (a Buffer can be cut
/// mid-character). std and libuv keep the same. One entry a stream, never
/// shared: the head of a character written to stdout is not finished by
/// bytes written to stderr.
#[cfg(any(windows, test))]
struct ConsoleCarries([std::sync::Mutex<Vec<u8>>; 2]);

#[cfg(any(windows, test))]
impl ConsoleCarries {
    const fn new() -> Self {
        Self([
            std::sync::Mutex::new(Vec::new()),
            std::sync::Mutex::new(Vec::new()),
        ])
    }

    /// `stream`'s carried bytes, held for the length of one write.
    fn of(&self, stream: ConsoleStream) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.0[stream.slot()]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
}

/// One console write, worked out but not yet written.
#[cfg(any(windows, test))]
struct ConsolePending {
    /// The carried bytes followed by this write's: what goes out as bytes if
    /// the stream turns out not to be a console after all.
    pending: Vec<u8>,
    /// `pending` as the UTF-16 the console is handed. Empty when the whole of
    /// it is the start of one character.
    wide: Vec<u16>,
    /// The incomplete sequence `pending` ends on: the stream's next carry
    /// once `wide` has been written.
    rest: Vec<u8>,
}

/// Put a write after what its stream carried and decode the two together
/// (`console_utf16`).
#[cfg(any(windows, test))]
fn console_pending(carry: &[u8], bytes: &[u8]) -> ConsolePending {
    let mut pending = Vec::with_capacity(carry.len() + bytes.len());
    pending.extend_from_slice(carry);
    pending.extend_from_slice(bytes);
    let (wide, rest) = console_utf16(&pending);
    ConsolePending {
        pending,
        wide,
        rest,
    }
}

/// Decode for the console: valid UTF-8 as itself, an invalid sequence as
/// U+FFFD (as libuv's decoder writes it), and an incomplete sequence at the
/// very end returned apart, to be completed by the next write.
#[cfg(any(windows, test))]
fn console_utf16(mut input: &[u8]) -> (Vec<u16>, Vec<u8>) {
    let mut out = Vec::with_capacity(input.len());
    loop {
        match std::str::from_utf8(input) {
            Ok(s) => {
                out.extend(s.encode_utf16());
                return (out, Vec::new());
            }
            Err(e) => {
                let (valid, after) = input.split_at(e.valid_up_to());
                if let Ok(s) = std::str::from_utf8(valid) {
                    out.extend(s.encode_utf16());
                }
                match e.error_len() {
                    None => return (out, after.to_vec()),
                    Some(bad) => {
                        out.push(0xFFFD);
                        input = &after[bad..];
                    }
                }
            }
        }
    }
}

/// How much of `rest` one WriteConsoleW call takes: libuv's MAX_CONSOLE_CHAR,
/// 8192 UTF-16 units, backed off by one rather than splitting a surrogate pair.
#[cfg(any(windows, test))]
fn console_chunk_len(rest: &[u16]) -> usize {
    const MAX_CONSOLE_CHAR: usize = 8192;
    let n = rest.len().min(MAX_CONSOLE_CHAR);
    if n < rest.len() && (0xD800..0xDC00).contains(&rest[n - 1]) {
        n - 1
    } else {
        n
    }
}

#[cfg(windows)]
fn win_write_console(h: isize, wide: &[u16]) -> std::io::Result<()> {
    // ABI: the declared signature matches the Win32 WriteConsoleW ABI
    // (kernel32: HANDLE, const WCHAR* buffer, DWORD count, DWORD* out count,
    // LPVOID reserved that must be NULL). The declaration dereferences nothing.
    unsafe extern "system" {
        fn WriteConsoleW(
            h: isize,
            buf: *const u16,
            n: u32,
            written: *mut u32,
            reserved: *const core::ffi::c_void,
        ) -> i32;
    }
    let mut rest = wide;
    while !rest.is_empty() {
        let n = console_chunk_len(rest);
        let mut written: u32 = 0;
        // SAFETY: `rest` is a live slice and `n <= rest.len()` (at most 8192,
        // so it fits the DWORD), so WriteConsoleW reads only initialised u16s
        // inside it. `written` is a live stack u32 passed by `&mut` for the
        // out-write, read only after the return is checked. The reserved
        // argument is NULL, as the API requires. `h` is the process's stdout
        // or stderr handle, already checked to be neither NULL nor
        // INVALID_HANDLE_VALUE.
        let ok =
            unsafe { WriteConsoleW(h, rest.as_ptr(), n as u32, &mut written, std::ptr::null()) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        rest = &rest[(written as usize).min(rest.len())..];
    }
    Ok(())
}

#[cfg(test)]
mod stdout_write_tests {
    use super::{
        ConsoleCarries, ConsoleStream, console_chunk_len, console_pending, console_utf16,
        write_whole,
    };
    use std::io::Write;

    /// One console write against `carries`, as `win_console_write` does it
    /// when the console takes the units: what the console was handed, with
    /// the incomplete tail left as the stream's carry.
    fn console_write(carries: &ConsoleCarries, stream: ConsoleStream, bytes: &[u8]) -> String {
        let mut carry = carries.of(stream);
        let step = console_pending(&carry, bytes);
        *carry = step.rest;
        String::from_utf16(&step.wide).expect("the console is handed valid UTF-16")
    }

    /// A character cut across two writes to one stream is carried and comes
    /// out whole on the second, and the cut is that stream's alone: a write
    /// to the other stream in between neither completes it nor is disturbed
    /// by it. One carry for both printed U+FFFD twice here, or a character
    /// made of one stream's head and the other's tail.
    #[test]
    fn each_console_stream_carries_its_own_split_character() {
        let (out, err) = (ConsoleStream::Stdout, ConsoleStream::Stderr);
        assert_ne!(out.slot(), err.slot());
        assert_eq!((out.fd(), err.fd()), (1, 2));

        // U+20AC is E2 82 AC, U+00E9 is C3 A9.
        let carries = ConsoleCarries::new();
        assert_eq!(console_write(&carries, out, b"a\xE2\x82"), "a");
        assert_eq!(*carries.of(out), [0xE2, 0x82]);
        assert!(carries.of(err).is_empty());

        // stderr starts its own character while stdout's is still open.
        assert_eq!(console_write(&carries, err, b"b\xC3"), "b");
        assert_eq!(*carries.of(err), [0xC3]);
        assert_eq!(*carries.of(out), [0xE2, 0x82]);

        assert_eq!(console_write(&carries, out, b"\xACc"), "\u{20AC}c");
        assert!(carries.of(out).is_empty());
        assert_eq!(console_write(&carries, err, b"\xA9d"), "\u{E9}d");
        assert!(carries.of(err).is_empty());
    }

    /// A write that is nothing but the head of a character hands the console
    /// nothing and is carried whole, byte by byte if need be; `pending` is
    /// the carry and the write together, for the stream that turns out not
    /// to be a console.
    #[test]
    fn a_write_that_is_only_part_of_a_character_is_carried_whole() {
        let carries = ConsoleCarries::new();
        let err = ConsoleStream::Stderr;
        // U+1F600 is F0 9F 98 80.
        for byte in [0xF0u8, 0x9F, 0x98] {
            assert_eq!(console_write(&carries, err, &[byte]), "");
        }
        assert_eq!(*carries.of(err), [0xF0, 0x9F, 0x98]);
        let step = console_pending(&carries.of(err), &[0x80, b'!']);
        assert_eq!(step.pending, [0xF0, 0x9F, 0x98, 0x80, b'!']);
        assert_eq!(String::from_utf16(&step.wide).unwrap(), "\u{1F600}!");
        assert!(step.rest.is_empty());

        // A carried head the next write does not continue is U+FFFD, and the
        // write itself is kept.
        let carries = ConsoleCarries::new();
        assert_eq!(console_write(&carries, err, &[0xE2]), "");
        assert_eq!(console_write(&carries, err, b"x"), "\u{FFFD}x");
        assert!(carries.of(err).is_empty());
    }

    /// A sink that keeps every write it is handed, as its own entry.
    struct Calls(Vec<Vec<u8>>);
    impl Write for Calls {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.push(buf.to_vec());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // The mechanism behind the flicker, pinned: std's stdout is a LineWriter,
    // which sends a payload through its LAST newline straight away and the
    // tail on flush -- two writes for one JS write. write_whole is one.
    #[test]
    fn a_line_writer_splits_a_frame_at_its_last_newline_and_write_whole_does_not() {
        let frame: &[u8] = b"\x1b[?25l\x1b[Hrow one\r\nrow two\r\nthe tail\x1b[?25h";

        let mut split = Calls(Vec::new());
        {
            let mut line_writer = std::io::LineWriter::new(&mut split);
            line_writer
                .write_all(frame)
                .expect("line writer takes the frame");
            line_writer.flush().expect("line writer flushes");
        }
        assert_eq!(split.0.len(), 2, "std's stdout path: two OS writes");
        assert_eq!(split.0[0], b"\x1b[?25l\x1b[Hrow one\r\nrow two\r\n");
        assert_eq!(split.0[1], b"the tail\x1b[?25h");

        let mut whole = Calls(Vec::new());
        write_whole(&mut whole, frame).expect("write_whole takes the frame");
        assert_eq!(whole.0, vec![frame.to_vec()], "op_stdout_write's path: one");
    }

    /// What a scripted sink does on each write call, in order.
    enum Step {
        /// EAGAIN: a non-blocking pipe that is full.
        NotReady,
        /// EINTR: a signal landed mid-write.
        Interrupted,
        /// Takes at most this many bytes of what it is handed.
        Takes(usize),
        /// Fails for good.
        Fails(std::io::ErrorKind),
    }

    /// A sink that answers each write with the next [`Step`], and keeps
    /// what it took. Past the script it takes everything.
    struct Scripted {
        steps: std::collections::VecDeque<Step>,
        taken: Vec<u8>,
        calls: usize,
    }
    impl Scripted {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                steps: steps.into(),
                taken: Vec::new(),
                calls: 0,
            }
        }
    }
    impl Write for Scripted {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            let n = match self.steps.pop_front() {
                Some(Step::NotReady) => return Err(std::io::ErrorKind::WouldBlock.into()),
                Some(Step::Interrupted) => return Err(std::io::ErrorKind::Interrupted.into()),
                Some(Step::Fails(kind)) => return Err(kind.into()),
                Some(Step::Takes(n)) => n.min(buf.len()),
                None => buf.len(),
            };
            self.taken.extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // A full non-blocking pipe (EAGAIN) is waited out and the rest of the
    // payload written after what it took; write_all stopped at the first
    // EAGAIN with only the head of the payload out.
    #[test]
    fn a_sink_that_is_not_ready_is_waited_out_and_gets_the_whole_payload() {
        let payload: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
        let script = || {
            vec![
                Step::NotReady,
                Step::Takes(4096),
                Step::NotReady,
                Step::NotReady,
                Step::Interrupted,
                Step::Takes(1000),
            ]
        };

        let mut old = Scripted::new(script());
        let lost = old.write_all(&payload);
        assert_eq!(
            lost.map_err(|e| e.kind()),
            Err(std::io::ErrorKind::WouldBlock),
            "write_all gives up at the first EAGAIN"
        );
        assert!(old.taken.is_empty());

        let mut sink = Scripted::new(script());
        write_whole(&mut sink, &payload).expect("waited out");
        assert!(sink.taken == payload, "every byte, in order, once");
        assert_eq!(sink.calls, 7, "six scripted answers, then the rest in one");

        // A sink that is ready takes the payload in ONE write -- the property
        // the flicker guard is about -- and a real failure is returned, not
        // retried.
        let mut ready = Scripted::new(Vec::new());
        write_whole(&mut ready, &payload).expect("ready sink");
        assert_eq!(ready.calls, 1);
        let mut broken = Scripted::new(vec![
            Step::Takes(10),
            Step::Fails(std::io::ErrorKind::PermissionDenied),
        ]);
        let failed = write_whole(&mut broken, &payload).map_err(|e| e.kind());
        assert_eq!(failed, Err(std::io::ErrorKind::PermissionDenied));
        assert_eq!(broken.calls, 2);
    }

    #[test]
    fn console_text_is_utf16_with_bad_bytes_replaced_and_a_cut_character_carried() {
        let text = "h\u{e9}llo \u{2014} \u{2713} \u{4e2d}\u{6587} \u{1f600}";
        let (wide, rest) = console_utf16(text.as_bytes());
        assert_eq!(String::from_utf16(&wide).expect("valid utf-16"), text);
        assert!(rest.is_empty());

        // A byte that can start no character: U+FFFD, and decoding goes on.
        let (wide, rest) = console_utf16(b"a\xffb");
        assert_eq!(
            String::from_utf16(&wide).expect("valid utf-16"),
            "a\u{fffd}b"
        );
        assert!(rest.is_empty());

        // A character cut at the end is held back and completes next write.
        let euro = "\u{20ac}".as_bytes();
        let (wide, rest) = console_utf16(&[b'x', euro[0], euro[1]]);
        assert_eq!(String::from_utf16(&wide).expect("valid utf-16"), "x");
        assert_eq!(rest, &euro[..2]);
        let mut next = rest;
        next.extend_from_slice(&[euro[2], b'!']);
        let (wide, rest) = console_utf16(&next);
        assert_eq!(
            String::from_utf16(&wide).expect("valid utf-16"),
            "\u{20ac}!"
        );
        assert!(rest.is_empty());
    }

    #[test]
    fn a_console_write_is_chunked_as_libuv_chunks_it_without_splitting_a_pair() {
        assert_eq!(console_chunk_len(&[u16::from(b'a'); 100]), 100);
        assert_eq!(console_chunk_len(&vec![u16::from(b'a'); 20_000]), 8192);
        // An astral character straddling the 8192 boundary moves whole to the
        // next call rather than leaving a lone high surrogate on this one.
        let mut edge = vec![u16::from(b'a'); 8191];
        edge.extend("\u{1f600}".encode_utf16());
        edge.push(u16::from(b'z'));
        assert_eq!(console_chunk_len(&edge), 8191);
    }
}

/// `__oam.node.stderrWrite(chunk)`: `undefined`, or the error the write
/// failed with (see [`stdio_write_failed`]). std's stderr is unbuffered, so
/// nothing is held back between calls. A Windows console is written as
/// stdout's is ([`win_console_write`]): UTF-16, a byte that is not UTF-8 as
/// U+FFFD. One failure this path cannot see: on unix std's stderr reports a
/// write to an fd not open for writing (EBADF) as done (`handle_ebadf`),
/// where node v22.23.2 on Linux raises EBADF for a stderr opened read-only.
fn op_stderr_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(bytes) = arg_bytes(scope, &args, 0) {
        use std::io::Write;
        // In a worker started with { stderr: true }, output -- its warnings
        // included -- belongs to the parent's worker.stderr stream (#370).
        if let Some(ctx) = scope.get_slot::<oam_core::worker::WorkerContext>()
            && ctx.pipe_stderr
        {
            let _ = ctx
                .outbox
                .send(oam_core::worker::WorkerEvent::Stderr(bytes));
            return;
        }
        // A stderr the program closed is EBADF, as for stdout: std's stderr
        // would report the write to a closed descriptor as done.
        if let Some(e) = oam_core::closed_stdio_error(2) {
            stdio_write_failed(scope, &mut rv, &e);
            return;
        }
        let stderr = std::io::stderr();
        let mut lock = stderr.lock();
        #[cfg(windows)]
        let console = win_console_write(ConsoleStream::Stderr, &bytes);
        #[cfg(not(windows))]
        let console: Option<std::io::Result<()>> = None;
        let written = match console {
            Some(done) => done,
            None => write_whole(&mut lock, &bytes).and_then(|()| lock.flush()),
        };
        if let Err(e) = written {
            stdio_write_failed(scope, &mut rv, &e);
        }
    }
}

fn op_is_tty(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    use oam_core::stdin::{HandleType, guess_handle};
    let fd = args.get(0).int32_value(scope).unwrap_or(-1);
    // node's isatty is uv_guess_handle(fd) == UV_TTY, for stdio and for ANY
    // other descriptor: a terminal the program opened itself (`/dev/tty`,
    // `\\.\CONOUT$`) is one too, where every descriptor above 2 used to
    // answer false. guess_handle, not std's IsTerminal: on Windows that also
    // takes an msys/cygwin pty pipe for a terminal, which libuv does not, so
    // under Git Bash's mintty stdout is not a TTY in node (#391).
    let is_tty = match fd {
        0 => guess_handle(&std::io::stdin()) == HandleType::Tty,
        1 => guess_handle(&std::io::stdout()) == HandleType::Tty,
        2 => guess_handle(&std::io::stderr()) == HandleType::Tty,
        fd if fd > 2 => {
            let files = core_runtime!(scope).sync_files();
            oam_core::registered_file(&files, fd as u64)
                .is_some_and(|file| guess_handle(&*file) == HandleType::Tty)
        }
        _ => false,
    };
    rv.set_bool(is_tty);
}

/// `__oam.node.ttyInit(fd) -> 0 | negative libuv errno`: libuv's
/// `uv_tty_init` verdict on `fd`, which is what node's `tty.ReadStream` and
/// `tty.WriteStream` constructors ask before anything else and turn into
/// `ERR_TTY_INIT_FAILED` (#391). The handle is never kept: the JS stream does
/// its I/O through the stdio ops (0-2) or the descriptor table (above 2).
fn op_tty_init(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = args.get(0).int32_value(scope).unwrap_or(-1);
    let file = if fd < 0 {
        None
    } else {
        let files = core_runtime!(scope).sync_files();
        oam_core::registered_file(&files, fd as u64)
    };
    rv.set_int32(tty_init_verdict(file.as_deref()));
}

/// `uv_tty_init` (src/win/tty.c): a descriptor with no OS handle is EBADF;
/// any other handle is asked what libuv asks it ([`probe_console`]) and
/// refused with the first failing call's error. Measured under node v22.22.2:
/// an unopened descriptor, a disk file, NUL, a pipe and an msys/cygwin pty
/// pipe all answer EBADF (#391) -- the pipe even though std's IsTerminal
/// takes it -- and a console opened by name is EPERM when its access does
/// not let libuv use it: write-only, or a screen buffer opened without
/// write access, which `isatty` still calls a terminal (#381).
#[cfg(windows)]
fn tty_init_verdict(file: Option<&std::fs::File>) -> i32 {
    use std::os::windows::io::AsRawHandle;
    match file {
        Some(file) => tty_init_errno(probe_console(
            file.as_raw_handle() as isize,
            ConsoleAsk::TtyInit,
        )),
        None => -4083,
    }
}

/// `uv_tty_init` (src/unix/tty.c) refuses with EINVAL whatever
/// `uv_guess_handle` calls UV_FILE or UV_UNKNOWN_HANDLE -- a regular file, a
/// character device that is not a terminal, and a descriptor that is not open
/// (its fstat fails) -- and takes a terminal, a pipe or a socket. node's
/// test-ttywrap-invalid-fd pins the EINVAL for an unopened descriptor.
#[cfg(unix)]
fn tty_init_verdict(file: Option<&std::fs::File>) -> i32 {
    use oam_core::stdin::{HandleType, guess_handle};
    match file.map(guess_handle) {
        Some(HandleType::Tty | HandleType::Pipe) => 0,
        _ => -libc::EINVAL,
    }
}

// ============================================================ tty raw-mode
// process.stdin.setRawMode + stdout/stderr columns/rows. Windows uses inline
// console FFI (matches os_release/mem_status style); Unix uses libc termios +
// TIOCGWINSZ (cfg(unix) dep). Exactly one platform impl compiles per target;
// the unix one is first compiled by the release legs (macOS, Linux), the
// Windows one by a local build.

#[cfg(windows)]
static WIN_STDIN_ORIG_MODE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(u32::MAX);

/// Serialises the Windows switch, as UNIX_STDIN_ORIG_TERMIOS's lock does on
/// unix. A second setRawMode -- a Worker's, or the exit hook's -- must not
/// read the console mode or the saved slot in the middle of another switch,
/// least of all in the cancel's settle wait between the two: it would save a
/// raw mode as the "original", or flip before the first switch's Enter has
/// landed. The stdin reader's settle path never takes it, so holding it
/// across that wait cannot deadlock.
#[cfg(windows)]
static WIN_CONSOLE_SWITCH: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(unix)]
static UNIX_STDIN_ORIG_TERMIOS: std::sync::Mutex<Option<libc::termios>> =
    std::sync::Mutex::new(None);

/// Whether the cooked-mode restore has been armed for this process.
static TTY_RESTORE_HOOKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Arm the cooked-mode restore for the exits JS never sees.
///
/// `process.on('exit')` in node_compat covers the graceful path, but oam has
/// in-process exits that never emit it: the stdout/stderr EPIPE bails
/// (`op_stdout_write` / `op_stderr_write`), the near-heap-limit OOM banner,
/// `main`'s fatal sub-code returns, and the OS default for a signal that no
/// JS listener is watching (`oam_core::signal::serve_default_action`). Every
/// one of those drains oam_core's exit hooks, so a single registration covers
/// the lot -- and a terminal left raw is the one failure mode a shell never
/// recovers from by itself.
///
/// Registered AT MOST ONCE. Hooks are drained, never deduplicated, so arming
/// per enable would grow the list without bound under a TUI that toggles raw
/// mode thousands of times.
fn arm_tty_restore_hook(fd: i32) {
    use std::sync::atomic::Ordering;
    if TTY_RESTORE_HOOKED.swap(true, Ordering::SeqCst) {
        return;
    }
    oam_core::register_process_state_hook(move || {
        // A no-op when the program already restored: a successful disable
        // clears the saved mode, and both impls treat "nothing saved" as
        // "already cooked". The exit-path reset, not the switch: see
        // tty_reset_mode.
        tty_reset_mode(fd);
    });
}

/// The last OS error in the shape node reports for a failed tty switch: the
/// negative libuv number, which is what `uv_tty_set_mode` returns and what
/// node's `ErrnoException(err, 'setRawMode')` names. Call it IMMEDIATELY
/// after the failing syscall, before anything else can move `errno` /
/// `GetLastError`.
fn last_os_tty_errno() -> i32 {
    let err = std::io::Error::last_os_error();
    let code = oam_core::node_error_code(&err);
    // libuv's UV_UNKNOWN, which is also what node reports for an errno it
    // cannot name.
    oam_core::node_errno(code, &err).unwrap_or(-4094)
}

#[cfg(windows)]
fn win_std_handle(fd: i32) -> isize {
    // ABI: the declared signature matches the Win32 GetStdHandle ABI
    // (kernel32: one DWORD in, a HANDLE-sized isize out). The declaration
    // dereferences nothing, so the only obligation is the signature itself,
    // which is fixed by the platform.
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
    }
    // (DWORD)-10 / -11 / -12 = STD_INPUT / STD_OUTPUT / STD_ERROR handle.
    let id: u32 = match fd {
        0 => 0xFFFF_FFF6,
        1 => 0xFFFF_FFF5,
        _ => 0xFFFF_FFF4,
    };
    // SAFETY: GetStdHandle takes a plain DWORD by value and returns a handle;
    // `id` is one of the three documented STD_*_HANDLE constants and no
    // pointers are involved, so the call cannot violate memory safety.
    unsafe { GetStdHandle(id) }
}

#[cfg(windows)]
const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
#[cfg(windows)]
const ENABLE_LINE_INPUT: u32 = 0x0002;
#[cfg(windows)]
const ENABLE_ECHO_INPUT: u32 = 0x0004;
#[cfg(windows)]
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

/// What a setRawMode call does to the console.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsoleSwitch {
    /// Nothing: no SetConsoleMode and -- what matters -- no cancel of a
    /// read in flight, which would drop its type-ahead for nothing.
    Keep,
    /// Set `target`; `echo` is what the synthetic Enter writes when it lands
    /// on the read blocked under the OLD mode.
    Set {
        target: u32,
        echo: oam_core::stdin::EnterEcho,
    },
}

/// The decision behind the Windows `tty_set_raw_mode`, as a pure function of
/// the mode the console is in now, the direction, and `saved` -- the mode
/// the first setRawMode(true) stashed, None when raw was never enabled.
///
/// Two early returns mirror libuv's `uv_tty_set_mode` (src/win/tty.c,
/// v1.51.0): `if ((int)mode == tty->tty.rd.mode.mode) return 0;` -- asking
/// for the mode the tty is already in is a no-op, and NORMAL when raw was
/// never enabled is that no-op too, because `uv_tty_init` starts the mode at
/// 0, UV_TTY_MODE_NORMAL. libuv keys it off the mode it last set; here the
/// console's current mode and the saved-original slot carry the same
/// information. Synthesising a cooked mode from the current one instead
/// (what this used to do) is not harmless: on a console that starts with
/// VT input on, a stray setRawMode(false) flipped it to a different mode and
/// cancelled the read in flight.
#[cfg(windows)]
fn plan_console_switch(mode: u32, enable: bool, saved: Option<u32>) -> ConsoleSwitch {
    let target = if enable {
        // Clearing PROCESSED_INPUT means Ctrl-C is NOT turned into a
        // CTRL_C_EVENT: it arrives as a 0x03 data byte and the console ctrl
        // handler (owned by the signals-in item) never fires -- this is
        // Node's documented raw-mode behavior and the coordination point.
        (mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
            | ENABLE_VIRTUAL_TERMINAL_INPUT
    } else {
        match saved {
            Some(orig) => orig,
            None => return ConsoleSwitch::Keep,
        }
    };
    if target == mode {
        return ConsoleSwitch::Keep;
    }
    // What the Enter writes is the read's own, pre-flip mode's call: on
    // conhost's rewritten cooked read, a line read writes a newline whether
    // or not it echoes the typed characters -- CRLF with PROCESSED_INPUT, a
    // bare CR without -- and a raw read writes nothing (readDataCooked.cpp;
    // measured on conhost 10.0.26100.1). The pre-rewrite code wrote nothing
    // for a line read without ECHO; see EnterEcho.
    let echo = if (mode & ENABLE_LINE_INPUT) == 0 {
        oam_core::stdin::EnterEcho::Nothing
    } else if (mode & ENABLE_PROCESSED_INPUT) != 0 {
        oam_core::stdin::EnterEcho::Newline
    } else {
        oam_core::stdin::EnterEcho::CarriageReturn
    };
    ConsoleSwitch::Set { target, echo }
}

/// The saved-original slot after a `setRawMode(true)` that found the console
/// in `mode`: `slot` is what it held (`u32::MAX` for nothing), `landed`
/// whether the call left the console raw. The first enable to land saves the
/// mode it found; a later one keeps that; and one whose SetConsoleMode failed
/// saves nothing, as the unix twin saves its termios only "once the switch
/// actually landed". The mode used to be saved before the switch was tried,
/// so a refused enable (a console that rejects
/// ENABLE_VIRTUAL_TERMINAL_INPUT) left a snapshot behind with raw mode never
/// entered: a later setRawMode(false) then had a mode to "restore", and a
/// later enable that did land kept the stale snapshot instead of the mode it
/// found.
#[cfg(any(windows, test))]
fn saved_mode_after_enable(slot: u32, mode: u32, landed: bool) -> u32 {
    if landed && slot == u32::MAX {
        mode
    } else {
        slot
    }
}

#[cfg(test)]
mod saved_mode_tests {
    use super::saved_mode_after_enable;

    const NOTHING: u32 = u32::MAX;

    #[test]
    fn only_an_enable_that_landed_saves_the_mode_it_found() {
        // The first enable to land saves the mode it found.
        assert_eq!(saved_mode_after_enable(NOTHING, 0x1f7, true), 0x1f7);
        // A refused one saves nothing, so the next to land saves the mode
        // the console is in THEN, not the refused call's.
        let after_refusal = saved_mode_after_enable(NOTHING, 0x1f7, false);
        assert_eq!(after_refusal, NOTHING);
        assert_eq!(saved_mode_after_enable(after_refusal, 0x0f7, true), 0x0f7);
        // Raw already: the first snapshot stays, whatever this call found.
        assert_eq!(saved_mode_after_enable(0x1f7, 0x2f0, true), 0x1f7);
        assert_eq!(saved_mode_after_enable(0x1f7, 0x2f0, false), 0x1f7);
    }
}

/// A console-mode switch in libuv's order: hold the stdin reader, cancel the
/// read in flight while the mode it was issued under is still in force, flip,
/// release. Generic over the steps so the order is unit-tested: it is what the
/// cursor restore depends on, and without a console nothing else could see it
/// change. The hold is released on the error path too.
#[cfg_attr(not(windows), allow(dead_code))]
fn switch_in_libuv_order<G, E>(
    hold: impl FnOnce() -> G,
    cancel: impl FnOnce(),
    flip: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    let held = hold();
    cancel();
    let flipped = flip();
    drop(held);
    flipped
}

#[cfg(test)]
mod switch_order_tests {
    use super::switch_in_libuv_order;
    use std::cell::RefCell;

    struct Released<'a>(&'a RefCell<Vec<&'static str>>);

    impl Drop for Released<'_> {
        fn drop(&mut self) {
            self.0.borrow_mut().push("release");
        }
    }

    fn run(log: &RefCell<Vec<&'static str>>, flip: Result<(), i32>) -> Result<(), i32> {
        switch_in_libuv_order(
            || {
                log.borrow_mut().push("hold");
                Released(log)
            },
            || log.borrow_mut().push("cancel"),
            || {
                log.borrow_mut().push("flip");
                flip
            },
        )
    }

    #[test]
    fn the_read_is_cancelled_before_the_flip_and_released_after_it() {
        let log = RefCell::new(Vec::new());
        assert_eq!(run(&log, Ok(())), Ok(()));
        assert_eq!(*log.borrow(), ["hold", "cancel", "flip", "release"]);
    }

    #[test]
    fn a_failed_flip_still_releases_the_hold_and_reports_the_error() {
        let log = RefCell::new(Vec::new());
        assert_eq!(run(&log, Err(-4071)), Err(-4071));
        assert_eq!(*log.borrow(), ["hold", "cancel", "flip", "release"]);
    }
}

#[cfg(windows)]
fn tty_set_raw_mode(fd: i32, enable: bool) -> i32 {
    use std::sync::atomic::Ordering;
    // ABI: the signatures match the Win32 console ABI (GetConsoleMode:
    // HANDLE + out DWORD*; SetConsoleMode: HANDLE + by-value DWORD). Pointer
    // validity for the actual calls is established at the call site below,
    // not here.
    unsafe extern "system" {
        fn GetConsoleMode(h: isize, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: isize, mode: u32) -> i32;
    }
    let h = win_std_handle(fd);
    if h == 0 || h == -1 {
        // libuv's Windows EBADF: no console handle behind this descriptor.
        return -4083;
    }
    let _switch = WIN_CONSOLE_SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let mut mode: u32 = 0;
    // SAFETY: `h` is a console handle from win_std_handle, already rejected
    // above if 0/-1. `mode` is a live stack u32 passed by `&mut`, valid for
    // GetConsoleMode's out-write, and is only read after the return is checked
    // non-zero. SetConsoleMode takes the handle plus a by-value DWORD. The
    // hold and cancel between the two calls are safe code.
    unsafe {
        if GetConsoleMode(h, &mut mode) == 0 {
            return last_os_tty_errno();
        }
        let saved = if enable {
            None
        } else {
            let orig = WIN_STDIN_ORIG_MODE.swap(u32::MAX, Ordering::SeqCst);
            (orig != u32::MAX).then_some(orig)
        };
        // The pre-raw mode, saved once so setRawMode(false)/exit restores it
        // -- and only for an enable that left the console raw (see
        // `saved_mode_after_enable`). WIN_CONSOLE_SWITCH is held, so the
        // load and the store are one step.
        let remember = |landed: bool| {
            let slot = WIN_STDIN_ORIG_MODE.load(Ordering::SeqCst);
            WIN_STDIN_ORIG_MODE.store(
                saved_mode_after_enable(slot, mode, landed),
                Ordering::SeqCst,
            );
        };
        let (target, echo) = match plan_console_switch(mode, enable, saved) {
            ConsoleSwitch::Keep => {
                // An enable with nothing to change found the console in the
                // raw mode already: that mode is what a disable goes back to.
                if enable {
                    remember(true);
                }
                return 0;
            }
            ConsoleSwitch::Set { target, echo } => (target, echo),
        };
        // Cancel the stdin read in flight BEFORE the flip, in libuv's order
        // (see below); the hold keeps the read it re-issues waiting for the
        // new mode.
        let flipped = switch_in_libuv_order(
            || (fd == 0).then(oam_core::stdin::hold_console_reads),
            || {
                if fd == 0 {
                    oam_core::stdin::cancel_pending_console_read(echo);
                }
            },
            || {
                if SetConsoleMode(h, target) == 0 {
                    Err(last_os_tty_errno())
                } else {
                    Ok(())
                }
            },
        );
        if let Err(errno) = flipped {
            // A failed restore keeps the saved mode, so a later attempt -- the
            // exit hook, say -- can still put the console back. It used to be
            // taken out of the slot first and lost with the error.
            // A refused enable saves nothing: the slot is left as it is.
            if let Some(orig) = saved {
                WIN_STDIN_ORIG_MODE.store(orig, Ordering::SeqCst);
            }
            return errno;
        }
        if enable {
            remember(true);
        }
    }
    // Why the cancel above exists: a stdin read that is ALREADY blocked keeps
    // the line buffering it was issued with -- a cooked (ENABLE_LINE_INPUT)
    // ReadConsoleW returns only on Enter no matter what SetConsoleMode does
    // after it. And one is nearly always blocked, because node's Readable
    // refills the moment a chunk is pushed -- so right after a readline answer
    // the next cooked read is pending, and a TUI that then goes raw saw
    // nothing the user typed until they pressed Enter. libuv cancels the
    // pending read from uv_tty_set_mode (uv__cancel_read_console: a synthetic
    // VK_RETURN, the returned line discarded, a fresh read queued under the
    // new mode); oam_core::stdin does the same.
    //
    // In libuv's order: cancel, THEN flip. libuv stops the read before its
    // SetConsoleMode and waits on its output lock for the cancelled read to
    // finish; the hold does that job here, parking the reader's next read
    // until the flip has landed so that it starts under the NEW mode. The
    // order is what the cursor restore depends on. Injected after the flip,
    // the Enter was handled under the new mode, and conhost 10.0.26100.1
    // answers a raw mode's Enter with a bare carriage return, not the echoed
    // newline libuv's last-row adjustment assumes -- so a prompt on the
    // buffer's last row came back with the cursor one row too high. Before
    // the flip, a read already blocked in ReadConsoleW handles the Enter under
    // its own mode.
    //
    // Both directions: a read issued RAW keeps raw semantics across the
    // switch back too, and would hand the next cooked prompt its first
    // keystroke immediately and un-echoed. What differs is what the Enter
    // writes, and the read's own mode -- the PRE-flip one, still in force
    // when the Enter lands -- decides it (EnterEcho): a line read writes a
    // newline, CRLF with PROCESSED_INPUT (which scrolls from the last row)
    // and a bare CR without; a raw read returns the injected `\r` as one
    // silent byte and leaves no cursor to put back.
    // Last, with the switch fully landed: the console is raw from here, so
    // this is the point past which an exit that never reaches JS would strand
    // it that way.
    if enable {
        arm_tty_restore_hook(fd);
    }
    0
}

#[cfg(all(test, windows))]
mod console_switch_tests {
    use super::{
        ConsoleSwitch, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_VIRTUAL_TERMINAL_INPUT, plan_console_switch,
    };
    use oam_core::stdin::EnterEcho;

    const ENABLE_WINDOW_INPUT: u32 = 0x0008;
    const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
    /// A console as a shell hands it over.
    const COOKED: u32 = ENABLE_PROCESSED_INPUT
        | ENABLE_LINE_INPUT
        | ENABLE_ECHO_INPUT
        | ENABLE_WINDOW_INPUT
        | ENABLE_EXTENDED_FLAGS;
    const RAW: u32 = (COOKED & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
        | ENABLE_VIRTUAL_TERMINAL_INPUT;

    #[test]
    fn enabling_from_cooked_flips_and_cancels_an_echoing_read() {
        assert_eq!(
            plan_console_switch(COOKED, true, None),
            ConsoleSwitch::Set {
                target: RAW,
                echo: EnterEcho::Newline
            }
        );
    }

    #[test]
    fn enabling_when_already_raw_is_a_noop_that_cancels_nothing() {
        assert_eq!(plan_console_switch(RAW, true, None), ConsoleSwitch::Keep);
    }

    #[test]
    fn disabling_without_a_prior_enable_is_a_noop_like_libuv() {
        // A console that starts with VT input on: synthesising a cooked mode
        // from it would have produced a DIFFERENT mode, flipped the console
        // and cancelled the read in flight. libuv returns early instead.
        let vt_console = COOKED | ENABLE_VIRTUAL_TERMINAL_INPUT;
        assert_eq!(
            plan_console_switch(vt_console, false, None),
            ConsoleSwitch::Keep
        );
        assert_eq!(
            plan_console_switch(COOKED, false, None),
            ConsoleSwitch::Keep
        );
    }

    #[test]
    fn disabling_restores_the_saved_mode_and_the_raw_read_echoed_nothing() {
        assert_eq!(
            plan_console_switch(RAW, false, Some(COOKED)),
            ConsoleSwitch::Set {
                target: COOKED,
                echo: EnterEcho::Nothing
            }
        );
    }

    #[test]
    fn disabling_when_the_saved_mode_is_already_in_force_is_a_noop() {
        assert_eq!(
            plan_console_switch(COOKED, false, Some(COOKED)),
            ConsoleSwitch::Keep
        );
    }

    #[test]
    fn a_line_read_writes_its_newline_whether_or_not_it_echoes() {
        // ECHO governs the typed characters only; conhost's rewritten cooked
        // read writes the Enter's newline for any LINE_INPUT read
        // (readDataCooked.cpp, and measured on 10.0.26100.1: mode 0x1f3
        // returned "x\r\n" and scrolled the last row).
        let silent_cooked = COOKED & !ENABLE_ECHO_INPUT;
        assert_eq!(
            plan_console_switch(silent_cooked, true, None),
            ConsoleSwitch::Set {
                target: RAW,
                echo: EnterEcho::Newline
            }
        );
    }

    #[test]
    fn a_line_read_without_processed_input_writes_a_bare_carriage_return() {
        // Measured: mode 0x1f6 returned "x\r" and scrolled nothing, so there
        // is a cursor to put back but no row to step up.
        let unprocessed = COOKED & !ENABLE_PROCESSED_INPUT;
        assert_eq!(
            plan_console_switch(unprocessed, true, None),
            ConsoleSwitch::Set {
                target: RAW,
                echo: EnterEcho::CarriageReturn
            }
        );
    }
}

#[cfg(windows)]
fn tty_win_size(fd: i32) -> Option<(i32, i32)> {
    let h = win_std_handle(fd);
    if h == 0 || h == -1 {
        return None;
    }
    console_win_size(h)
}

/// A descriptor oam's table holds: an OS handle the program opened (a
/// console by name, `\\.\CONOUT$`), not one of the std handles.
#[cfg(windows)]
fn file_win_size(file: &std::fs::File) -> Option<(i32, i32)> {
    use std::os::windows::io::AsRawHandle;
    console_win_size(file.as_raw_handle() as isize)
}

/// The visible window of the console screen buffer `h`, or `None` when `h`
/// is no console screen buffer (an input handle, a pipe, a file).
#[cfg(windows)]
fn console_win_size(h: isize) -> Option<(i32, i32)> {
    match probe_console(h, ConsoleAsk::WindowSize) {
        ConsoleProbe::Screen { cols, rows } if cols > 0 && rows > 0 => Some((cols, rows)),
        _ => None,
    }
}

/// What [`probe_console`] is asked for.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsoleAsk {
    /// The screen buffer's visible window, and nothing else.
    WindowSize,
    /// What libuv's `uv_tty_init` asks of the handle, in its order.
    TtyInit,
}

/// A console handle's answer to [`probe_console`].
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsoleProbe {
    /// GetNumberOfConsoleInputEvents answered (asked under `TtyInit` only):
    /// a console input buffer opened for reading. uv_tty_init stops there.
    ReadableInput,
    /// A screen buffer, with its visible window's size; under `TtyInit` its
    /// cursor info could be read too.
    Screen { cols: i32, rows: i32 },
    /// The Win32 error of the first call that failed.
    Failed(i32),
}

/// Ask the console behind `h`. One FFI site for the window size and for the
/// uv_tty_init question, which both start from GetConsoleScreenBufferInfo.
///
/// uv_tty_init (src/win/tty.c) takes a handle GetNumberOfConsoleInputEvents
/// answers -- console input with read access -- and asks anything else for
/// its screen buffer info and then its cursor info, returning the first
/// failure. Measured on Windows 11 26200 under ConPTY: GetConsoleCursorInfo
/// is ERROR_ACCESS_DENIED on a screen buffer opened without write access
/// (CONOUT$ `r`, `a+`), GetConsoleScreenBufferInfo ERROR_ACCESS_DENIED on one
/// opened without read access (`w`, `a`, CONIN$ `w` included) and
/// ERROR_INVALID_HANDLE on anything that is no console (NUL, a file, a pipe).
#[cfg(windows)]
fn probe_console(h: isize, ask: ConsoleAsk) -> ConsoleProbe {
    #[allow(dead_code)]
    #[repr(C)]
    struct Coord {
        x: i16,
        y: i16,
    }
    #[repr(C)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }
    #[allow(dead_code)]
    #[repr(C)]
    struct Csbi {
        size: Coord,
        cursor: Coord,
        attributes: u16,
        window: SmallRect,
        max_window: Coord,
    }
    #[allow(dead_code)]
    #[repr(C)]
    struct CursorInfo {
        size: u32,
        visible: i32,
    }
    let failed =
        || ConsoleProbe::Failed(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    // ABI: the signatures match the Win32 console ABI (HANDLE + out
    // DWORD* / CONSOLE_SCREEN_BUFFER_INFO* / CONSOLE_CURSOR_INFO*), and the
    // `#[repr(C)]` Csbi/Coord/SmallRect/CursorInfo layouts mirror the OS
    // structs so each out-write lands in the right fields.
    unsafe extern "system" {
        fn GetNumberOfConsoleInputEvents(h: isize, events: *mut u32) -> i32;
        fn GetConsoleScreenBufferInfo(h: isize, info: *mut Csbi) -> i32;
        fn GetConsoleCursorInfo(h: isize, info: *mut CursorInfo) -> i32;
    }
    // SAFETY: Csbi and CursorInfo are `#[repr(C)]` plain integer data, so an
    // all-zero bit pattern is a valid instance of each. Every out-parameter
    // is a live stack value passed by `&mut`, read only after its call's
    // return is checked non-zero. `h` is passed by value and only named to
    // the kernel: a std handle already checked for 0 / -1, or the live
    // handle of a file the caller holds. One that is no console fails the
    // calls and is never dereferenced. `failed` reads GetLastError straight
    // after the call that failed, before anything can move it.
    unsafe {
        if ask == ConsoleAsk::TtyInit {
            let mut events: u32 = 0;
            if GetNumberOfConsoleInputEvents(h, &mut events) != 0 {
                return ConsoleProbe::ReadableInput;
            }
        }
        let mut info: Csbi = std::mem::zeroed();
        if GetConsoleScreenBufferInfo(h, &mut info) == 0 {
            return failed();
        }
        if ask == ConsoleAsk::TtyInit {
            let mut cursor: CursorInfo = std::mem::zeroed();
            if GetConsoleCursorInfo(h, &mut cursor) == 0 {
                return failed();
            }
        }
        ConsoleProbe::Screen {
            cols: info.window.right as i32 - info.window.left as i32 + 1,
            rows: info.window.bottom as i32 - info.window.top as i32 + 1,
        }
    }
}

/// uv_tty_init's return for a probe's answer: 0 for a console it takes, the
/// failing call's error translated as libuv's uv_translate_sys_error does
/// otherwise (ERROR_ACCESS_DENIED is EPERM, ERROR_INVALID_HANDLE EBADF).
#[cfg(windows)]
fn tty_init_errno(probe: ConsoleProbe) -> i32 {
    match probe {
        ConsoleProbe::ReadableInput | ConsoleProbe::Screen { .. } => 0,
        ConsoleProbe::Failed(code) => {
            let err = std::io::Error::from_raw_os_error(code);
            // libuv's UV_UNKNOWN for an error it cannot name.
            oam_core::node_errno(oam_core::node_error_code(&err), &err).unwrap_or(-4094)
        }
    }
}

#[cfg(all(test, windows))]
mod tty_init_tests {
    use super::{ConsoleProbe, tty_init_errno};

    #[test]
    fn a_console_uv_tty_init_takes_is_zero() {
        assert_eq!(tty_init_errno(ConsoleProbe::ReadableInput), 0);
        assert_eq!(
            tty_init_errno(ConsoleProbe::Screen {
                cols: 120,
                rows: 40
            }),
            0
        );
        // A zero-sized window is still a console uv_tty_init takes; only the
        // size read refuses it.
        assert_eq!(tty_init_errno(ConsoleProbe::Screen { cols: 0, rows: 0 }), 0);
    }

    #[test]
    fn a_refusal_is_the_failing_calls_error_as_libuv_names_it() {
        // ERROR_ACCESS_DENIED: a console whose access libuv cannot use.
        assert_eq!(tty_init_errno(ConsoleProbe::Failed(5)), -4048);
        // ERROR_INVALID_HANDLE: no console at all.
        assert_eq!(tty_init_errno(ConsoleProbe::Failed(6)), -4083);
    }
}

/// The part of a termios that setRawMode(true) changes: the four flag words
/// and VMIN/VTIME. Pulled out so the raw recipe is a pure function a unit
/// test can drive without a `termios`, which has no safe constructor and a
/// per-platform field list.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TtyModeBits {
    iflag: libc::tcflag_t,
    oflag: libc::tcflag_t,
    cflag: libc::tcflag_t,
    lflag: libc::tcflag_t,
    vmin: libc::cc_t,
    vtime: libc::cc_t,
}

#[cfg(unix)]
impl TtyModeBits {
    fn of(term: &libc::termios) -> Self {
        Self {
            iflag: term.c_iflag,
            oflag: term.c_oflag,
            cflag: term.c_cflag,
            lflag: term.c_lflag,
            vmin: term.c_cc[libc::VMIN],
            vtime: term.c_cc[libc::VTIME],
        }
    }

    fn apply_to(self, term: &mut libc::termios) {
        term.c_iflag = self.iflag;
        term.c_oflag = self.oflag;
        term.c_cflag = self.cflag;
        term.c_lflag = self.lflag;
        term.c_cc[libc::VMIN] = self.vmin;
        term.c_cc[libc::VTIME] = self.vtime;
    }
}

/// Node's raw mode is NOT cfmakeraw. libuv's `uv_tty_set_mode`
/// (src/unix/tty.c, v1.51.0 -- the libuv node v22.22.2 ships; node's
/// `setRawMode(true)` asks for UV_TTY_MODE_RAW_VT, which that function
/// folds into UV_TTY_MODE_RAW: "There is only a single raw TTY mode on
/// UNIX") applies exactly this to the terminal's ORIGINAL termios, and
/// reserves cfmakeraw for UV_TTY_MODE_IO:
///
/// ```c
/// tmp.c_iflag &= ~(BRKINT | ICRNL | INPCK | ISTRIP | IXON);
/// tmp.c_oflag |= (ONLCR);
/// tmp.c_cflag |= (CS8);
/// tmp.c_lflag &= ~(ECHO | ICANON | IEXTEN | ISIG);
/// tmp.c_cc[VMIN] = 1;
/// tmp.c_cc[VTIME] = 0;
/// ```
///
/// The difference that shows: cfmakeraw also clears OPOST, and with output
/// processing off a bare "\n" only moves the cursor down. Every TUI that
/// writes one "\r" per frame and "\n" between rows -- the common shape --
/// stair-stepped under oam on macOS and Linux while node drew it straight.
/// Keeping OPOST as inherited and forcing ONLCR is what makes "\n" reach
/// the terminal as "\r\n" (a Linux pty receives "row1\nrow2" from a
/// cfmakeraw'd writer and "row1\r\nrow2" from this). With ISIG off, Ctrl-C
/// arrives as a 0x03 data byte (no SIGINT) -- the coordination point with
/// the signals-in item.
#[cfg(unix)]
fn raw_mode_bits(cooked: TtyModeBits) -> TtyModeBits {
    TtyModeBits {
        iflag: cooked.iflag
            & !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON),
        oflag: cooked.oflag | libc::ONLCR,
        cflag: cooked.cflag | libc::CS8,
        lflag: cooked.lflag & !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG),
        vmin: 1,
        vtime: 0,
    }
}

/// The exit-path restore on Windows: the ordinary switch back, which cannot
/// block the way a unix drain can.
#[cfg(windows)]
fn tty_reset_mode(fd: i32) {
    let _ = tty_set_raw_mode(fd, false);
}

#[cfg(unix)]
fn tty_set_raw_mode(fd: i32, enable: bool) -> i32 {
    tty_switch(fd, enable, false)
}

/// The exit-path restore: libuv's `uv_tty_reset_mode` and node's
/// `ResetStdio`, not `uv_tty_set_mode`. TCSANOW, where the switch drains with
/// TCSADRAIN -- a drain waits for the terminal to consume queued output, and
/// on an exit path, a signal death above all, a stalled reader (a hung
/// terminal, an ssh session with a full socket buffer) must not be able to
/// keep the process alive. SIGTTOU is blocked around it, as node does, so a
/// job moved to the background after going raw is not stopped by its own
/// restore on the way out. And it never waits for a switch in progress on
/// another thread: like `uv_tty_reset_mode`'s `UV_EBUSY`, a busy lock means
/// no restore, because that switch may be the stalled drain this exists to
/// get past.
#[cfg(unix)]
fn tty_reset_mode(fd: i32) {
    let _ = tty_switch(fd, false, true);
}

#[cfg(unix)]
fn tty_switch(fd: i32, enable: bool, at_exit: bool) -> i32 {
    // No pending-read cancel here, unlike the Windows impl above. A stdin
    // read blocked in canonical mode picks up the termios change on its own,
    // on both kernels, and the input already pending comes with it:
    //
    // - Linux: n_tty_set_termios, on an ICANON change, makes everything
    //   pending readable (commit_head moves to the read head) and wakes
    //   tty->read_wait, and n_tty_read re-evaluates icanon on every wakeup --
    //   so the blocked read returns what was pending, or else the very next
    //   byte typed (the second half verified on a 6.6 kernel: a read blocked
    //   under ICANON returned a single 'h', typed after the switch, with no
    //   Enter).
    // - XNU: ttioctl_locked (bsd/kern/tty.c), on an ICANON-off transition
    //   made by anything but TIOCSETAF, appends the raw queue to the
    //   canonical one and swaps the two, so all pending input sits in the
    //   queue a non-canonical read takes from, then calls ttwakeup -- which
    //   wakes TSA_HUP_OR_INPUT, the channel ttread sleeps on, and ttread's
    //   `goto loop` re-reads the lflag. TCSADRAIN, which this uses as libuv
    //   does, is TIOCSETAW, so the branch runs.
    //
    // On both kernels the wake at tcsetattr and the hand-over of pending
    // input are read off the source, not measured. Both measurements -- the
    // 6.6 probe and the pty case
    // (`raw_mode_delivers_a_keystroke_unechoed_and_keeps_output_processing`),
    // which runs on Linux and macOS -- send their keystroke after the switch,
    // which a reader woken at tcsetattr and one woken by the next byte both
    // satisfy. An earlier version of this comment read the XNU source as "does
    // not wake" and called the pre-switch bytes stranded; the transition branch
    // above says otherwise.
    //
    // Either way it is all libuv does on unix -- uv_tty_set_mode is a bare
    // tcsetattr -- so node and oam agree.
    //
    // The saved termios doubles as the mode: `Some` while raw, `None` while
    // cooked. That is what gives libuv's two properties, which this used to
    // lack -- `if (tty->mode == (int) mode) return 0;` (an unchanged mode does
    // no ioctl at all) and a fresh `tcgetattr` into `tty->orig_termios` on
    // every cooked->raw transition. Holding the FIRST-ever snapshot forever
    // meant a later restore reverted whatever the tty had become since -- a
    // child's `stty`, an inherited-stdio editor, another library's tcsetattr
    // -- instead of what this enable actually found.
    //
    // SAFETY: `termios` is POSIX plain-old-data, so `zeroed()` is a valid
    // initial value that tcgetattr overwrites; its return is checked before
    // `term` is read. `&mut term` / `&raw_term` / `&o` point at live stack
    // storage for the duration of each tc*attr call. `fd` is the
    // caller-supplied descriptor; a bad fd makes the syscalls fail cleanly
    // (non-zero return), never UB. The two `sigset_t`s on the exit path are
    // plain data, zeroed and then initialised by sigemptyset/sigaddset before
    // pthread_sigmask reads them through pointers to that live stack storage;
    // its old-set pointer on the restoring call is null, which it permits.
    unsafe {
        // tcsetattr, again for as long as a signal interrupts it, as libuv's
        // uv__tcsetattr does. A TCSADRAIN set waits for queued output to
        // drain, so a signal can land mid-wait; reporting that EINTR failed
        // setRawMode, and on disable left the tty raw until the exit hook.
        let set_attr = |how: libc::c_int, term: &libc::termios| loop {
            let rc = libc::tcsetattr(fd, how, term);
            if rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break rc;
            }
        };
        // Held across the whole switch, so the mode check and the mode change
        // cannot interleave. Poisoning is recovered rather than swallowed: a
        // dropped `PoisonError` here used to skip the SAVE while still
        // applying raw mode, after which every restore took the "nothing
        // saved" arm and reported success with the terminal still raw.
        let mut saved = if at_exit {
            match UNIX_STDIN_ORIG_TERMIOS.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                // A switch is in progress on another thread; see
                // tty_reset_mode.
                Err(std::sync::TryLockError::WouldBlock) => return -16, // EBUSY
            }
        } else {
            UNIX_STDIN_ORIG_TERMIOS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        if enable {
            if saved.is_some() {
                return 0; // already raw
            }
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut term) != 0 {
                return last_os_tty_errno();
            }
            let mut raw_term = term;
            raw_mode_bits(TtyModeBits::of(&term)).apply_to(&mut raw_term);
            // TCSADRAIN, as libuv: output already queued finishes under the
            // flags it was written for before the switch lands.
            if set_attr(libc::TCSADRAIN, &raw_term) != 0 {
                return last_os_tty_errno();
            }
            // Only once the switch actually landed: a failed enable leaves
            // the tty cooked, so there is nothing to restore and nothing to
            // remember.
            *saved = Some(term);
            drop(saved);
            arm_tty_restore_hook(fd);
            0
        } else {
            let Some(orig) = *saved else {
                return 0; // never enabled, or already restored
            };
            let rc = if at_exit {
                // See tty_reset_mode: no drain, and SIGTTOU held off.
                let mut block: libc::sigset_t = std::mem::zeroed();
                let mut prior: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut block);
                libc::sigaddset(&mut block, libc::SIGTTOU);
                libc::pthread_sigmask(libc::SIG_BLOCK, &block, &mut prior);
                let rc = set_attr(libc::TCSANOW, &orig);
                libc::pthread_sigmask(libc::SIG_SETMASK, &prior, std::ptr::null_mut());
                rc
            } else {
                set_attr(libc::TCSADRAIN, &orig)
            };
            if rc != 0 {
                // Keep the snapshot: the tty is still raw, so a later attempt
                // -- the exit hook, say -- must still be able to put it back.
                return last_os_tty_errno();
            }
            *saved = None;
            0
        }
    }
}

#[cfg(all(test, unix))]
mod raw_mode_tests {
    use super::{TtyModeBits, raw_mode_bits, tty_set_raw_mode};

    /// The op's contract is `uv_tty_set_mode`'s: 0, or the negative libuv
    /// errno the JS side turns into node's `ErrnoException` shape (code the
    /// errno name, syscall 'setRawMode'). It used to be a bare bool, and the JS
    /// side dropped the failure on the floor -- the program went on believing
    /// it had a raw terminal.
    ///
    /// A descriptor that was never opened makes `tcgetattr` fail `EBADF`,
    /// which libuv numbers `-EBADF` on POSIX. Nothing else in this binary
    /// touches a real tty, so the saved-mode slot is empty and the call
    /// reaches the syscall rather than the already-raw early return.
    #[test]
    fn a_failed_switch_reports_the_negative_libuv_errno() {
        assert_eq!(tty_set_raw_mode(i32::MAX, true), -libc::EBADF);
    }

    /// A cooked terminal as a shell hands it over: the POSIX defaults that
    /// bear on the recipe, plus a few flags cfmakeraw would have touched
    /// and libuv leaves alone.
    fn cooked() -> TtyModeBits {
        TtyModeBits {
            iflag: libc::BRKINT | libc::ICRNL | libc::IXON | libc::IMAXBEL,
            oflag: libc::OPOST | libc::ONLCR,
            cflag: libc::CS8 | libc::CREAD | libc::HUPCL,
            lflag: libc::ISIG
                | libc::ICANON
                | libc::ECHO
                | libc::ECHOE
                | libc::ECHOK
                | libc::IEXTEN,
            vmin: 4,
            vtime: 0,
        }
    }

    #[test]
    fn inherits_a_cleared_opost_and_only_ors_onlcr() {
        // `stty -opost` before the program ran: libuv inherits OPOST as it
        // finds it and only ORs ONLCR in; it never forces output processing
        // back on.
        let mut no_opost = cooked();
        no_opost.oflag &= !(libc::OPOST | libc::ONLCR);
        let raw = raw_mode_bits(no_opost);
        assert_eq!(
            raw.oflag & libc::OPOST,
            0,
            "OPOST stays as the caller left it"
        );
        assert_ne!(raw.oflag & libc::ONLCR, 0, "ONLCR is still ORed in");
    }

    #[test]
    fn keeps_output_processing_so_a_bare_newline_lands_at_column_0() {
        let raw = raw_mode_bits(cooked());
        assert_ne!(
            raw.oflag & libc::OPOST,
            0,
            "OPOST must survive raw mode (cfmakeraw cleared it)"
        );
        assert_ne!(
            raw.oflag & libc::ONLCR,
            0,
            "ONLCR turns a bare LF into CR LF"
        );
        // Forced on even when the terminal came without it.
        let mut without = cooked();
        without.oflag &= !libc::ONLCR;
        assert_ne!(raw_mode_bits(without).oflag & libc::ONLCR, 0);
    }

    #[test]
    fn is_libuv_uv_tty_mode_raw_not_cfmakeraw() {
        let raw = raw_mode_bits(cooked());
        assert_eq!(
            raw.iflag & (libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON),
            0
        );
        assert_eq!(
            raw.lflag & (libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG),
            0
        );
        assert_eq!(raw.cflag & libc::CSIZE, libc::CS8);
        assert_eq!((raw.vmin, raw.vtime), (1, 0), "one byte, no timer");
        // What cfmakeraw would also have cleared stays as the terminal had it.
        assert_ne!(raw.iflag & libc::IMAXBEL, 0);
        assert_eq!(
            raw.lflag & (libc::ECHOE | libc::ECHOK),
            libc::ECHOE | libc::ECHOK
        );
        assert_eq!(
            raw.cflag & (libc::CREAD | libc::HUPCL),
            libc::CREAD | libc::HUPCL
        );
    }
}

/// A descriptor oam's table holds. Its number is the table's (the lowest
/// free one when it was opened, or an inherited descriptor's), never the OS
/// descriptor, so the ioctl goes to the file's own.
#[cfg(unix)]
fn file_win_size(file: &std::fs::File) -> Option<(i32, i32)> {
    use std::os::fd::AsRawFd;
    tty_win_size(file.as_raw_fd())
}

#[cfg(unix)]
fn tty_win_size(fd: i32) -> Option<(i32, i32)> {
    // SAFETY: `winsize` is POSIX plain data, valid all-zero; `&mut ws` is live
    // stack storage the TIOCGWINSZ ioctl fills, and it is only read after the
    // ioctl return is checked zero. TIOCGWINSZ is the correct request constant
    // for a `winsize` out-argument.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) != 0 {
            return None;
        }
        if ws.ws_col == 0 {
            return None;
        }
        Some((ws.ws_col as i32, ws.ws_row as i32))
    }
}

fn op_tty_set_raw_mode(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = args.get(0).int32_value(scope).unwrap_or(0);
    let enable = args.get(1).boolean_value(scope);
    // Descriptor 0 only. The saved pre-raw state is ONE process-wide slot
    // (UNIX_STDIN_ORIG_TERMIOS / WIN_STDIN_ORIG_MODE) with one restore hook,
    // all of it stdin's: another descriptor would save its mode over stdin's
    // and a later disable would write that to the wrong terminal (and on
    // Windows win_std_handle answers any number above 1 with stderr). The JS
    // layer already refuses fd != 0 with ENOTSUP; the same answer here, so
    // the invariant does not rest on every caller remembering it. libuv's
    // UV_ENOTSUP: -4049 on Windows, -ENOTSUP elsewhere.
    if fd != 0 {
        #[cfg(windows)]
        let unsupported = -4049;
        #[cfg(unix)]
        let unsupported = -libc::ENOTSUP;
        rv.set_int32(unsupported);
        return;
    }
    // 0 on success, else the negative libuv errno -- `uv_tty_set_mode`'s own
    // contract, so the JS side can emit node's ErrnoException shape rather
    // than swallowing a bare `false`.
    let rc = tty_set_raw_mode(fd, enable);
    // node puts the terminal back from its own SIGINT/SIGTERM handler
    // (SignalExit -> ResetStdio, src/node.cc), installed at startup whether or
    // not JS listens. oam installed a native handler only for a JS listener,
    // so a raw program killed without one died at SIG_DFL with the terminal
    // still raw. On a successful enable, have both served for the rest of the
    // process: a delivery that no JS listener anywhere is watching drains the
    // exit hooks -- the termios restore among them -- and then dies by the
    // signal. Process-wide rather than on this run's CoreRuntime, so it
    // outlives the run, and a listener in another isolate still wins.
    // Windows is untouched: SIGTERM is never delivered there, and console
    // control events take the separate ctrl-handler path.
    #[cfg(unix)]
    if enable && rc == 0 {
        oam_core::signal::serve_default_action(libc::SIGINT);
        oam_core::signal::serve_default_action(libc::SIGTERM);
    }
    rv.set_int32(rc);
}

fn op_tty_get_win_size(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = args.get(0).int32_value(scope).unwrap_or(1);
    // Above 2 the number is a descriptor-table entry, not an OS descriptor:
    // the table numbers oam's own files itself (3 is the first file the
    // program opened, whatever the OS calls it), so asking the OS about the
    // bare number read the wrong terminal or none. node sizes the terminal the
    // program opened, so the table's file is asked (#391); a number the
    // table does not hold has no size, as node's getWindowSize fails EBADF.
    let size = if fd > 2 {
        let files = core_runtime!(scope).sync_files();
        oam_core::registered_file(&files, fd as u64).and_then(|file| file_win_size(&file))
    } else if fd >= 0 {
        tty_win_size(fd)
    } else {
        None
    };
    match size {
        Some((cols, rows)) => {
            let c = v8::Integer::new(scope, cols);
            let r = v8::Integer::new(scope, rows);
            let arr = v8::Array::new(scope, 2);
            arr.set_index(scope, 0, c.into());
            arr.set_index(scope, 1, r.into());
            rv.set(arr.into());
        }
        None => {
            rv.set(v8::null(scope).into());
        }
    }
}

/// `op_v8_is(value, kind) -> boolean`
///
/// V8's own answer to "what kind of value is this", for the `util.types`
/// predicates JS cannot decide honestly. `.constructor` and
/// `Symbol.toStringTag` are both forgeable -- node's util.types are V8 checks
/// precisely so a plain function wearing `AsyncFunction` as its constructor
/// does not pass as an async one -- and a prototype comparison would be
/// realm-bound. Unknown kinds answer false rather than throwing, so adding a
/// predicate JS-side cannot break an older binary.
fn op_v8_is(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let value = args.get(0);
    let Some(kind) = arg_string(scope, &args, 1) else {
        rv.set_bool(false);
        return;
    };
    let answer = match kind.as_str() {
        "asyncFunction" => value.is_async_function(),
        "generatorFunction" => value.is_generator_function(),
        "generatorObject" => value.is_generator_object(),
        "promise" => value.is_promise(),
        "proxy" => value.is_proxy(),
        "mapIterator" => value.is_map_iterator(),
        "setIterator" => value.is_set_iterator(),
        "moduleNamespaceObject" => value.is_module_namespace_object(),
        "external" => value.is_external(),
        "argumentsObject" => value.is_arguments_object(),
        "weakMap" => value.is_weak_map(),
        "weakSet" => value.is_weak_set(),
        "numberObject" => value.is_number_object(),
        "stringObject" => value.is_string_object(),
        "booleanObject" => value.is_boolean_object(),
        "bigIntObject" => value.is_big_int_object(),
        "symbolObject" => value.is_symbol_object(),
        _ => false,
    };
    rv.set_bool(answer);
}

/// `op_array_buffer_view_has_buffer(view) -> boolean`
///
/// V8's `ArrayBufferView::HasBuffer`: whether the view's backing ArrayBuffer
/// OBJECT has been materialized yet -- a distinction nothing in JS can read
/// without forcing it, which is why Node exposes it as
/// `internalBinding('util').arrayBufferViewHasBuffer` for
/// test-buffer-backing-arraybuffer.js to observe on-heap vs off-heap typed
/// array allocation.
///
/// This op reports whatever the LINKED V8 says and nothing else. That is not
/// the same answer Node gives: on node v22.22.2 (V8 12.4) a short typed array
/// still lives on the V8 heap with no buffer object (measured false at 0 and
/// 48 bytes, true at 96), while the V8 we link (15.x) has dropped on-heap
/// typed arrays entirely and answers true for every live view. The gap is
/// V8's, and faking the small-array case would be inventing a heap layout we
/// do not have.
///
/// Node CHECKs the argument (a fatal abort); here a non-view answers false,
/// matching `op_v8_is` -- a predicate that cannot decide says no rather than
/// killing the process.
fn op_array_buffer_view_has_buffer(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // `has_buffer` is a safe method on the v8 crate's ArrayBufferView: the
    // FFI call it wraps is inside that crate, so this adds no unsafe here.
    let answer =
        v8::Local::<v8::ArrayBufferView>::try_from(args.get(0)).is_ok_and(|view| view.has_buffer());
    rv.set_bool(answer);
}

/// `op_get_proxy_details(value, detailed) -> [target, handler] | target | undefined`
///
/// V8's `Proxy::GetTarget` / `GetHandler` -- the pair Node publishes as
/// `internalBinding('util').getProxyDetails`. Reading a proxy's two slots out
/// of band is the ONLY way to inspect one without running its traps: walking
/// the proxy itself makes `util.inspect` observable to the inspected program,
/// so a counting or logging handler fires just because something got
/// console.log'd. That is a side effect a formatter must not have, which is
/// why Node reaches for the native here instead of touching the proxy.
///
/// `detailed` selects Node's two shapes: true hands back `[target, handler]`,
/// false just the target (the arity rule -- one argument means detailed --
/// lives JS-side, where the argument count is visible).
///
/// A revoked proxy has neither slot: ES2015 has `Proxy.revoke` set
/// `[[ProxyTarget]]` and `[[ProxyHandler]]` to null, and every operation on it
/// throws. So it answers `null` / `[null, null]` rather than asking V8 for
/// handles it no longer holds -- that is the signal `util.inspect` turns into
/// `<Revoked Proxy>` instead of throwing out of a render.
///
/// A non-proxy answers `undefined`, matching Node and `op_v8_is`: a question
/// this cannot answer says so rather than aborting the process.
fn op_get_proxy_details(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // `try_from` is V8's own IsProxy check, and get_target/get_handler/
    // is_revoked are safe methods on the v8 crate's Proxy -- the FFI they wrap
    // lives inside that crate, so this op adds no unsafe here.
    let Ok(proxy) = v8::Local::<v8::Proxy>::try_from(args.get(0)) else {
        rv.set_undefined();
        return;
    };
    let detailed = args.get(1).boolean_value(scope);
    if proxy.is_revoked() {
        if !detailed {
            rv.set_null();
            return;
        }
        let null: v8::Local<v8::Value> = v8::null(scope).into();
        let details = v8::Array::new_with_elements(scope, &[null, null]);
        rv.set(details.into());
        return;
    }
    let target = proxy.get_target(scope);
    if !detailed {
        rv.set(target);
        return;
    }
    let handler = proxy.get_handler(scope);
    let details = v8::Array::new_with_elements(scope, &[target, handler]);
    rv.set(details.into());
}

/// POSIX identity ops. Every one is a real syscall on unix and a no-op that
/// reports "unsupported" on Windows, where the JS layer never installs the
/// corresponding `process.*` function in the first place (Node does not
/// define them there either).
///
/// `which`: 0=uid 1=gid 2=euid 3=egid.
fn op_posix_get_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let which = args.get(0).int32_value(scope).unwrap_or(0);
    #[cfg(unix)]
    {
        // These four take no arguments, touch no memory and cannot fail, so
        // there is nothing for a SAFETY comment to argue -- which is exactly
        // why they should not be an `unsafe` block at all. rustix exposes them
        // as plain safe functions returning a typed `Uid`/`Gid`; `as_raw` is
        // the same u32 the libc call produced.
        let id = match which {
            0 => rustix::process::getuid().as_raw(),
            1 => rustix::process::getgid().as_raw(),
            2 => rustix::process::geteuid().as_raw(),
            _ => rustix::process::getegid().as_raw(),
        };
        rv.set_double(f64::from(id));
    }
    #[cfg(not(unix))]
    {
        let _ = which;
        rv.set(v8::null(scope).into());
    }
}

/// Set a POSIX id. Returns null on success or the errno NAME on failure, so
/// JS can raise Node's `EPERM`-shaped error without a second op.
/// `which`: 0=uid 1=gid 2=euid 3=egid.
fn op_posix_set_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let which = args.get(0).int32_value(scope).unwrap_or(0);
    // uid_t is unsigned; a JS number arrives as f64 and must round-trip
    // without wrapping (-0 and values past 2^31-1 are explicitly exercised
    // by test-process-uid-gid).
    let raw = args.get(1).number_value(scope).unwrap_or(-1.0);
    #[cfg(unix)]
    {
        if !(0.0..=f64::from(u32::MAX)).contains(&raw) || raw.fract() != 0.0 {
            let msg = v8::String::new(scope, "EINVAL").expect("static errno string");
            rv.set(msg.into());
            return;
        }
        let id = raw as u32;
        // SAFETY: setuid/setgid/seteuid/setegid take a single by-value id and
        // return an int; no pointers are dereferenced. `id` was range-checked
        // above to fit u32. Failure is surfaced via errno, read immediately
        // after the call.
        let ok = unsafe {
            match which {
                0 => libc::setuid(id),
                1 => libc::setgid(id),
                2 => libc::seteuid(id),
                _ => libc::setegid(id),
            }
        } == 0;
        if ok {
            rv.set(v8::null(scope).into());
        } else {
            let name = errno_name(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
            let msg = v8::String::new(scope, name).expect("errno name is short");
            rv.set(msg.into());
        }
    }
    #[cfg(not(unix))]
    {
        let (_, _) = (which, raw);
        let msg = v8::String::new(scope, "ENOSYS").expect("static errno string");
        rv.set(msg.into());
    }
}

/// The supplementary group ids, as getgroups(2) reports them, or the errno
/// it failed with.
#[cfg(unix)]
fn supplementary_groups() -> Result<Vec<libc::gid_t>, i32> {
    let errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    // SAFETY: getgroups(0, NULL) is the documented "just return the count"
    // form -- a null list pointer is explicitly allowed when the size is 0,
    // so nothing is dereferenced. The return is checked for error below.
    let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if count < 0 {
        return Err(errno());
    }
    let mut buf = vec![0 as libc::gid_t; count as usize];
    // SAFETY: `buf` was allocated with exactly `count` gid_t elements, so
    // the pointer is valid for `count` writes -- the size passed and the
    // allocation agree. `count` is non-negative here (the error case
    // returned above). getgroups writes at most `count` entries.
    let got = unsafe { libc::getgroups(count, buf.as_mut_ptr()) };
    if got < 0 {
        return Err(errno());
    }
    buf.truncate(got as usize);
    Ok(buf)
}

/// process.getgroups()'s list from the supplementary one: node appends the
/// effective gid when getgroups(2) left it out (src/node_credentials.cc),
/// because POSIX leaves it open whether that call reports it. A process
/// started with no supplementary groups at all still belongs to one group.
#[cfg(unix)]
fn with_effective_gid(mut groups: Vec<libc::gid_t>, egid: libc::gid_t) -> Vec<libc::gid_t> {
    if !groups.contains(&egid) {
        groups.push(egid);
    }
    groups
}

#[cfg(all(test, unix))]
mod get_groups_tests {
    use super::with_effective_gid;

    #[test]
    fn the_effective_gid_is_in_the_list_once_and_last_when_it_was_missing() {
        // A process with no supplementary groups used to answer [].
        assert_eq!(with_effective_gid(Vec::new(), 5678), [5678]);
        assert_eq!(with_effective_gid(vec![4, 24], 1000), [4, 24, 1000]);
        assert_eq!(with_effective_gid(vec![4, 1000, 24], 1000), [4, 1000, 24]);
    }
}

/// `__oam.node.posixGetGroups()`: process.getgroups()'s array, or the errno
/// NAME getgroups(2) failed with, which JS throws as node does (a failure
/// used to answer null, and JS made that an empty list). null off unix.
fn op_posix_get_groups(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    #[cfg(unix)]
    {
        // The group set can grow between the call that sizes the buffer and
        // the one that fills it, which then fails EINVAL: sized again, once.
        let groups = match supplementary_groups() {
            Err(libc::EINVAL) => supplementary_groups(),
            other => other,
        };
        match groups {
            Ok(groups) => {
                let groups = with_effective_gid(groups, rustix::process::getegid().as_raw());
                let arr = v8::Array::new(scope, groups.len() as i32);
                for (i, gid) in groups.iter().enumerate() {
                    let n = v8::Number::new(scope, f64::from(*gid));
                    arr.set_index(scope, i as u32, n.into());
                }
                rv.set(arr.into());
            }
            Err(errno) => {
                let name = v8::String::new(scope, errno_name(errno)).expect("errno name is short");
                rv.set(name.into());
            }
        }
    }
    #[cfg(not(unix))]
    {
        rv.set(v8::null(scope).into());
    }
}

/// The gid a JS number names, as op_posix_set_id range-checks its id: an
/// integer from 0 to u32::MAX. An `unwrap_or(0.0) as gid_t` cast turned NaN
/// and negatives into gid 0 and saturated anything larger; JS validates the
/// ids first (validateCredentialType), and this is the backstop under it.
#[cfg(unix)]
fn gid_from_number(n: f64) -> Option<libc::gid_t> {
    ((0.0..=f64::from(u32::MAX)).contains(&n) && n.fract() == 0.0).then_some(n as libc::gid_t)
}

#[cfg(all(test, unix))]
mod gid_from_number_tests {
    use super::gid_from_number;

    #[test]
    fn only_an_integer_in_the_u32_range_is_a_gid() {
        assert_eq!(gid_from_number(0.0), Some(0));
        assert_eq!(gid_from_number(1000.0), Some(1000));
        assert_eq!(
            gid_from_number(f64::from(u32::MAX)),
            Some(u32::MAX as libc::gid_t)
        );
        assert_eq!(gid_from_number(f64::NAN), None);
        assert_eq!(gid_from_number(-1.0), None);
        assert_eq!(gid_from_number(1.5), None);
        assert_eq!(gid_from_number(f64::from(u32::MAX) + 1.0), None);
    }
}

/// Takes an array of numeric gids. Returns null on success or an errno name
/// (EINVAL for an element that is not a gid).
fn op_posix_set_groups(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    #[cfg(unix)]
    {
        let Ok(arr) = v8::Local::<v8::Array>::try_from(args.get(0)) else {
            let msg = v8::String::new(scope, "EINVAL").expect("static errno string");
            rv.set(msg.into());
            return;
        };
        let len = arr.length();
        let mut gids: Vec<libc::gid_t> = Vec::with_capacity(len as usize);
        for i in 0..len {
            // A throwing getter leaves its exception pending.
            let Some(v) = arr.get_index(scope, i) else {
                return;
            };
            let Some(gid) = v.number_value(scope).and_then(gid_from_number) else {
                let msg = v8::String::new(scope, "EINVAL").expect("static errno string");
                rv.set(msg.into());
                return;
            };
            gids.push(gid);
        }
        // SAFETY: `gids.as_ptr()` is valid for exactly `gids.len()` gid_t
        // reads, and that same length is passed as the count -- the array and
        // the size agree. setgroups only reads the array. Failure is surfaced
        // via errno, read immediately after.
        let ok = unsafe { libc::setgroups(gids.len() as _, gids.as_ptr()) } == 0;
        if ok {
            rv.set(v8::null(scope).into());
        } else {
            let name = errno_name(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
            let msg = v8::String::new(scope, name).expect("errno name is short");
            rv.set(msg.into());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = args;
        let msg = v8::String::new(scope, "ENOSYS").expect("static errno string");
        rv.set(msg.into());
    }
}

/// initgroups(user, extraGid). Returns null on success or an errno name.
fn op_posix_init_groups(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    #[cfg(unix)]
    {
        let Some(user) = arg_string(scope, &args, 0) else {
            let msg = v8::String::new(scope, "EINVAL").expect("static errno string");
            rv.set(msg.into());
            return;
        };
        let Some(gid) = args.get(1).number_value(scope).and_then(gid_from_number) else {
            let msg = v8::String::new(scope, "EINVAL").expect("static errno string");
            rv.set(msg.into());
            return;
        };
        let Ok(cuser) = std::ffi::CString::new(user) else {
            let msg = v8::String::new(scope, "EINVAL").expect("static errno string");
            rv.set(msg.into());
            return;
        };
        // `as _`, not a fixed cast: initgroups(3) takes c_int on macOS and
        // gid_t (u32) on Linux, so a concrete type breaks one of them.
        // SAFETY: `cuser` is a live CString (owned in this scope) whose
        // NUL-terminated pointer initgroups reads but does not retain; `gid`
        // is passed by value. Result is surfaced via errno, read below.
        let ok = unsafe { libc::initgroups(cuser.as_ptr(), gid as _) } == 0;
        if ok {
            rv.set(v8::null(scope).into());
        } else {
            let name = errno_name(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
            let msg = v8::String::new(scope, name).expect("errno name is short");
            rv.set(msg.into());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = args;
        let msg = v8::String::new(scope, "ENOSYS").expect("static errno string");
        rv.set(msg.into());
    }
}

/// Held across every getpwuid / getpwnam / getgrnam call and the copy out of
/// its result. Those return a pointer into storage libc keeps ONE of per
/// process, rewritten by the next call from any thread, and there is an
/// isolate thread per Worker: without this a second lookup could rewrite the
/// record while the first was still reading its name. These three are the
/// only passwd/group lookups in the workspace.
#[cfg(unix)]
static CREDENTIAL_LOOKUP: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// (name, gid, shell, home) copied out of a passwd entry.
#[cfg(unix)]
type PasswdRecord = (Option<String>, u32, Option<String>, Option<String>);

/// Credential lookup. `kind`: 0 = user NAME -> uid (getpwnam), 1 = group
/// NAME -> gid (getgrnam), 2 = uid -> user NAME (getpwuid, the reverse
/// direction initgroups(3) needs since it takes a name, not an id), 3 = uid
/// -> the passwd record `{ username, gid, shell, homedir }` for os.userInfo().
/// Returns null when there is no such entry, which JS turns into Node's
/// ERR_UNKNOWN_CREDENTIAL.
fn op_posix_lookup_id(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let kind = args.get(0).int32_value(scope).unwrap_or(0);
    #[cfg(unix)]
    {
        // uid -> name is the one direction whose input is numeric.
        if kind == 2 || kind == 3 {
            let uid = args.get(1).number_value(scope).unwrap_or(-1.0);
            if !(0.0..=f64::from(u32::MAX)).contains(&uid) || uid.fract() != 0.0 {
                rv.set(v8::null(scope).into());
                return;
            }
            let _lookup = CREDENTIAL_LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
            // getpwuid returns a pointer into static storage: copy the fields
            // out immediately, never retain the pointer.
            // SAFETY: getpwuid returns either NULL (checked) or a pointer into
            // libc static storage valid until the next getpw* call, and no
            // other thread can make that call while CREDENTIAL_LOOKUP is held
            // (`_lookup`, above, outlives this block); the name, shell and
            // home directory are NUL-terminated strings in that same storage
            // (the two optional ones NULL-checked), copied out immediately
            // via CStr, and no pointer is retained past this block. `uid`
            // was range-checked to fit uid_t above.
            let record: Option<PasswdRecord> = unsafe {
                let pw = libc::getpwuid(uid as libc::uid_t);
                if pw.is_null() {
                    None
                } else {
                    let name = std::ffi::CStr::from_ptr((*pw).pw_name)
                        .to_str()
                        .ok()
                        .map(str::to_string);
                    let shell = if (*pw).pw_shell.is_null() {
                        None
                    } else {
                        std::ffi::CStr::from_ptr((*pw).pw_shell)
                            .to_str()
                            .ok()
                            .map(str::to_string)
                    };
                    let dir = if (*pw).pw_dir.is_null() {
                        None
                    } else {
                        std::ffi::CStr::from_ptr((*pw).pw_dir)
                            .to_str()
                            .ok()
                            .map(str::to_string)
                    };
                    Some((name, (*pw).pw_gid, shell, dir))
                }
            };
            let Some((Some(name), gid, shell, dir)) = record else {
                rv.set(v8::null(scope).into());
                return;
            };
            if kind == 3 {
                // The whole passwd record, for os.userInfo() (libuv's
                // uv_os_get_passwd reads the same four fields).
                let json = serde_json::json!({
                    "username": name,
                    "gid": gid,
                    "shell": shell,
                    "homedir": dir,
                })
                .to_string();
                return_json(scope, &mut rv, &json);
                return;
            }
            match v8::String::new(scope, &name) {
                Some(s) => rv.set(s.into()),
                None => rv.set(v8::null(scope).into()),
            }
            return;
        }
        let Some(name) = arg_string(scope, &args, 1) else {
            rv.set(v8::null(scope).into());
            return;
        };
        let Ok(cname) = std::ffi::CString::new(name) else {
            rv.set(v8::null(scope).into());
            return;
        };
        let _lookup = CREDENTIAL_LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
        // Same static-storage rule as above.
        // SAFETY: `cname` is a live CString read (not retained) by getpwnam /
        // getgrnam. Each returns NULL (checked) or a pointer into libc static
        // storage that no other thread's lookup can rewrite while
        // CREDENTIAL_LOOKUP is held; only the id field is read out before the
        // block ends, so the pointer never outlives the call.
        let id: Option<u32> = unsafe {
            if kind == 0 {
                let pw = libc::getpwnam(cname.as_ptr());
                if pw.is_null() {
                    None
                } else {
                    Some((*pw).pw_uid)
                }
            } else {
                let gr = libc::getgrnam(cname.as_ptr());
                if gr.is_null() {
                    None
                } else {
                    Some((*gr).gr_gid)
                }
            }
        };
        match id {
            Some(v) => rv.set_double(f64::from(v)),
            None => rv.set(v8::null(scope).into()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = kind;
        rv.set(v8::null(scope).into());
    }
}

/// Apply a `process.env.TZ` write to the actual time zone. Node intercepts
/// TZ writes and re-reads the zone; without this, assigning TZ changed a
/// string in a JS object and nothing else, so every `Date` kept the zone the
/// process started in. Passing null clears TZ (back to the host zone).
///
/// A worker whose process.env is its own store (crate::worker::WorkerEnv
/// that is not `real`) changes nothing here: in node only the real
/// environment's store reaches the OS environment, so such a worker's TZ
/// write stays in its map, and its Redetect would read the unchanged TZ.
/// Without this check the write moved the process's TZ and libc zone under
/// the main thread, whose own V8 zone cache was never told.
fn op_set_timezone(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    if scope
        .get_slot::<crate::worker::WorkerEnv>()
        .is_some_and(|env| !env.real)
    {
        return;
    }
    let value = arg_string(scope, &args, 0);
    // The tzset/ICU refresh below is the whole point of the call -- the same
    // trade Node makes for process.env.TZ.
    set_process_env("TZ", value.as_deref().map(std::ffi::OsStr::new));
    // libc caches the parsed zone; tzset() re-reads TZ for anything going
    // through localtime(3). Declared here rather than used from the libc
    // crate, which does not export it on darwin.
    #[cfg(unix)]
    {
        // ABI: the declaration matches tzset(3)'s ABI -- no arguments, no
        // return. It is declared locally because the libc crate does not
        // export it on darwin.
        unsafe extern "C" {
            fn tzset();
        }
        // SAFETY: tzset takes no arguments and touches no caller memory; it
        // only re-reads the TZ environment variable (set just above) into
        // libc's internal zone state. Unsafe solely as an FFI call.
        unsafe { tzset() };
    }
    // V8 caches its own zone for Date: without this notification the change
    // is invisible to JS no matter what the environment says.
    scope.date_time_configuration_change_notification(v8::TimeZoneDetection::Redetect);
}

/// execve(2): replace the current process image. On success this NEVER
/// returns -- the process is gone, which is why nothing after it can run and
/// why 'exit' handlers must not fire. On failure it returns the errno name.
///
/// Args: (path, argv[], envp[] as "K=V"). Validation lives in JS so the
/// error shapes match Node exactly; by here everything is a clean string.
fn op_process_execve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let Some(path) = arg_string(scope, &args, 0) else {
            let msg = v8::String::new(scope, "EINVAL").expect("static errno string");
            rv.set(msg.into());
            return;
        };
        // Checked BEFORE anything is handed to execve: on success this call
        // never returns, so a permission consulted afterwards would never be
        // consulted at all. Replacing the image is a child-process operation
        // in node's model -- whatever runs next is outside this permission set
        // entirely.
        if let Err(denial) = get_permissions(scope).check_child(&path) {
            throw_permission_denied(scope, &denial);
            return;
        }
        let to_cstrings = |scope: &mut v8::PinScope<'_, '_>, idx: i32| -> Option<Vec<CString>> {
            let arr = v8::Local::<v8::Array>::try_from(args.get(idx)).ok()?;
            let mut out = Vec::with_capacity(arr.length() as usize);
            for i in 0..arr.length() {
                let v = arr.get_index(scope, i)?;
                let s = v.to_rust_string_lossy(scope);
                out.push(CString::new(s).ok()?);
            }
            Some(out)
        };
        let (Ok(cpath), Some(argv), Some(envp)) = (
            CString::new(path),
            to_cstrings(scope, 1),
            to_cstrings(scope, 2),
        ) else {
            let msg = v8::String::new(scope, "EINVAL").expect("static errno string");
            rv.set(msg.into());
            return;
        };
        // Flush before the image is replaced: anything still sitting in a
        // userspace buffer is lost the instant execve succeeds.
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();

        let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());
        let mut envp_ptrs: Vec<*const libc::c_char> = envp.iter().map(|c| c.as_ptr()).collect();
        envp_ptrs.push(std::ptr::null());

        // SAFETY: `cpath` is a live CString; `argv_ptrs` / `envp_ptrs` are live
        // NULL-terminated arrays of pointers into the `argv` / `envp` CStrings,
        // all owned in this scope and valid for the call. execve reads them and
        // does not retain them. On success it never returns (the image is
        // replaced); on failure it returns and errno is read immediately below.
        unsafe {
            libc::execve(cpath.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
        }
        // Only reachable when execve failed.
        let name = errno_name(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        let msg = v8::String::new(scope, name).expect("errno name is short");
        rv.set(msg.into());
    }
    #[cfg(not(unix))]
    {
        let _ = args;
        let msg = v8::String::new(scope, "ENOSYS").expect("static errno string");
        rv.set(msg.into());
    }
}

/// The name of a raw errno these ops failed with, from the one table every
/// other system error goes through (`oam_core::node_error_code`: the names
/// libuv gives the numbers). A private short list here used to answer "EIO"
/// for everything it left out -- a setuid refused EAGAIN (RLIMIT_NPROC), an
/// execve refused EMFILE -- which named a failure that had not happened.
/// Only a number libuv has no name for (0 included) still reads "EIO".
#[cfg(unix)]
fn errno_name(code: i32) -> &'static str {
    oam_core::node_error_code(&std::io::Error::from_raw_os_error(code))
}

#[cfg(all(test, unix))]
mod errno_name_tests {
    use super::errno_name;

    #[test]
    fn an_errno_keeps_its_own_name() {
        assert_eq!(errno_name(libc::EPERM), "EPERM");
        assert_eq!(errno_name(libc::ENOENT), "ENOENT");
        assert_eq!(errno_name(libc::ESRCH), "ESRCH");
        // Not on the old short list: each came back as EIO.
        assert_eq!(errno_name(libc::EAGAIN), "EAGAIN");
        assert_eq!(errno_name(libc::EMFILE), "EMFILE");
        assert_eq!(errno_name(libc::EFAULT), "EFAULT");
    }
}

/// `nowMs()` and `uptimeMs()`: milliseconds since the process's START
/// anchor, bound under both names.
fn op_now_ms(
    _scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let elapsed = START.get_or_init(Instant::now).elapsed();
    rv.set_double(elapsed.as_secs_f64() * 1000.0);
}

fn op_hrtime_nanos(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let elapsed = START.get_or_init(Instant::now).elapsed();
    let nanos = v8::BigInt::new_from_u64(scope, elapsed.as_nanos() as u64);
    rv.set(nanos.into());
}

/// `__oam.node.homedir()`: the current user's profile directory on
/// Windows, `undefined` elsewhere and when Windows cannot say.
///
/// libuv's uv_os_homedir reads one variable -- HOME on unix, USERPROFILE on
/// Windows -- and asks the account database only when it is unset. The JS
/// layer (the os module's `homedir`) reads the variable from process.env's
/// store, which is where a program's own `process.env.HOME = dir` lands and
/// what the env grant has already filtered (a name the grant hides reads as
/// unset), and on unix takes the passwd record through `posixLookupId`. This
/// op is the Windows account answer, for os.homedir() with USERPROFILE unset
/// and for os.userInfo().homedir: GetUserProfileDirectoryW on the process
/// token, as libuv asks it (src/win/util.c, uv__getpwuid_r), never the
/// environment.
///
/// This used to be std's `home_dir`, which answers with the USERPROFILE the
/// process was started with before asking GetUserProfileDirectoryW: a
/// USERPROFILE the program deleted from process.env, or one the env grant
/// hides, still came back through it. Before that it was
/// USERPROFILE-then-HOME on every platform, read from the launch environment
/// only.
fn op_homedir(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    #[cfg(windows)]
    {
        if let Some(home) = win_dirs::user_profile_directory()
            && let Some(value) = v8::String::new(scope, &home.to_string_lossy())
        {
            rv.set(value.into());
        }
    }
    #[cfg(not(windows))]
    {
        let _ = scope;
        rv.set_undefined();
    }
}

/// `__oam.node.windowsDirectory()`: the system's Windows directory as the OS
/// reports it (GetSystemWindowsDirectoryW, `C:\Windows`: the directory
/// `SystemRoot` names, shared by every user even under Remote Desktop
/// Services), `undefined` elsewhere and when Windows cannot say. Never read
/// from the environment.
///
/// node's Windows os.tmpdir() falls back to `SystemRoot` (then `windir`) +
/// `\temp`, and with both unset answers the literal `undefined\temp`. oam
/// gives the same when the program unset them; this op is the answer only
/// when the env grant hides them (the os module's `tmpdir`), where node,
/// having no env permission, would read the real values.
fn op_windows_directory(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    #[cfg(windows)]
    {
        if let Some(dir) = win_dirs::windows_directory()
            && let Some(value) = v8::String::new(scope, &dir.to_string_lossy())
        {
            rv.set(value.into());
        }
    }
    #[cfg(not(windows))]
    {
        let _ = scope;
        rv.set_undefined();
    }
}

/// The two directories Windows answers for an account and for the system,
/// from the OS rather than the environment: what libuv's uv_os_homedir falls
/// back to with USERPROFILE unset, and the Windows directory.
#[cfg(windows)]
mod win_dirs {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    /// TOKEN_READ (STANDARD_RIGHTS_READ | TOKEN_QUERY), the access libuv
    /// opens the process token with before asking for the profile directory.
    const TOKEN_READ: u32 = 0x0002_0008;

    // ABI: kernel32's GetCurrentProcess (pseudo-handle out), CloseHandle and
    // GetSystemWindowsDirectoryW (buffer + its length in u16 units in, the length
    // written or needed out), advapi32's OpenProcessToken (process handle,
    // access mask, HANDLE* out, BOOL out) and userenv's
    // GetUserProfileDirectoryW (token, buffer, DWORD* length in u16 units
    // in/out, BOOL out). HANDLE is pointer-sized: isize, as the other
    // declarations in this file take it.
    #[link(name = "advapi32")]
    #[link(name = "userenv")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn CloseHandle(handle: isize) -> i32;
        fn GetSystemWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
        fn OpenProcessToken(process: isize, access: u32, token: *mut isize) -> i32;
        fn GetUserProfileDirectoryW(token: isize, dir: *mut u16, size: *mut u32) -> i32;
    }

    /// The Windows directory (`C:\Windows`), or None if Windows cannot say.
    pub(super) fn windows_directory() -> Option<OsString> {
        let mut buf = vec![0u16; 261];
        loop {
            let capacity = u32::try_from(buf.len()).ok()?;
            // SAFETY: `buf` is a live, writable u16 buffer of exactly
            // `capacity` units; the call writes at most that many (the
            // terminator included) and reports the length it wrote, or the
            // length it needs when that is larger.
            let len = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), capacity) };
            let len = usize::try_from(len).ok()?;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                return Some(OsString::from_wide(&buf[..len]));
            }
            // Too small: `len` is the size needed, terminator included. A
            // length that would not grow the buffer is not one to retry on.
            if len == buf.len() {
                return None;
            }
            buf.resize(len, 0);
        }
    }

    /// The current user's profile directory as GetUserProfileDirectoryW
    /// reports it for the process token, or None if it cannot be determined.
    pub(super) fn user_profile_directory() -> Option<OsString> {
        let mut token: isize = 0;
        // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no
        // closing; `&mut token` is a valid out-pointer for the HANDLE the
        // call writes on success.
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_READ, &mut token) };
        if opened == 0 {
            return None;
        }
        let profile = profile_directory_of(token);
        // SAFETY: `token` is the handle OpenProcessToken opened above, owned
        // here and closed exactly once.
        unsafe { CloseHandle(token) };
        profile
    }

    /// GetUserProfileDirectoryW for an open `token`, growing the buffer to
    /// the length it asks for.
    fn profile_directory_of(token: isize) -> Option<OsString> {
        let mut buf = vec![0u16; 261];
        loop {
            let mut size = u32::try_from(buf.len()).ok()?;
            // SAFETY: `token` is an open token handle with TOKEN_QUERY
            // access; `buf` is a live, writable u16 buffer of `size` units
            // and `&mut size` a valid in/out length. The call writes at most
            // `size` units into `buf` (the path and its terminator), and on a
            // buffer too small only the length it needs into `size`.
            let ok = unsafe { GetUserProfileDirectoryW(token, buf.as_mut_ptr(), &mut size) };
            let size = usize::try_from(size).ok()?;
            if ok != 0 {
                // Up to the terminator: whether a successful call updates
                // `size` is not documented.
                let end = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
                return Some(OsString::from_wide(&buf[..end]));
            }
            if size <= buf.len() {
                return None;
            }
            buf.resize(size, 0);
        }
    }
}

fn op_hostname(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // The system's host name, as libuv's uv_os_gethostname answers node:
    // gethostname(2) on unix, the DNS host name on Windows (sysinfo asks
    // GetComputerNameExW). oam read COMPUTERNAME / HOSTNAME instead, which is
    // the upper-case NetBIOS name on Windows ("MYHOST" where node says
    // "myhost") and unset on macOS, where it answered "localhost". The
    // environment is only the fallback for a host that answers nothing.
    let host = sysinfo::System::host_name()
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "localhost".to_string());
    if let Some(value) = v8::String::new(scope, &host) {
        rv.set(value.into());
    }
}

fn op_username(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // os.userInfo().username on Windows (unix reads the passwd record). node
    // asks GetUserNameW, which no environment variable moves; the nearest
    // thing here without that call is USERNAME as the process was started
    // with it, so it is read from the launch environment, never from
    // process.env, and no env grant hides it (docs/node-divergences.md
    // entry 66). var_os, decoded lossily: `std::env::var` refuses a value
    // that is not valid Unicode, and the answer was "" then.
    let name = if cfg!(windows) { "USERNAME" } else { "USER" };
    let user = std::env::var_os(name)
        .map(|user| user.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(value) = v8::String::new(scope, &user) {
        rv.set(value.into());
    }
}

// --------------------------------------------------------------- os signals
// process.on('SIGTERM'|'SIGINT'|'SIGHUP', fn) delivery. The JS layer gates
// these on listenerCount so startSignal fires for the first listener of a
// signal and stopSignal for the last; start is idempotent core-side too.

fn op_start_signal(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(name) = arg_string(scope, &args, 0) {
        core_runtime_mut!(scope).start_signal(&name);
    }
}

fn op_stop_signal(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(name) = arg_string(scope, &args, 0) {
        core_runtime_mut!(scope).stop_signal(&name);
    }
}

// ------------------------------------------------------------ http server

/// Headers travel as a JSON [[name, value], ...] string both directions.
fn parse_headers_json(json: &str) -> Vec<(String, String)> {
    serde_json::from_str::<Vec<(String, String)>>(json).unwrap_or_default()
}

/// A server's request-head policy from two op args: `maxHeaderSize` (a
/// number of bytes; anything else means the process-wide
/// `--max-http-header-size`) and `insecureHTTPParser` (a boolean; anything
/// else means `--insecure-http-parser`). JS passes the effective values
/// (`server.maxHeaderSize || http.maxHeaderSize`); callers that pass nothing
/// -- oam.serve, the http2 compat server -- get the process defaults.
fn head_policy_args(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    first: i32,
) -> oam_core::http_head::HeadPolicy {
    let mut policy = oam_core::http_head::HeadPolicy::process_default();
    let size = args.get(first);
    if size.is_number()
        && let Some(n) = size.number_value(scope)
        && n >= 0.0
    {
        // `as` saturates: 2**64 and above is u64::MAX, which is no limit.
        policy.max_header_size = n as u64;
    }
    let insecure = args.get(first + 1);
    if insecure.is_boolean() {
        policy.lenient = insecure.is_true();
    }
    policy
}

/// Reads node's `server.maxHeadersCount` (the server's own value) from arg
/// `at` and applies it to `policy`. Anything but a number -- node's `null`
/// default -- leaves the process default, node's 1000-field cap. A number is
/// resolved as node's lib/_http_server.js does, `parser.maxHeaderPairs =
/// server.maxHeadersCount << 1` (an int32 shift), with node's parser
/// refusing a head of more than `maxHeaderPairs / 2` fields only when
/// `maxHeaderPairs > 0`: so `0`, a negative count, `NaN`, `Infinity` and
/// counts whose doubled int32 wraps negative are no limit, a fraction is
/// truncated, and a count past 2^31 wraps as node's does.
fn apply_max_headers_count(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    at: i32,
    policy: &mut oam_core::http_head::HeadPolicy,
) {
    let value = args.get(at);
    if value.is_number()
        && let Some(n) = value.int32_value(scope)
    {
        let pairs = n.wrapping_shl(1);
        policy.max_headers_count = if pairs > 0 { (pairs / 2) as u64 } else { 0 };
    }
}

/// A millisecond count JS passed: a finite number >= 0, truncated;
/// anything else is `None`.
fn ms_arg(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<'_, v8::Value>) -> Option<u64> {
    if !value.is_number() {
        return None;
    }
    let n = value.number_value(scope)?;
    // `as` saturates (NaN casts to 0); the value is kept only when finite and >= 0.
    (n.is_finite() && n >= 0.0).then_some(n as u64)
}

/// node's server timeouts from JS, starting at argument `first`:
/// headersTimeout, requestTimeout, keepAliveTimeout + keepAliveTimeoutBuffer,
/// server.timeout, connectionsCheckingInterval, then whether JS runs the
/// headers / request check and handles socket timeouts (a node:http
/// server). Missing or invalid values are
/// node's defaults; a caller that passes nothing (oam.serve) gets them all
/// and the check runs natively.
fn timeout_args(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    first: i32,
) -> oam_core::http_conn::TimeoutSettings {
    let mut settings = oam_core::http_conn::TimeoutSettings::default();
    let fields: [&mut u64; 5] = [
        &mut settings.headers_ms,
        &mut settings.request_ms,
        &mut settings.keep_alive_ms,
        &mut settings.socket_ms,
        &mut settings.check_interval_ms,
    ];
    for (offset, field) in (0..).zip(fields) {
        if let Some(ms) = ms_arg(scope, args.get(first + offset)) {
            *field = ms;
        }
    }
    settings.js_driven = args.get(first + 5).is_true();
    settings
}

/// `httpServerTimeouts(serverId, headersMs, requestMs, keepAliveMs,
/// socketMs)`: the server's timeout properties as JS reads them now.
fn op_http_server_timeouts(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let mut ms = [0u64; 4];
    for (offset, slot) in (1..).zip(ms.iter_mut()) {
        *slot = ms_arg(scope, args.get(offset)).unwrap_or(0);
    }
    core_runtime!(scope)
        .http()
        .update_timeouts(server_id, ms[0], ms[1], ms[2], ms[3]);
}

/// `httpServerMaxConnections(serverId, limit)`: node's
/// `server.maxConnections` as `Number(value)`, infinity when unset (a
/// connection is refused while `connections >= limit`; NaN never refuses).
fn op_http_server_max_connections(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let limit = args.get(1).number_value(scope).unwrap_or(f64::INFINITY);
    core_runtime!(scope)
        .http()
        .set_max_connections(server_id, limit);
}

/// `httpServerUpgrades(serverId, listening)`: whether the server has an
/// 'upgrade' listener, which decides whether an upgrade request takes its
/// connection or is served as an ordinary request (node's parserOnIncoming).
fn op_http_server_upgrades(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let listening = args.get(1).is_true();
    core_runtime!(scope)
        .http()
        .set_upgrade_listener(server_id, listening);
}

/// `httpServerExpire(serverId, headersMs, requestMs)`: node's
/// checkConnections. Returns how many connections were answered 408.
fn op_http_server_expire(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let headers_ms = ms_arg(scope, args.get(1)).unwrap_or(0);
    let request_ms = ms_arg(scope, args.get(2)).unwrap_or(0);
    let expired = core_runtime!(scope)
        .http()
        .expire_connections(server_id, headers_ms, request_ms);
    rv.set_double(expired as f64);
}

/// `httpConnSetTimeout(connectionId, ms)`: `socket.setTimeout(ms)` on a
/// server connection (0 turns it off).
fn op_http_conn_set_timeout(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let conn_id = handle_id_arg(scope, &args, 0);
    let ms = ms_arg(scope, args.get(1)).unwrap_or(0);
    core_runtime!(scope).http().set_conn_timeout(conn_id, ms);
}

/// `httpConnDestroy(connectionId, graceful)`: `socket.destroy()` on a
/// server connection, or `socket.end()` when `graceful` (what is being
/// written is finished first).
fn op_http_conn_destroy(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let conn_id = handle_id_arg(scope, &args, 0);
    let graceful = args.get(1).is_true();
    core_runtime!(scope).http().destroy_conn(conn_id, graceful);
}

/// `httpConnReset(connectionId)`: `socket.resetAndDestroy()` on a server
/// connection -- closed with a reset (SO_LINGER 0), nothing unsent delivered.
fn op_http_conn_reset(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let conn_id = handle_id_arg(scope, &args, 0);
    core_runtime!(scope).http().reset_conn(conn_id);
}

/// `httpConnResume(connectionId)`: the server's `'secureConnection'`
/// listeners have run for this connection, so it may be served. A listener
/// that destroyed the socket has already said so through `httpConnDestroy`,
/// and the connection sees that instead of being served.
fn op_http_conn_resume(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let conn_id = handle_id_arg(scope, &args, 0);
    core_runtime!(scope).http().resume_conn(conn_id);
}

fn op_http_max_header_size(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let limit = oam_core::http_head::max_http_header_size() as f64;
    rv.set(v8::Number::new(scope, limit).into());
}

fn op_http_insecure_parser(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let on = oam_core::http_head::insecure_http_parser();
    rv.set(v8::Boolean::new(scope, on).into());
}

fn op_http_serve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // Net gate: "host:port" is the resource being bound. arg 12: ipv6Only.
    let Some(at) = listen_at_arg(scope, &args, 12, "httpServe") else {
        return;
    };
    let rt = core_runtime!(scope);
    let state = rt.http();
    let tcp = rt.tcp();
    let tcp_ids = rt.body_ids();
    // args 3, 4: maxHeaderSize, insecureHTTPParser.
    let mut policy = head_policy_args(scope, &args, 3);
    // args 5..=10: node's server timeouts.
    let timeouts = timeout_args(scope, &args, 5);
    // arg 11: maxHeadersCount.
    apply_max_headers_count(scope, &args, 11, &mut policy);
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::http_serve(
            state,
            tcp,
            tcp_ids,
            at,
            // arg 2: opt into dispatch-on-headers + streamed request bodies.
            args.get(2).is_true(),
            policy,
            timeouts,
        ),
    );
}

/// httpPipeServe(path, streamRequestBody, maxHeaderSize, insecureHTTPParser,
/// headersMs, requestMs, keepAliveMs, socketMs, checkIntervalMs, jsDriven,
/// maxHeadersCount) -> JSON `{ serverId }`: node's http.Server#listen(path)
/// (#282), on a Windows named pipe or Unix domain socket. The pipe grant is
/// checked here (as pipeListen's is); the same accept/respond/close ops
/// take the server as they take a TCP one.
fn op_http_pipe_serve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // The pipe gate: the path is the resource being bound.
    let Some((path, target)) = pipe_path_arg(scope, &args, "httpPipeServe") else {
        return;
    };
    let rt = core_runtime!(scope);
    let state = rt.http();
    let tcp = rt.tcp();
    let tcp_ids = rt.body_ids();
    // args 2, 3: maxHeaderSize, insecureHTTPParser.
    let mut policy = head_policy_args(scope, &args, 2);
    // args 4..=9: node's server timeouts.
    let timeouts = timeout_args(scope, &args, 4);
    // arg 10: maxHeadersCount.
    apply_max_headers_count(scope, &args, 10, &mut policy);
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::http_pipe_serve(
            state,
            path,
            target,
            tcp,
            tcp_ids,
            // arg 1: dispatch-on-headers + streamed request bodies.
            args.get(1).is_true(),
            policy,
            timeouts,
        ),
    );
}

fn op_http_accept(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let state = core_runtime!(scope).http();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::http_accept(state, server_id),
    );
}

/// Open an outbound request-body channel. Returns the handle to put in the
/// fetch request's `body_stream`. Slice 4 of docs/design/streaming-bodies.md.
fn op_fetch_body_channel_new(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = core_runtime!(scope).new_outbound_body();
    rv.set(v8::Number::new(scope, handle as f64).into());
}

/// Push a chunk. Resolves when the chunk is accepted, so JS write()
/// backpressure follows the socket -- with `false` when the request no longer
/// takes its body (it finished or failed), so a writer can stop producing it.
fn op_fetch_body_channel_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let Some(bytes) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "fetchBodyChannelWrite requires bytes");
        return;
    };
    let outbound = core_runtime!(scope).outbound_bodies();
    crate::ops::spawn_op(scope, &mut rv, async move {
        let tx = outbound
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .and_then(|slot| slot.0.clone());
        let Some(tx) = tx else {
            return oam_core::OpOutcome::Failed(format!("unknown body stream {handle}"));
        };
        match tx.send(oam_core::outbound_data(bytes)).await {
            Ok(()) => oam_core::OpOutcome::Done,
            // Receiver gone: the request finished or failed. Not an error to
            // the writer -- the transport already reported it.
            Err(_) => oam_core::OpOutcome::Json("false".to_string()),
        }
    });
}

/// `fetchBodyChannelTrailers(handle, pairsJson)`: the body's trailer section
/// (`[[name, value], ...]`), queued behind the chunks already written -- an
/// http2 client stream's `sendTrailers()`, followed by `fetchBodyChannelEnd`.
/// Resolves like a write: `false` when the request no longer takes its body;
/// rejects for a field that cannot go out (JS's trailerFields already sent
/// each value as node's reaches the peer, so none should).
fn op_fetch_body_channel_trailers(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let pairs = arg_string(scope, &args, 1)
        .map(|json| parse_headers_json(&json))
        .unwrap_or_default();
    let outbound = core_runtime!(scope).outbound_bodies();
    crate::ops::spawn_op(scope, &mut rv, async move {
        let Some(item) = oam_core::outbound_trailers(&pairs) else {
            return oam_core::OpOutcome::Failed("invalid trailer field".to_string());
        };
        let tx = outbound
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&handle)
            .and_then(|slot| slot.0.clone());
        let Some(tx) = tx else {
            return oam_core::OpOutcome::Failed(format!("unknown body stream {handle}"));
        };
        match tx.send(item).await {
            Ok(()) => oam_core::OpOutcome::Done,
            Err(_) => oam_core::OpOutcome::Json("false".to_string()),
        }
    });
}

/// Close the channel: drops the sender, which ends the request body, and
/// the entry itself once the fetch has taken the receiver (it used to stay
/// behind as `(None, None)` for the rest of the run).
fn op_fetch_body_channel_end(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    core_runtime!(scope).end_outbound_body(handle);
}

/// Abort an in-flight upload (req.destroy()): send an error so the transport
/// tears the request down instead of completing it, then drop the entry.
fn op_fetch_body_channel_cancel(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let entry = core_runtime!(scope)
        .outbound_bodies()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&handle);
    if let Some((Some(tx), _)) = entry {
        // The error has to REACH the transport: a sender dropped without it
        // ends the body, and hyper would finish a chunked request whose
        // upload was cut short as if it were whole. When the channel is full
        // the error waits behind the chunks already queued -- on a task that
        // does not hold the event loop open, since a server that stopped
        // reading may never take them.
        if let Err(full) = tx.try_send(Err("request aborted".to_string()))
            && !tx.is_closed()
        {
            let item = full.into_inner();
            crate::ops::spawn_op_unref(scope, &mut rv, async move {
                let _ = tx.send(item).await;
                oam_core::OpOutcome::Done
            });
        }
    }
}

/// `__oam.node.httpTransportDropAgent(id)`, synchronous: close every
/// connection the `undici` dispatcher with pool id `id` has pooled on oam's
/// transport and forget its pool -- the dispatcher's `close()` / `destroy()`,
/// or its collection (`HttpTransport::drop_agent`). Returns whether it had
/// one.
fn op_http_transport_drop_agent(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    // Pool ids are positive integers; anything else names no pool.
    let dropped = id >= 1 && id != NO_HANDLE && core_runtime!(scope).http_client().drop_agent(id);
    rv.set(v8::Boolean::new(scope, dropped).into());
}

/// `__oam.node.fetchSentOpen() -> handle`: a signal for one http.request on
/// oam's own transport, named in its fetch request as `sent_signal`
/// (`oam_core::http_client::sent`).
fn op_fetch_sent_open(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = core_runtime!(scope).new_sent_signal();
    rv.set(v8::Number::new(scope, handle as f64).into());
}

/// `__oam.node.fetchSentWait(handle)`: resolves true once the transport has
/// a connection for the request -- node's 'finish' -- or undefined if the
/// request ended without one. Unref'd: the fetch itself is what keeps the
/// process running.
fn op_fetch_sent_wait(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let signals = core_runtime!(scope).sent_signals();
    crate::ops::spawn_op_unref(
        scope,
        &mut rv,
        oam_core::http_client::sent::wait(signals, handle),
    );
}

/// `__oam.node.fetchSentClose(handle) -> boolean`, synchronous: drop the
/// signal and say whether it had fired. Read when the fetch settles, so the
/// answer cannot arrive after the response or the failure it orders.
fn op_fetch_sent_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let fired = handle != NO_HANDLE
        && oam_core::http_client::sent::close(&core_runtime!(scope).sent_signals(), handle);
    rv.set(v8::Boolean::new(scope, fired).into());
}

fn op_http_request_body_read(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let state = core_runtime!(scope).http();
    crate::ops::spawn_op(scope, &mut rv, async move {
        let mut rx = match state.take_body_stream(id) {
            oam_core::http_server::BodyCheckout::Ready(rx) => rx,
            // Checked out by another read: reporting EOF here is what made
            // the server see an empty body mid-stream. Surface it instead.
            oam_core::http_server::BodyCheckout::InFlight => {
                return oam_core::OpOutcome::Failed(
                    "concurrent read of the same request body".to_string(),
                );
            }
            oam_core::http_server::BodyCheckout::Absent => {
                // Not a streamed body: a buffered one (an h2c listener's
                // HTTP/1 requests, and any server that did not opt in). Hand it
                // over as a single chunk; the take empties the registry so the
                // next read reports EOF.
                return match state.take_request_body(id) {
                    Some(bytes) if !bytes.is_empty() => oam_core::OpOutcome::Bytes(bytes),
                    _ => body_end(state.finish_request_body(id)),
                };
            }
        };
        let next = rx.recv().await;
        // Only reinsert while the stream is live. EOF/error must also REMOVE
        // the StreamPending marker left by the checkout: once a response is
        // in flight the engine-side guard no longer reaps this entry (a
        // full-duplex handler may still be reading), so a finished stream
        // left as a marker would leak until process exit.
        match next {
            Some(Ok(chunk)) => {
                state.put_body_stream(id, rx);
                // into_data releases the chunk's budget reservation.
                oam_core::OpOutcome::Bytes(chunk.into_data())
            }
            // The pump's failure as it built it: node's parse or socket
            // error for the wire, or the text of an oam limit.
            Some(Err(failure)) => {
                state.cancel_body_stream(id);
                failure
            }
            None => body_end(state.finish_request_body(id)),
        }
    });
}

/// The end of a request body: done, or `{ trailers: [[name, value], ...] }`
/// when it had a trailer section (node's `req.trailers`).
fn body_end(trailers: Option<Vec<(String, String)>>) -> oam_core::OpOutcome {
    match trailers {
        Some(trailers) => {
            oam_core::OpOutcome::Json(serde_json::json!({ "trailers": trailers }).to_string())
        }
        None => oam_core::OpOutcome::Done,
    }
}

/// Drop a streamed request body (req.destroy() / handler done early). Stops
/// the pump, which stops reading the socket.
fn op_http_request_body_cancel(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    core_runtime!(scope).http().cancel_body_stream(id);
}

fn op_http_request_body(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let bytes = core_runtime!(scope)
        .http()
        .take_request_body(id)
        .unwrap_or_default();
    if let Some(value) = bytes_to_uint8array(scope, bytes) {
        rv.set(value);
    }
}

fn op_http_respond(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    use oam_core::http_server::ResponseBody;
    let id = handle_id_arg(scope, &args, 0);
    let body = arg_bytes(scope, &args, 3).unwrap_or_default();
    let head = response_head_args(scope, &args, 4, 6);
    // Arg 5 `true`: the body goes out as one of unknown length (chunked, or
    // ended by closing for an HTTP/1.0 client), as node:http frames it after
    // writeHead(), followed by the trailer fields in arg 7 (`[[name, value],
    // ...]` JSON) when there are any; anything else sends its length.
    let body = if args.get(5).is_true() {
        let trailers = match arg_string(scope, &args, 7) {
            None => None,
            Some(json) => match oam_core::http_server::trailer_fields(&parse_headers_json(&json)) {
                Some(trailers) => Some(trailers),
                None => {
                    throw_type_error(scope, "httpRespond: invalid trailer field");
                    return;
                }
            },
        };
        ResponseBody::Unsized(body, trailers)
    } else {
        ResponseBody::Full(body)
    };
    rv.set_bool(core_runtime!(scope).http().respond_full(id, head, body));
}

/// The head httpRespond / httpRespondStream are given: the status (arg 1),
/// the `[[name, value], ...]` JSON (arg 2), and two optional args node:http's
/// ServerResponse passes (oam.serve and the http2 compat server pass
/// neither): at `bytes_at`, `true` to write each header value -- and the
/// reason phrase -- one byte per code point, as node does whenever it would
/// (anything else writes its UTF-8); at `reason_at`, the status message.
fn response_head_args(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    bytes_at: i32,
    reason_at: i32,
) -> oam_core::http_server::ResponseHead {
    let status = args.get(1).number_value(scope).unwrap_or(200.0) as u16;
    let headers = arg_string(scope, args, 2)
        .map(|j| parse_headers_json(&j))
        .unwrap_or_default();
    let bytes = args.get(bytes_at);
    let header_bytes = if bytes.is_true() {
        oam_core::http_server::HeaderBytes::Latin1
    } else {
        oam_core::http_server::HeaderBytes::Utf8
    };
    // Only node:http passes the bytes arg; its names keep their case.
    let name_case = bytes.is_boolean();
    let reason = reason_arg(scope, args.get(reason_at), status);
    oam_core::http_server::ResponseHead {
        status,
        headers,
        header_bytes,
        reason,
        name_case,
    }
}

/// node:http's status message, unless it is the reason phrase hyper writes
/// for `status` by itself (`OK` for 200, ...): that common case is compared
/// in place and never copied out of V8.
fn reason_arg(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    status: u16,
) -> Option<String> {
    let text = v8::Local::<v8::String>::try_from(value).ok()?;
    if let Some(standard) = oam_core::http_server::standard_reason(status) {
        let mut buf = [0u8; 64];
        let len = standard.len();
        if text.length() == len && len <= buf.len() && text.contains_only_onebyte() {
            text.write_one_byte_v2(scope, 0, &mut buf[..len], v8::WriteFlags::empty());
            if &buf[..len] == standard.as_bytes() {
                return None;
            }
        }
    }
    Some(text.to_rust_string_lossy(scope))
}

fn op_http_respond_stream(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let head = response_head_args(scope, &args, 3, 4);
    // node:http's first chunk, written with the head (respond_stream).
    let first = arg_bytes(scope, &args, 5);
    // Exchange gone (aborted via httpAbort, or already answered) leaves rv
    // undefined, NOT a throw -- Node's post-abort res.write() is a soft
    // failure, and the JS layer maps this to a premature close.
    if let Some(stream_id) = core_runtime!(scope).http().respond_stream(id, head, first) {
        rv.set_double(stream_id as f64);
    }
}

fn op_http_body_push(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let stream_id = handle_id_arg(scope, &args, 0);
    let Some(bytes) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "httpBodyPush requires data");
        return;
    };
    let state = core_runtime!(scope).http();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::http_body_push(state, stream_id, bytes),
    );
}

/// A node:http streaming response's trailer fields (`[[name, value], ...]`
/// JSON), pushed after its last chunk, before httpBodyEnd.
fn op_http_body_trailers(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let stream_id = handle_id_arg(scope, &args, 0);
    let pairs = arg_string(scope, &args, 1)
        .map(|json| parse_headers_json(&json))
        .unwrap_or_default();
    let state = core_runtime!(scope).http();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::http_body_trailers(state, stream_id, pairs),
    );
}

fn op_http_body_end(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let stream_id = handle_id_arg(scope, &args, 0);
    core_runtime!(scope).http().end_stream(stream_id);
}

fn op_http_stream_closed(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let stream_id = handle_id_arg(scope, &args, 0);
    let state = core_runtime!(scope).http();
    // UNREF'd: this is a passive watcher for "the client went away", which
    // may never happen. hyper only notices a vanished peer when it next
    // tries to write, so a server that stops writing would otherwise leave
    // this op pending forever and pin the event loop open.
    crate::ops::spawn_op_unref(
        scope,
        &mut rv,
        oam_core::http_server::http_stream_closed(state, stream_id),
    );
}

fn op_http_abort(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    rv.set_bool(core_runtime!(scope).http().abort_request(id));
}

fn op_http_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    core_runtime!(scope).http().close_server(server_id);
}

// ----------------------------------------------------------------- HTTP/2

fn op_http2_serve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // arg 4: ipv6Only.
    let Some(at) = listen_at_arg(scope, &args, 4, "http2Serve") else {
        return;
    };
    let state = core_runtime!(scope).http();
    // args 2, 3: maxHeaderSize, insecureHTTPParser (HTTP/1 connections).
    let policy = head_policy_args(scope, &args, 2);
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::http2_serve(state, at, policy),
    );
}

/// http2PipeServe(path, maxHeaderSize, insecureHTTPParser) -> JSON
/// `{ serverId }`: node's http2.createServer()#listen(path) (#282), the
/// cleartext h2c server on a Windows named pipe or Unix domain socket --
/// the same dual-protocol accept (h2c prior-knowledge or HTTP/1.1 fallback)
/// as http2Serve, bound to a pipe. The pipe grant is checked here (as
/// pipeListen's is).
fn op_http2_pipe_serve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // The pipe gate: the path is the resource being bound.
    let Some((path, target)) = pipe_path_arg(scope, &args, "http2PipeServe") else {
        return;
    };
    let state = core_runtime!(scope).http();
    // args 1, 2: maxHeaderSize, insecureHTTPParser (HTTP/1 connections).
    let policy = head_policy_args(scope, &args, 1);
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::http2_pipe_serve(state, path, target, policy),
    );
}

/// http2ServeTls(tlsHandle, http1, maxHeaderSize, insecureHTTPParser,
/// headersMs, requestMs, keepAliveMs, socketMs, checkIntervalMs, jsDriven)
/// -> JSON `{ sessionId, connId }`: an accepted node:tls connection (at rest: JS has
/// not read it) served natively from now on, as an HTTP/2 session or, with
/// `http1`, as HTTP/1.1 (node's allowHTTP1). Its requests arrive on the
/// session's own accept queue (`httpAccept(sessionId)`); `httpConnDestroy
/// (connId, graceful)` closes or destroys it.
fn op_http2_serve_tls(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let http1 = args.get(1).is_true();
    let policy = head_policy_args(scope, &args, 2);
    let timeouts = timeout_args(scope, &args, 4);
    let core = core_runtime!(scope);
    let Some(stream) = oam_core::tls::server::take_server_stream(&core.tls(), handle) else {
        throw_type_error(scope, "http2ServeTls: the TLS connection is gone or in use");
        return;
    };
    // Nothing here can fail once the stream is in hand: the session is
    // served from now on, and how it ends arrives on its queue.
    let session = {
        let _runtime = core.enter();
        oam_core::http_server::http2_serve_tls(core.http(), stream, http1, policy, timeouts)
    };
    let json = serde_json::json!({
        "sessionId": session.session_id,
        "connId": session.conn_id,
    })
    .to_string();
    if let Some(text) = v8::String::new(scope, &json) {
        rv.set(text.into());
    }
}

// ----------------------------------------------------------------- HTTPS

/// httpsServe(host | null, port, contextId, handshakeMs, requestCert,
/// rejectUnauthorized, alpnJson, maxHeaderSize, insecureHTTPParser,
/// headersMs, requestMs, keepAliveMs, socketMs, checkIntervalMs, jsDriven,
/// maxHeadersCount, ipv6Only) -> Promise<{ serverId, port, address, family
/// }>: an https server whose connections are
/// accepted with the secure context `contextId` (`tlsServerContext`, built
/// at `https.createServer()`) and those options.
fn op_https_serve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let context_id = handle_id_arg(scope, &args, 2);
    // args 3..=6: handshakeTimeout, requestCert, rejectUnauthorized, ALPN.
    let Some(options) = accept_option_args(scope, &args, 3, "httpsServe") else {
        return;
    };
    // args 0, 1 and 16: host, port, ipv6Only.
    let Some(at) = listen_at_arg(scope, &args, 16, "httpsServe") else {
        return;
    };
    let core = core_runtime!(scope);
    let Some(context) = oam_core::tls::server::context(&core.tls(), context_id) else {
        throw_type_error(scope, "httpsServe: the server's secure context is gone");
        return;
    };
    let state = core.http();
    // The TLS handle store and the shared handle-id counter, for handing an
    // upgrade / CONNECT connection to JS as a tls.TLSSocket (#205). Taken now,
    // as the last use of `core`, so its borrow ends before the scope-mutating
    // arg reads below.
    let tls_registry = core.tls();
    let body_ids = core.body_ids();
    // args 7, 8: maxHeaderSize, insecureHTTPParser.
    let mut policy = head_policy_args(scope, &args, 7);
    // args 9..=14: node's server timeouts.
    let timeouts = timeout_args(scope, &args, 9);
    // arg 15: maxHeadersCount.
    apply_max_headers_count(scope, &args, 15, &mut policy);
    let tls = std::sync::Arc::new(oam_core::http_server::HttpsTls::new(context, options));
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::https_serve(
            state,
            at,
            tls,
            policy,
            timeouts,
            tls_registry,
            body_ids,
        ),
    );
}

/// httpsPipeServe(path, contextId, handshakeTimeout, requestCert,
/// rejectUnauthorized, alpnJson, maxHeaderSize, insecureHTTPParser,
/// headersMs, requestMs, keepAliveMs, socketMs, checkIntervalMs, jsDriven,
/// maxHeadersCount) -> JSON `{ serverId }`: node's https.Server#listen(path)
/// (#282), on a Windows named pipe or Unix domain socket -- the same TLS
/// handshake and HTTP/1 serving as httpsServe, bound to a pipe. The pipe
/// grant is checked here (as pipeListen's is).
fn op_https_pipe_serve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // The pipe gate: the path is the resource being bound.
    let Some((path, target)) = pipe_path_arg(scope, &args, "httpsPipeServe") else {
        return;
    };
    let context_id = handle_id_arg(scope, &args, 1);
    // args 2..=5: handshakeTimeout, requestCert, rejectUnauthorized, ALPN.
    let Some(options) = accept_option_args(scope, &args, 2, "httpsPipeServe") else {
        return;
    };
    let core = core_runtime!(scope);
    let Some(context) = oam_core::tls::server::context(&core.tls(), context_id) else {
        throw_type_error(scope, "httpsPipeServe: the server's secure context is gone");
        return;
    };
    let state = core.http();
    // The TLS handle store and the shared handle-id counter, for handing an
    // upgrade / CONNECT connection to JS as a tls.TLSSocket (#205). Taken now,
    // as the last use of `core`, so its borrow ends before the scope-mutating
    // arg reads below.
    let tls_registry = core.tls();
    let body_ids = core.body_ids();
    // args 6, 7: maxHeaderSize, insecureHTTPParser.
    let mut policy = head_policy_args(scope, &args, 6);
    // args 8..=13: node's server timeouts.
    let timeouts = timeout_args(scope, &args, 8);
    // arg 14: maxHeadersCount.
    apply_max_headers_count(scope, &args, 14, &mut policy);
    let tls = std::sync::Arc::new(oam_core::http_server::HttpsTls::new(context, options));
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_server::https_pipe_serve(
            state,
            path,
            target,
            tls,
            policy,
            timeouts,
            tls_registry,
            body_ids,
        ),
    );
}

/// httpsServerTls(serverId, contextId, handshakeMs, requestCert,
/// rejectUnauthorized, alpnJson): what an https server accepts its next
/// connections with (`server.setSecureContext()`, a changed `requestCert`,
/// `rejectUnauthorized` or `ALPNProtocols`).
fn op_https_server_tls(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let context_id = handle_id_arg(scope, &args, 1);
    let Some(options) = accept_option_args(scope, &args, 2, "httpsServerTls") else {
        return;
    };
    let core = core_runtime!(scope);
    let Some(context) = oam_core::tls::server::context(&core.tls(), context_id) else {
        throw_type_error(scope, "httpsServerTls: the server's secure context is gone");
        return;
    };
    core.http().set_https_tls(server_id, context, options);
}

// ------------------------------------------------------------------- TCP

/// `__oam.node.tcpConnect(host, port, attemptTimeout, spec?, local?)`.
/// `spec` is the optional address spec [`connect_pin_arg`] reads: without it
/// the connect resolves `host` itself (getaddrinfo), as it always has.
/// `local` is net.connect's localAddress / localPort ([`connect_local_arg`]).
fn op_tcp_connect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(host) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "tcpConnect requires a host");
        return;
    };
    let Some(port) = port_arg(scope, &args, 1, "tcpConnect") else {
        return;
    };
    // net.getDefaultAutoSelectFamilyAttemptTimeout() as JS read it for this
    // connect; JS owns the value, so nothing is cached per runtime.
    let attempt_timeout = attempt_timeout_arg(scope, &args, 2);
    let Some(pin) = connect_pin_arg(scope, &args, 3, "tcpConnect", &host) else {
        return;
    };
    let Some(local) = connect_local_arg(scope, &args, 4, "tcpConnect") else {
        return;
    };
    let net_resource = format!("{host}:{port}");
    if !check_net_perm(scope, &net_resource) {
        return;
    }
    let pin = match pin {
        PinArg::Absent => None,
        PinArg::Ticket(pin) => Some(pin),
        PinArg::Hook { pin, spelled } => {
            if !check_hook_answer_perm(scope, &spelled, port) {
                return;
            }
            Some(pin)
        }
        PinArg::Refused(message) => {
            crate::ops::spawn_op(scope, &mut rv, async move {
                oam_core::OpOutcome::Failed(message)
            });
            return;
        }
    };
    let core = core_runtime!(scope);
    let tcp = core.tcp();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::tcp::tcp_connect_pinned(tcp, ids, host, port, attempt_timeout, pin, local),
    );
}

/// `__oam.node.netResolve(host, family, all, port, hints, order)`: resolve
/// `host` for a net / tls connect ahead of it (`net_connect::resolve`:
/// getaddrinfo with the connect's `hints`, narrowed to family 4 or 6, the
/// answers in dns result `order`), so JS can emit node's `'lookup'` events -- which a
/// listener may veto -- before anything is dialled. Resolves with `{token,
/// addresses: [{address, family}]}` (the first address only unless `all`)
/// and files exactly that list under `token`, for the connect to redeem with
/// `{"ticket": token}` or JS to drop with `netResolveDrop`. Rejects with the
/// error a connect to the same name reports. The net grant is asked about
/// `host:port` first (ERR_ACCESS_DENIED), as the connect will be.
fn op_net_resolve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(host) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "netResolve requires a host");
        return;
    };
    let family = match args.get(1).number_value(scope) {
        Some(4.0) => Some(4),
        Some(6.0) => Some(6),
        _ => None,
    };
    let all = args.get(2).boolean_value(scope);
    // The connect's port: the name is resolved only for a connect the net
    // grant covers (`host:port`, as tcpConnect / tlsConnect ask), so the
    // resolver is never a way to look up a name the grant refuses.
    let Some(port) = port_arg(scope, &args, 3, "netResolve") else {
        return;
    };
    // args[4]: the `hints` node's net hands dns.lookup for this connect --
    // the caller's, validated in JS as node's validateHints does, or net's
    // default for one given no family and no hints (dns.ADDRCONFIG off
    // Windows, 0 on it); the platform's AI_* bits (`net_connect::getaddrinfo`).
    let hints = match args.get(4).number_value(scope) {
        Some(hints) if hints.is_finite() => hints as i32,
        _ => 0,
    };
    // args[5]: dns's result order for this lookup ("verbatim", "ipv4first"
    // or "ipv6first"; dns.getDefaultResultOrder() as JS read it), applied
    // before a single answer is picked, as node's dns.lookup applies it.
    let order = oam_core::dns::ResultOrder::parse(&arg_string(scope, &args, 5).unwrap_or_default());
    if !check_net_perm(scope, &format!("{host}:{port}")) {
        return;
    }
    let core = core_runtime!(scope);
    let answers = core.resolved_answers();
    let ids = core.body_ids();
    // What node's GetAddrInfo hands getaddrinfo: the UTS #46 ToASCII form.
    let name = ada_url::Idna::ascii(&host);
    crate::ops::spawn_op(scope, &mut rv, async move {
        let mut addrs = match oam_core::net_connect::resolve_as(&host, &name, family, hints).await {
            Ok(addrs) => addrs,
            Err(e) => return e.to_outcome(),
        };
        order.apply(&mut addrs, |ip| ip.is_ipv4());
        if !all {
            addrs.truncate(1);
        }
        let addresses: Vec<serde_json::Value> = addrs
            .iter()
            .map(|ip| {
                serde_json::json!({
                    "address": ip.to_string(),
                    "family": if ip.is_ipv4() { 4 } else { 6 },
                })
            })
            .collect();
        let token = ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        oam_core::net_connect::store_answer(&answers, token, &host, addrs);
        oam_core::OpOutcome::Json(
            serde_json::json!({ "token": token, "addresses": addresses }).to_string(),
        )
    });
}

// ------------------------------------------------------- HTTP bridge

/// `__oam.node.httpBridgeStart(requestJson) -> id`: set up an HTTP/1.1
/// exchange JS will pump over a socket (`oam_core::http_client::bridge`).
/// Throws a TypeError for a request that cannot be written.
fn op_http_bridge_start(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(request) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "httpBridgeStart requires a request");
        return;
    };
    let core = core_runtime!(scope);
    let bridges = core.http_bridges();
    let ids = core.body_ids();
    let outbound = core.outbound_bodies();
    match oam_core::http_client::bridge::start(&bridges, &ids, outbound, &request) {
        Ok(id) => rv.set_double(id as f64),
        Err(message) => throw_type_error(scope, &message),
    }
}

/// `__oam.node.httpBridgeResponse(id)`: run the exchange; resolves at the
/// response head with the fetch payload's shape (the body under
/// `bodyHandle`, read with `__oam.fetchBodyRead`).
fn op_http_bridge_response(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let core = core_runtime!(scope);
    let bridges = core.http_bridges();
    let bodies = core.bodies();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_client::bridge::response(bridges, id, bodies, ids),
    );
}

/// `__oam.node.httpBridgeOut(id)`: the next request bytes for the socket,
/// or undefined at the end; no bytes at all when only `httpBridgeProgress`
/// has moved. Unref'd: it waits on hyper, which may never write again (a
/// response whose body nobody reads), and the socket's own read is what
/// keeps a live connection's process running, as in node.
fn op_http_bridge_out(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let bridges = core_runtime!(scope).http_bridges();
    crate::ops::spawn_op_unref(
        scope,
        &mut rv,
        oam_core::http_client::bridge::out(bridges, id),
    );
}

/// `__oam.node.httpBridgeProgress(id) -> [written, body, complete]`: of the
/// bytes `httpBridgeOut` hands over, how many hyper had written at its last
/// flush, how far into the request body those reach, and whether they are
/// the whole request (node's `write()` callbacks and `'finish'` follow the
/// socket's write of them). Undefined for an exchange that is gone.
/// Synchronous: the answer is read when it is needed, not delivered.
fn op_http_bridge_progress(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    if id == NO_HANDLE {
        return;
    }
    let bridges = core_runtime!(scope).http_bridges();
    let Some(progress) = oam_core::http_client::bridge::progress(&bridges, id) else {
        return;
    };
    let written = v8::Number::new(scope, progress.written as f64);
    let body = v8::Number::new(scope, progress.body as f64);
    let complete = v8::Boolean::new(scope, progress.complete);
    let array =
        v8::Array::new_with_elements(scope, &[written.into(), body.into(), complete.into()]);
    rv.set(array.into());
}

/// `__oam.node.httpBridgeIn(id, bytes)`: response bytes the socket read.
fn op_http_bridge_in(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let Some(bytes) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "httpBridgeIn requires bytes");
        return;
    };
    let bridges = core_runtime!(scope).http_bridges();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_client::bridge::input(bridges, id, bytes),
    );
}

/// `__oam.node.httpBridgeInEnd(id)`: the socket reached EOF.
fn op_http_bridge_in_end(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let bridges = core_runtime!(scope).http_bridges();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_client::bridge::input_end(bridges, id),
    );
}

/// `__oam.node.httpBridgeClose(id)`: drop the exchange. True if it was
/// open.
fn op_http_bridge_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let closed = id != NO_HANDLE
        && oam_core::http_client::bridge::close(&core_runtime!(scope).http_bridges(), id);
    rv.set_bool(closed);
}

/// `__oam.node.httpEnvProxied(url) -> bool`: whether the fetch transport's
/// environment proxy rules (HTTP_PROXY / HTTPS_PROXY / ALL_PROXY / NO_PROXY)
/// would send a request for `url` through a proxy. http.request asks, so a
/// request node would dial directly (it applies the environment proxy only
/// under NODE_USE_ENV_PROXY=1) never goes out through one. A URL the
/// transport cannot read answers true: the caller then dials directly.
fn op_http_env_proxied(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let url = arg_string(scope, &args, 0).unwrap_or_default();
    rv.set_bool(core_runtime!(scope).http_client().env_proxied(&url));
}

// ------------------------------------------------------- http2 sessions

/// `__oam.node.http2SessionOpen(pipeId)`: an HTTP/2 client session over the
/// near end of pipe `pipeId` (a `tlsPipeOpen` pipe JS pumps to and from the
/// session's socket); resolves with `{session}`.
fn op_http2_session_open(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let pipe_id = handle_id_arg(scope, &args, 0);
    let core = core_runtime!(scope);
    let sessions = core.h2_sessions();
    let pipes = core.tls_pipes();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_client::h2_session::open(sessions, pipes, pipe_id, ids),
    );
}

/// `__oam.node.http2SessionRequest(session, requestJson)`: open one stream;
/// resolves at its response head with the body under `bodyHandle` (read with
/// `__oam.fetchBodyRead`).
fn op_http2_session_request(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let Some(request) = arg_string(scope, &args, 1) else {
        throw_type_error(scope, "http2SessionRequest requires a request");
        return;
    };
    let core = core_runtime!(scope);
    let sessions = core.h2_sessions();
    let bodies = core.bodies();
    let ids = core.body_ids();
    let outbound = core.outbound_bodies();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::http_client::h2_session::request(sessions, id, request, bodies, ids, outbound),
    );
}

/// `__oam.node.http2SessionWait(session)`: resolves when the session's
/// connection ends, with how it ended. Unref'd: the socket keeps a live
/// session's process running, as in node.
fn op_http2_session_wait(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let sessions = core_runtime!(scope).h2_sessions();
    crate::ops::spawn_op_unref(
        scope,
        &mut rv,
        oam_core::http_client::h2_session::wait(sessions, id),
    );
}

/// `__oam.node.http2SessionGoaway(session, index)`: resolves with the peer's
/// `index`-th GOAWAY frame once it arrives, or with none once the connection
/// ends without it. Unref'd, as `http2SessionWait` is.
fn op_http2_session_goaway(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let index = args.get(1).number_value(scope).unwrap_or(0.0).max(0.0) as usize;
    let sessions = core_runtime!(scope).h2_sessions();
    crate::ops::spawn_op_unref(
        scope,
        &mut rv,
        oam_core::http_client::h2_session::goaway(sessions, id, index),
    );
}

/// `__oam.node.http2SessionSendGoaway(session)`: send a GOAWAY (NO_ERROR)
/// now, after the frames already made, as node's `session.close()` does.
fn op_http2_session_send_goaway(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let sent = id != NO_HANDLE
        && oam_core::http_client::h2_session::send_goaway(&core_runtime!(scope).h2_sessions(), id);
    rv.set_bool(sent);
}

/// `__oam.node.http2SessionPing(session, payload)`: send a PING frame
/// carrying `payload` (an ArrayBufferView of eight bytes; JS has checked
/// it) and resolve at the peer's ACK with `{ack: true, duration, payload}`,
/// or with `{ack: false}` when the session goes first. The frame is queued
/// before this returns, so pings go out in the order made. Unref'd, as
/// `http2SessionWait` is: the socket keeps the process running, not a ping
/// waiting on it.
fn op_http2_session_ping(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let payload = arg_bytes(scope, &args, 1).and_then(|bytes| <[u8; 8]>::try_from(bytes).ok());
    let Some(payload) = payload else {
        throw_type_error(scope, "http2SessionPing requires an 8-byte payload");
        return;
    };
    let sessions = core_runtime!(scope).h2_sessions();
    crate::ops::spawn_op_unref(
        scope,
        &mut rv,
        oam_core::http_client::h2_session::ping(&sessions, id, payload),
    );
}

/// `__oam.node.http2SessionClose(session)`: open no more streams; the
/// connection ends with a GOAWAY once the open ones are done.
fn op_http2_session_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let closed = id != NO_HANDLE
        && oam_core::http_client::h2_session::close(&core_runtime!(scope).h2_sessions(), id);
    rv.set_bool(closed);
}

/// `__oam.node.http2SessionDestroy(session)`: drop the session and abort its
/// connection.
fn op_http2_session_destroy(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let destroyed = id != NO_HANDLE
        && oam_core::http_client::h2_session::destroy(&core_runtime!(scope).h2_sessions(), id);
    rv.set_bool(destroyed);
}

/// `__oam.node.netCheck(host, port)`: the net grant's verdict on a connect to
/// `host:port`, the resource `tcpConnect` / `tlsConnect` ask about, taken
/// synchronously inside `net.connect()` / `tls.connect()` before the name is
/// looked up or a literal is dialled on the next tick. A refused host is
/// never resolved, and the refusal is still thrown from `connect()` itself.
/// Throws ERR_ACCESS_DENIED; returns undefined when the grant covers it. The
/// connect op asks again: this is the early answer, not the gate.
fn op_net_check(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(host) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "netCheck requires a host");
        return;
    };
    let Some(port) = port_arg(scope, &args, 1, "netCheck") else {
        return;
    };
    let _ = check_net_perm(scope, &format!("{host}:{port}"));
}

/// `__oam.node.netResolveDrop(token)`: drop a `netResolve` answer no connect
/// will redeem (the connect was vetoed or destroyed first). True if it was
/// still there.
fn op_net_resolve_drop(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let token = handle_id_arg(scope, &args, 0);
    let dropped = token != NO_HANDLE
        && oam_core::net_connect::drop_answer(&core_runtime!(scope).resolved_answers(), token);
    rv.set_bool(dropped);
}

/// A connect's address spec, as [`connect_pin_arg`] read it.
enum PinArg {
    /// No spec: the connect resolves its host itself.
    Absent,
    /// A redeemed `netResolve` ticket: oam's own resolver's answer for the
    /// connect's host.
    Ticket(oam_core::net_connect::Pin),
    /// A `lookup` hook's answer, and each address as JS spelled it (what the
    /// net grant is asked about).
    Hook {
        pin: oam_core::net_connect::Pin,
        spelled: Vec<String>,
    },
    /// The spec cannot be honoured (a ticket that is gone or names another
    /// host, an address that is not one): the connect rejects with this,
    /// and nothing is dialled.
    Refused(String),
}

/// The optional address spec a net / tls connect takes as argument `index`,
/// a JSON string:
///
/// - `{"ticket": N}` redeems the answer `netResolve` filed under `N` -- one
///   shot, and only for the host it was resolved for
///   (`net_connect::redeem_answer`). The connect then dials exactly what the
///   resolver answered, so a hostname grant keeps working.
/// - `{"ips": ["addr", ...]}` dials the addresses a `lookup` hook (the
///   `lookup` option, or a replaced `dns.lookup`) answered, in that order.
///   The caller must check each one against the net grant
///   ([`check_hook_answer_perm`]) before dialling.
///
/// Anything else throws a TypeError. `None` means an exception is pending.
fn connect_pin_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
    op: &str,
    host: &str,
) -> Option<PinArg> {
    let value = args.get(index);
    if value.is_null_or_undefined() {
        return Some(PinArg::Absent);
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Spec {
        ticket: Option<u64>,
        ips: Option<Vec<String>>,
    }
    let spec = if value.is_string() {
        let text = value.to_rust_string_lossy(scope);
        serde_json::from_str::<Spec>(&text).ok()
    } else {
        None
    };
    match spec {
        Some(Spec {
            ticket: Some(ticket),
            ips: None,
        }) => {
            if let Err(e) = crate::ensure_core_runtime_in_scope(scope) {
                crate::throw_runtime_start_error(scope, &e);
                return None;
            }
            let Some(core) = scope.get_slot::<oam_core::CoreRuntime>() else {
                throw_type_error(scope, "internal: runtime not initialized");
                return None;
            };
            let answers = core.resolved_answers();
            Some(
                match oam_core::net_connect::redeem_answer(&answers, ticket, host) {
                    Ok(pin) => PinArg::Ticket(pin),
                    Err(message) => PinArg::Refused(format!("{op}: {message}")),
                },
            )
        }
        Some(Spec {
            ticket: None,
            ips: Some(ips),
        }) => {
            let mut addrs = Vec::with_capacity(ips.len());
            for ip in &ips {
                // A zone id (`fe80::1%eth0`) is part of the address, as
                // node's `net.isIP` has it.
                match ip.parse::<oam_core::net_connect::PinAddr>() {
                    Ok(addr) => addrs.push(addr),
                    Err(_) => {
                        return Some(PinArg::Refused(format!("{op}: pin ip '{ip}' is not an IP")));
                    }
                }
            }
            Some(PinArg::Hook {
                pin: oam_core::net_connect::Pin {
                    host: host.to_ascii_lowercase(),
                    addrs,
                },
                spelled: ips,
            })
        }
        _ => {
            throw_type_error(
                scope,
                &format!("{op}: the address spec must be {{ticket}} or {{ips}}"),
            );
            None
        }
    }
}

/// The optional local end a net / tls connect binds before dialling, as
/// argument `index`: net.connect's `localAddress` / `localPort`, a JSON
/// string `{"address"?: string, "port"?: number}` (JS has validated both as
/// node does). `Some(None)` without one; anything else throws a TypeError,
/// and `None` means an exception is pending.
fn connect_local_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
    op: &str,
) -> Option<Option<oam_core::net_connect::LocalBind>> {
    let value = args.get(index);
    if value.is_null_or_undefined() {
        return Some(None);
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Local {
        address: Option<String>,
        port: Option<u16>,
    }
    let local = if value.is_string() {
        let text = value.to_rust_string_lossy(scope);
        serde_json::from_str::<Local>(&text).ok()
    } else {
        None
    };
    match local {
        Some(Local { address, port }) => Some(Some(oam_core::net_connect::LocalBind {
            address,
            port: port.unwrap_or(0),
        })),
        None => {
            throw_type_error(
                scope,
                &format!("{op}: the local end must be {{address?, port?}}"),
            );
            None
        }
    }
}

/// Every address a `lookup` hook answered, checked against the net grant
/// exactly as a connect to that address named directly is (`addr:port`, the
/// address spelled as the hook spelled it, which is the resource the op
/// builds for a literal host), so a grant that admits
/// `net.connect(port, addr)` admits the answer and nothing else does. The
/// natives are reachable from user JS, and without this
/// `--allow-net=example.com` plus a hook answering `169.254.169.254` would
/// dial the metadata address under the name's grant -- the rule
/// `fetchContinue` applies to a fetch's hook. Throws ERR_ACCESS_DENIED on the
/// first refused address and returns false.
///
/// A ticket's addresses need no check: they come from oam's own resolver and
/// are what the granted name resolves to, the same trust a connect without a
/// spec gives getaddrinfo.
fn check_hook_answer_perm(scope: &mut v8::PinScope<'_, '_>, spelled: &[String], port: u16) -> bool {
    spelled
        .iter()
        .all(|ip| check_net_perm(scope, &format!("{ip}:{port}")))
}

/// The optional per-connect attempt timeout (milliseconds) a connect op takes
/// as argument `index`: node's 250 ms default when it is absent or not a
/// positive finite number, floored at node's 10 ms.
fn attempt_timeout_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> std::time::Duration {
    let value = args.get(index);
    let ms = if value.is_number() {
        value.number_value(scope)
    } else {
        None
    };
    oam_core::net_connect::attempt_timeout_from_ms(ms)
}

fn op_tcp_read(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let len = read_len_arg(scope, &args, 1);
    let tcp = core_runtime!(scope).tcp();
    // Keyed by the socket: a parked read on an unref'd socket must not keep
    // the process alive (node: reading is the handle's own activity, and an
    // unref'd handle does not count). Writes and shutdowns stay plain ops --
    // in node those are REQUESTS, and a pending request pins the loop
    // whatever the handle's ref-ness.
    crate::ops::spawn_handle_op(
        scope,
        &mut rv,
        oam_core::HandleKey::Tcp(handle),
        oam_core::tcp::tcp_read(tcp, handle, len),
    );
}

fn op_tcp_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let Some(data) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "tcpWrite requires data");
        return;
    };
    let tcp = core_runtime!(scope).tcp();
    spawn_tcp_started(
        scope,
        &mut rv,
        oam_core::tcp::tcp_write_start(tcp, handle, data),
    );
}

/// The return value of `tcpWrite` / `tcpShutdown`: undefined for an op that
/// finished in the call -- net.Socket settles it without waiting for the
/// event loop, so a write the socket took reports back before the 'close'
/// of a destroy() made right after it, as in node (#156) -- and a promise
/// for one still to finish or one that failed (its rejection carries the
/// error's shape).
fn spawn_tcp_started<F>(
    scope: &mut v8::PinScope<'_, '_>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
    started: oam_core::tcp::Started<F>,
) where
    F: std::future::Future<Output = oam_core::OpOutcome> + Send + 'static,
{
    match started {
        oam_core::tcp::Started::Done(oam_core::OpOutcome::Done) => {}
        oam_core::tcp::Started::Done(outcome) => {
            crate::ops::spawn_op(scope, rv, async move { outcome });
        }
        oam_core::tcp::Started::Pending(rest) => crate::ops::spawn_op(scope, rv, rest),
    }
}

fn op_tcp_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let tcp = core_runtime!(scope).tcp();
    oam_core::tcp::tcp_close(&tcp, handle);
    core_runtime_mut!(scope).forget_handle(oam_core::HandleKey::Tcp(handle));
}

/// `__oam.node.tcpReset(handle, shutdownFinished)`: node's
/// `socket.resetAndDestroy()` -- the stream closed so that its peer sees a
/// reset (oam_core::tcp::tcp_reset). `shutdownFinished`: the socket has
/// emitted 'finish'. Returns undefined, or the errno code of a reset refused
/// (`"EINVAL"`: its shutdown is under way); the handle is closed either way.
fn op_tcp_reset(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let shutdown_finished = args.get(1).boolean_value(scope);
    let tcp = core_runtime!(scope).tcp();
    let refused = oam_core::tcp::tcp_reset(&tcp, handle, shutdown_finished).err();
    core_runtime_mut!(scope).forget_handle(oam_core::HandleKey::Tcp(handle));
    if let Some(oam_core::tcp::ResetRefused(code)) = refused
        && let Some(code) = v8::String::new(scope, code)
    {
        rv.set(code.into());
    }
}

/// `__oam.node.tcpSetRef(handle, referenced)`: node's `socket.ref()` /
/// `socket.unref()` once the socket has a handle. The parked read is not
/// cancelled -- an unref'd socket still receives data while something else
/// keeps the process alive -- it just stops (or resumes) counting toward
/// loop-liveness, as does every read issued after it.
fn op_tcp_set_ref(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let referenced = args.get(1).boolean_value(scope);
    core_runtime_mut!(scope).set_handle_ref(oam_core::HandleKey::Tcp(handle), referenced);
}

/// `__oam.node.tcpLingerAtExit(handle)`: the process may not exit on top of
/// this stream -- before any exit it is closed in order, every write issued
/// for it sent and in the peer's kernel (oam_core::tcp::tcp_settle_lingering).
/// The child end of the child_process IPC channel asks for it.
fn op_tcp_linger_at_exit(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    core_runtime!(scope).linger_stream_at_exit(handle);
}

/// `__oam.node.tcpReadAhead(handle)`: take what has already arrived on the
/// stream off its socket, without waiting, for its next reads to hand out
/// first; true once the peer's EOF has been read
/// (oam_core::tcp::tcp_read_ahead). The parent end of the child_process IPC
/// channel asks for it before each write, so a reset that write draws from
/// an exited child cannot discard the child's last messages.
fn op_tcp_read_ahead(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let tcp = core_runtime!(scope).tcp();
    rv.set_bool(oam_core::tcp::tcp_read_ahead(&tcp, handle));
}

fn op_tcp_shutdown(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let tcp = core_runtime!(scope).tcp();
    spawn_tcp_started(
        scope,
        &mut rv,
        oam_core::tcp::tcp_shutdown_start(tcp, handle),
    );
}

/// Where a server op is asked to listen: the host as argument 0 (a string, or
/// null / undefined for a `listen()` that named none), the port as argument
/// 1, and node's `ipv6Only` as argument `ipv6_only_index`. Checks the net
/// grant for it -- `host:port`, and for no host `0.0.0.0:port`, the grant for
/// every interface (the listener is dual-stack `::`, every interface of both
/// families). `None` means an exception is pending.
fn listen_at_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    ipv6_only_index: i32,
    op: &str,
) -> Option<oam_core::tcp::ListenAt> {
    let host = if args.get(0).is_null_or_undefined() {
        None
    } else {
        let Some(host) = arg_string(scope, args, 0) else {
            throw_type_error(scope, &format!("{op} requires a host string or null"));
            return None;
        };
        Some(host)
    };
    let port = port_arg(scope, args, 1, op)?;
    let net_resource = format!("{}:{port}", host.as_deref().unwrap_or("0.0.0.0"));
    if !check_net_perm(scope, &net_resource) {
        return None;
    }
    Some(oam_core::tcp::ListenAt {
        host,
        port,
        ipv6_only: args.get(ipv6_only_index).is_true(),
    })
}

/// tcpListen(host | null, port, ipv6Only) -> Promise<{ serverId, port,
/// hostname, family }>: net and tls servers.
fn op_tcp_listen(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(at) = listen_at_arg(scope, &args, 2, "tcpListen") else {
        return;
    };
    let core = core_runtime!(scope);
    let tcp = core.tcp();
    let ids = core.body_ids();
    crate::ops::spawn_op(scope, &mut rv, oam_core::tcp::tcp_listen(tcp, ids, at));
}

/// The pipe path argument 0 of a pipe op and the path the op is to use,
/// through the pipe gate ([`crate::permissions::Permissions::check_pipe`]:
/// net for the pipe, and the fs read and write grants when the path is a
/// file; a relative path resolved against the cwd when a check needed it).
/// `None` means an exception is pending.
fn pipe_path_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    op: &str,
) -> Option<(String, String)> {
    let Some(path) = arg_string(scope, args, 0) else {
        throw_type_error(scope, &format!("{op} requires a path"));
        return None;
    };
    let target = match get_permissions(scope).check_pipe(&path) {
        Ok(target) => target.into_owned(),
        Err(denial) => {
            throw_permission_denied(scope, &denial);
            return None;
        }
    };
    Some((path, target))
}

/// `__oam.node.pipeConnect(path) -> Promise<{ handle }>`: net.connect({ path
/// }) to a Windows named pipe or a Unix domain socket. The handle is a TCP
/// registry stream: tcpRead / tcpWrite / tcpShutdown / tcpClose take it.
fn op_pipe_connect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some((path, target)) = pipe_path_arg(scope, &args, "pipeConnect") else {
        return;
    };
    let core = core_runtime!(scope);
    let tcp = core.tcp();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::tcp::pipe_connect(tcp, ids, path, target),
    );
}

/// `__oam.node.pipeListen(path) -> Promise<{ serverId }>`: a net server's
/// listen(path). tcpAccept / tcpServerClose / tcpServerSetRef take the id.
fn op_pipe_listen(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some((path, target)) = pipe_path_arg(scope, &args, "pipeListen") else {
        return;
    };
    let core = core_runtime!(scope);
    let tcp = core.tcp();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::tcp::pipe_listen(tcp, ids, path, target),
    );
}

fn op_tcp_accept(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let core = core_runtime!(scope);
    let tcp = core.tcp();
    let ids = core.body_ids();
    // Keyed by the listener: `server.unref()` lets the process exit with the
    // server still listening (node), so the parked accept must not count
    // once the server is unref'd. tls.Server accepts through here too.
    crate::ops::spawn_handle_op(
        scope,
        &mut rv,
        oam_core::HandleKey::TcpServer(server_id),
        oam_core::tcp::tcp_accept(tcp, server_id, ids),
    );
}

/// `__oam.node.tcpAcceptTake(serverId, handle) -> boolean`: JS takes the
/// connection an accept answered with, before handing it to the server, so
/// the server's close no longer closes it with the server (#388). False if
/// that close came first.
fn op_tcp_accept_take(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let handle = handle_id_arg(scope, &args, 1);
    let tcp = core_runtime!(scope).tcp();
    rv.set_bool(oam_core::tcp::tcp_accept_take(&tcp, server_id, handle));
}

fn op_tcp_server_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let tcp = core_runtime!(scope).tcp();
    oam_core::tcp::tcp_server_close(&tcp, server_id);
    core_runtime_mut!(scope).forget_handle(oam_core::HandleKey::TcpServer(server_id));
}

/// `__oam.node.tcpServerSetRef(serverId, referenced)`: node's `server.ref()`
/// / `server.unref()` (net and tls) once the server is bound. The listener
/// keeps accepting; its parked accept just stops (or resumes) counting.
fn op_tcp_server_set_ref(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let server_id = handle_id_arg(scope, &args, 0);
    let referenced = args.get(1).boolean_value(scope);
    core_runtime_mut!(scope).set_handle_ref(oam_core::HandleKey::TcpServer(server_id), referenced);
}

// ------------------------------------------------------------------- UDP

fn op_udp_bind(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(host) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "udpBind requires a host");
        return;
    };
    // port_arg, not an `as u16` cast: the cast bound (and asked the net grant
    // about) a different port than the one named -- 70000 became 65535, 1.5
    // became 1, NaN became 0 (#163, the last socket op still doing it).
    let Some(port) = port_arg(scope, &args, 1, "udpBind") else {
        return;
    };
    let net_resource = format!("{host}:{port}");
    if !check_net_perm(scope, &net_resource) {
        return;
    }
    let core = core_runtime!(scope);
    let udp = core.udp();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::udp::udp_bind(udp, ids, host, port),
    );
}

fn op_udp_send(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let Some(data) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "udpSend requires data");
        return;
    };
    let Some(host) = arg_string(scope, &args, 2) else {
        throw_type_error(scope, "udpSend requires a target host");
        return;
    };
    let Some(port) = port_arg(scope, &args, 3, "udpSend") else {
        return;
    };
    // The DESTINATION is a net subject, by the same rule as `tcpConnect`.
    // Only the bind was checked, and it names the LOCAL address, so any bind
    // grant was a grant to send datagrams anywhere: with a loopback grant to
    // every loopback port and address, with a 0.0.0.0 one to any host (a DNS
    // or UDP exfil endpoint).
    let net_resource = format!("{host}:{port}");
    if !check_net_perm(scope, &net_resource) {
        return;
    }
    let udp = core_runtime!(scope).udp();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::udp::udp_send(udp, handle, data, host, port),
    );
}

fn op_udp_recv(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let len = read_len_arg(scope, &args, 1);
    let udp = core_runtime!(scope).udp();
    crate::ops::spawn_op(scope, &mut rv, oam_core::udp::udp_recv(udp, handle, len));
}

fn op_udp_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let udp = core_runtime!(scope).udp();
    oam_core::udp::udp_close(&udp, handle);
}

// ------------------------------------------------------------------- TLS

fn op_tls_connect(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(host) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "tlsConnect requires a host");
        return;
    };
    let Some(port) = port_arg(scope, &args, 1, "tlsConnect") else {
        return;
    };
    let server_name = arg_string(scope, &args, 2).filter(|s| !s.is_empty());
    let ca_pem = arg_string(scope, &args, 3).filter(|s| !s.is_empty());
    let reject_unauthorized = args.get(4).boolean_value(scope);
    // The client secure context (`tlsClientContext`) carrying the key and
    // certificate, if the connection has one; and whether the host name is
    // checked natively (false: the caller's own checkServerIdentity decides,
    // in JS).
    let Some(identity) = client_context_arg(scope, &args, 5, "tlsConnect") else {
        return;
    };
    let check_name = args.get(6).boolean_value(scope);
    // Effective minVersion / maxVersion, already resolved and validated by the
    // JS tls layer (secureProtocol folded in, invalid names thrown); empty
    // means "Node's default range" (min TLSv1.2, max TLSv1.3).
    let min_version = arg_string(scope, &args, 7).filter(|s| !s.is_empty());
    let max_version = arg_string(scope, &args, 8).filter(|s| !s.is_empty());
    let attempt_timeout = attempt_timeout_arg(scope, &args, 9);
    // The address spec, as tcpConnect takes it (see connect_pin_arg).
    let Some(pin) = connect_pin_arg(scope, &args, 10, "tlsConnect", &host) else {
        return;
    };
    let Some(local) = connect_local_arg(scope, &args, 11, "tlsConnect") else {
        return;
    };
    // ALPNProtocols: a JSON array of protocol names, one byte per code
    // point, in preference order (tls.connect has already refused an empty
    // or over-long one); absent or empty offers none.
    let alpn = match arg_string(scope, &args, 12).filter(|s| !s.is_empty()) {
        None => Vec::new(),
        Some(json) => match oam_core::tls::parse_alpn_protocols(&json) {
            Ok(alpn) => alpn,
            Err(message) => {
                throw_type_error(scope, &message);
                return;
            }
        },
    };
    let net_resource = format!("{host}:{port}");
    if !check_net_perm(scope, &net_resource) {
        return;
    }
    let pin = match pin {
        PinArg::Absent => None,
        PinArg::Ticket(pin) => Some(pin),
        PinArg::Hook { pin, spelled } => {
            if !check_hook_answer_perm(scope, &spelled, port) {
                return;
            }
            Some(pin)
        }
        PinArg::Refused(message) => {
            crate::ops::spawn_op(scope, &mut rv, async move {
                oam_core::OpOutcome::Failed(message)
            });
            return;
        }
    };
    let core = core_runtime!(scope);
    let tls = core.tls();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::tls::tls_connect_pinned(
            tls,
            ids,
            host,
            port,
            server_name,
            ca_pem,
            reject_unauthorized,
            identity,
            check_name,
            min_version,
            max_version,
            attempt_timeout,
            pin,
            local,
            alpn,
        ),
    );
}

/// `__oam.node.tlsPipeOpen() -> id`: a pipe TLS will run over for
/// `tls.connect({ socket })`; JS pumps its far end to the socket
/// (`oam_core::byte_pipe`).
fn op_tls_pipe_open(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let core = core_runtime!(scope);
    let pipes = core.tls_pipes();
    let ids = core.body_ids();
    rv.set_double(oam_core::byte_pipe::open(&pipes, &ids) as f64);
}

/// `__oam.node.tlsPipeOut(id)`: the next bytes TLS wrote, for the socket, or
/// undefined at the end. Unref'd, as httpBridgeOut: an idle connection's TLS
/// may never write again, and the socket's own read is what keeps a live
/// connection's process running.
fn op_tls_pipe_out(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let pipes = core_runtime!(scope).tls_pipes();
    crate::ops::spawn_op_unref(scope, &mut rv, oam_core::byte_pipe::out(pipes, id));
}

/// `__oam.node.tlsPipeIn(id, bytes)`: bytes the socket read.
fn op_tls_pipe_in(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let Some(bytes) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "tlsPipeIn requires bytes");
        return;
    };
    let pipes = core_runtime!(scope).tls_pipes();
    crate::ops::spawn_op(scope, &mut rv, oam_core::byte_pipe::input(pipes, id, bytes));
}

/// `__oam.node.tlsPipeInEnd(id)`: the socket reached EOF.
fn op_tls_pipe_in_end(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let pipes = core_runtime!(scope).tls_pipes();
    crate::ops::spawn_op(scope, &mut rv, oam_core::byte_pipe::input_end(pipes, id));
}

/// `__oam.node.tlsPipeClose(id)`: drop the pipe. True if it was open.
fn op_tls_pipe_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    let closed =
        id != NO_HANDLE && oam_core::byte_pipe::close(&core_runtime!(scope).tls_pipes(), id);
    rv.set_bool(closed);
}

/// `__oam.node.tlsConnectOver(pipe, serverName, ca, rejectUnauthorized,
/// contextId, checkName, minVersion, maxVersion, alpn)`: the client handshake
/// over a pipe (`tls.connect({ socket })`); resolves as tlsConnect does,
/// without the addresses. No net grant is asked: the socket underneath was opened (and
/// checked) by whoever made it.
fn op_tls_connect_over(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // A missing argument is NaN, not a coercion failure: `unwrap_or(-1.0)`
    // with a `< 0.0` test let it through as pipe 0.
    let pipe = handle_id_arg(scope, &args, 0);
    if pipe == NO_HANDLE {
        throw_type_error(scope, "tlsConnectOver requires a pipe");
        return;
    }
    let Some(server_name) = arg_string(scope, &args, 1) else {
        throw_type_error(scope, "tlsConnectOver requires a server name");
        return;
    };
    let ca_pem = arg_string(scope, &args, 2).filter(|s| !s.is_empty());
    let reject_unauthorized = args.get(3).boolean_value(scope);
    let Some(identity) = client_context_arg(scope, &args, 4, "tlsConnectOver") else {
        return;
    };
    let check_name = args.get(5).boolean_value(scope);
    let min_version = arg_string(scope, &args, 6).filter(|s| !s.is_empty());
    let max_version = arg_string(scope, &args, 7).filter(|s| !s.is_empty());
    // ALPNProtocols, as tlsConnect takes them (argument 12 there).
    let alpn = match arg_string(scope, &args, 8).filter(|s| !s.is_empty()) {
        None => Vec::new(),
        Some(json) => match alpn_list_arg(&json, "tlsConnectOver") {
            Ok(alpn) => alpn,
            Err(message) => {
                throw_type_error(scope, &message);
                return;
            }
        },
    };
    let core = core_runtime!(scope);
    let tls = core.tls();
    let pipes = core.tls_pipes();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::tls::tls_connect_over(
            tls,
            pipes,
            ids,
            pipe,
            server_name,
            ca_pem,
            reject_unauthorized,
            identity,
            check_name,
            min_version,
            max_version,
            alpn,
        ),
    );
}

/// A connect op's client-context argument: undefined for none, else the id
/// `tlsClientContext` returned. Outer None: an id that names no context (a
/// TypeError has been thrown).
#[allow(clippy::option_option)]
fn client_context_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
    op: &str,
) -> Option<Option<std::sync::Arc<oam_core::tls::ClientContext>>> {
    let value = args.get(index);
    if value.is_null_or_undefined() {
        return Some(None);
    }
    let id = value.number_value(scope).and_then(handle_id_from_number);
    if id.is_some()
        && let Err(e) = crate::ensure_core_runtime_in_scope(scope)
    {
        crate::throw_runtime_start_error(scope, &e);
        return None;
    }
    let found = match (scope.get_slot::<oam_core::CoreRuntime>(), id) {
        (Some(rt), Some(id)) => oam_core::tls::client_context(&rt.tls(), id),
        _ => None,
    };
    match found {
        Some(context) => Some(Some(context)),
        None => {
            throw_type_error(scope, &format!("{op}: no such secure context"));
            None
        }
    }
}

fn op_tls_read(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let len = read_len_arg(scope, &args, 1);
    let tls = core_runtime!(scope).tls();
    // Keyed by the socket, as op_tcp_read is: an unref'd TLSSocket's parked
    // read must not keep the process alive.
    crate::ops::spawn_handle_op(
        scope,
        &mut rv,
        oam_core::HandleKey::Tls(handle),
        oam_core::tls::tls_read(tls, handle, len),
    );
}

fn op_tls_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let Some(data) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "tlsWrite requires data");
        return;
    };
    let tls = core_runtime!(scope).tls();
    crate::ops::spawn_op(scope, &mut rv, oam_core::tls::tls_write(tls, handle, data));
}

fn op_tls_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let tls = core_runtime!(scope).tls();
    oam_core::tls::tls_close(&tls, handle);
    core_runtime_mut!(scope).forget_handle(oam_core::HandleKey::Tls(handle));
}

/// `__oam.node.tlsSetRef(handle, referenced)`: `socket.ref()` / `unref()`
/// on a TLSSocket with a handle; see op_tcp_set_ref.
fn op_tls_set_ref(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let referenced = args.get(1).boolean_value(scope);
    core_runtime_mut!(scope).set_handle_ref(oam_core::HandleKey::Tls(handle), referenced);
}

fn op_tls_shutdown(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let tls = core_runtime!(scope).tls();
    crate::ops::spawn_op(scope, &mut rv, oam_core::tls::tls_shutdown(tls, handle));
}

/// An ALPN list argument -- a JSON array of protocol names, one byte per code
/// point -- as `op` carries it: `oam_core::tls::parse_alpn_protocols`, the one
/// decoder for the client and the server ops alike, with a refusal named for
/// the op that was called (the parser words its own for `tlsConnect`). The
/// server ops used to decode the list themselves, and more loosely: a code
/// point above 0xFF was cut down to its low byte, which is a different
/// protocol name from the one the caller gave, and an empty or over-long name
/// reached the TLS configuration unchecked.
fn alpn_list_arg(json: &str, op: &str) -> Result<Vec<Vec<u8>>, String> {
    oam_core::tls::parse_alpn_protocols(json).map_err(|message| {
        match message.strip_prefix("tlsConnect: ") {
            Some(rest) => format!("{op}: {rest}"),
            None => message,
        }
    })
}

#[cfg(test)]
mod alpn_list_arg_tests {
    use super::alpn_list_arg;

    #[test]
    fn a_server_op_takes_the_list_as_the_client_ops_do_and_names_itself_in_a_refusal() {
        assert_eq!(
            alpn_list_arg("[\"h2\",\"http/1.1\",\"\u{ff}x\"]", "httpsServe"),
            Ok(vec![b"h2".to_vec(), b"http/1.1".to_vec(), vec![0xff, b'x']])
        );
        // U+0168 used to be advertised as its low byte, 'h'.
        for (list, why) in [
            ("[\"\u{168}2\"]".to_string(), "must be bytes"),
            ("[\"\"]".to_string(), "must be 1-255 bytes"),
            (format!("[\"{}\"]", "a".repeat(256)), "must be 1-255 bytes"),
            ("{}".to_string(), "malformed ALPNProtocols"),
        ] {
            let refused = alpn_list_arg(&list, "tlsAcceptWrap").expect_err(&list);
            assert!(
                refused.starts_with("tlsAcceptWrap: ") && refused.contains(why),
                "{list}: {refused}"
            );
        }
    }
}

/// What a TLS server reads off itself for each connection it accepts
/// (Node's tlsConnectionListener), from four arguments starting at `first`:
/// handshakeTimeout in ms (120 s by default, validated in JS), requestCert,
/// rejectUnauthorized, and ALPNProtocols as a JSON list of names (one char
/// per byte). None, with a TypeError thrown, for an ALPN list
/// [`alpn_list_arg`] refuses.
fn accept_option_args(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    first: i32,
    op: &str,
) -> Option<oam_core::tls::server::AcceptOptions> {
    let handshake_ms = args.get(first).number_value(scope).unwrap_or(120_000.0);
    let handshake_timeout =
        std::time::Duration::from_millis(if handshake_ms.is_finite() && handshake_ms > 0.0 {
            handshake_ms as u64
        } else {
            120_000
        });
    let request_cert = args.get(first + 1).is_true();
    let reject_unauthorized = args.get(first + 2).is_true();
    let alpn = match arg_string(scope, args, first + 3) {
        Some(json) => match alpn_list_arg(&json, op) {
            Ok(names) => names,
            Err(message) => {
                throw_type_error(scope, &message);
                return None;
            }
        },
        None => Vec::new(),
    };
    Some(oam_core::tls::server::AcceptOptions {
        request_cert,
        reject_unauthorized,
        alpn,
        handshake_timeout,
    })
}

fn op_tls_accept_wrap(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let tcp_handle = handle_id_arg(scope, &args, 0);
    let context_id = handle_id_arg(scope, &args, 1);
    // args 2..=5: handshakeTimeout, requestCert, rejectUnauthorized, ALPN.
    let Some(options) = accept_option_args(scope, &args, 2, "tlsAcceptWrap") else {
        return;
    };
    let core = core_runtime!(scope);
    let tls = core.tls();
    let Some(context) = oam_core::tls::server::context(&tls, context_id) else {
        throw_type_error(scope, "tlsAcceptWrap: the server's secure context is gone");
        return;
    };
    let tcp = core.tcp();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::tls::server::tls_accept(tls, tcp, ids, tcp_handle, context, options),
    );
}

/// tlsServerContext(specJson) -> JSON `{ "id": n }`, or `{ "error": {...} }`
/// with what Node throws at `tls.createServer()` (JS throws it).
fn op_tls_server_context(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let spec_json = arg_string(scope, &args, 0).unwrap_or_default();
    let spec: oam_core::tls::server::ServerContextSpec = match serde_json::from_str(&spec_json) {
        Ok(spec) => spec,
        Err(e) => {
            throw_type_error(scope, &format!("tlsServerContext: malformed options: {e}"));
            return;
        }
    };
    let core = core_runtime!(scope);
    let result = match oam_core::tls::server::build_server_context(&spec) {
        Ok(context) => {
            let id =
                oam_core::tls::server::register_context(&core.tls(), &core.body_ids(), context);
            serde_json::json!({ "id": id })
        }
        Err(error) => serde_json::json!({ "error": error.to_json() }),
    };
    if let Some(text) = v8::String::new(scope, &result.to_string()) {
        rv.set(text.into());
    }
}

fn op_tls_server_context_free(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    oam_core::tls::server::free_context(&core_runtime!(scope).tls(), id);
}

/// tlsClientContext(specJson) -> JSON `{ "id": n }`, or `{ "error": {...} }`
/// with what Node's createSecureContext throws for the key, certificate and
/// pfx options (JS throws it). The spec is tlsServerContext's.
fn op_tls_client_context(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let spec_json = arg_string(scope, &args, 0).unwrap_or_default();
    let spec: oam_core::tls::server::ServerContextSpec = match serde_json::from_str(&spec_json) {
        Ok(spec) => spec,
        Err(e) => {
            throw_type_error(scope, &format!("tlsClientContext: malformed options: {e}"));
            return;
        }
    };
    let core = core_runtime!(scope);
    let result = match oam_core::tls::build_client_context(&spec) {
        Ok(context) => {
            let id = oam_core::tls::register_client_context(&core.tls(), &core.body_ids(), context);
            serde_json::json!({ "id": id })
        }
        Err(error) => serde_json::json!({ "error": error.to_json() }),
    };
    if let Some(text) = v8::String::new(scope, &result.to_string()) {
        rv.set(text.into());
    }
}

fn op_tls_client_context_free(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let id = handle_id_arg(scope, &args, 0);
    oam_core::tls::free_client_context(&core_runtime!(scope).tls(), id);
}

/// tlsCaCertificates(kind) -> the PEM strings of `tls.getCACertificates`'s
/// `bundled`, `extra` or `system` list, or of `default` once
/// `tls.setDefaultCACertificates` has replaced the store (undefined before
/// that); undefined for any other kind.
fn op_tls_ca_certificates(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let kind = arg_string(scope, &args, 0).unwrap_or_default();
    // `default` is served here only once `tls.setDefaultCACertificates` has
    // replaced the store (#199); until then it returns undefined and the JS
    // composes bundled + NODE_EXTRA_CA_CERTS. `bundled` / `extra` / `system`
    // are the fixed lists.
    let pems = if kind == "default" {
        oam_core::tls::default_ca_override_pems()
    } else {
        oam_core::tls::roots::ca_certificates(&kind)
    };
    let Some(pems) = pems else {
        return;
    };
    let items: Vec<v8::Local<'_, v8::Value>> = pems
        .iter()
        .filter_map(|pem| v8::String::new(scope, pem).map(Into::into))
        .collect();
    let array = v8::Array::new_with_elements(scope, &items);
    rv.set(array.into());
}

/// tlsSetDefaultCaCertificates(pems: string[]) -> the count of certificates
/// kept, or -1 when the array has entries but none parse (the JS then throws
/// `ERR_CRYPTO_OPERATION_FAILED`; a failed set leaves the store as it was).
/// Replaces the process default trust store, `tls.setDefaultCACertificates`
/// (Node 22.15+, #199). Argument-type validation is the JS layer's; each
/// element reaches here as its PEM text.
fn op_tls_set_default_ca_certificates(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let mut pems: Vec<String> = Vec::new();
    if let Ok(arr) = v8::Local::<v8::Array>::try_from(args.get(0)) {
        for i in 0..arr.length() {
            if let Some(value) = arr.get_index(scope, i) {
                pems.push(value.to_rust_string_lossy(scope));
            }
        }
    }
    let result = match oam_core::tls::set_default_ca_certificates(&pems) {
        Some(count) => count as i32,
        None => -1,
    };
    rv.set(v8::Integer::new(scope, result).into());
}

/// tlsCanonicalizeIp(text) -> Node's `canonicalizeIP`: the address as libuv
/// prints it back, or undefined when libuv does not read one.
fn op_tls_canonicalize_ip(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let text = arg_string(scope, &args, 0).unwrap_or_default();
    if let Some(ip) = oam_core::tls::names::canonicalize_ip(&text)
        && let Some(out) = v8::String::new(scope, &ip)
    {
        rv.set(out.into());
    }
}

/// The optional `maxOutputLength` argument of the one-shot zlib ops: a
/// positive finite number, already validated by the shim; anything else
/// (undefined, null) means no cap. Fractions round down: node measures the
/// finished buffer against the raw value, and a buffer of 2 bytes exceeds
/// `1.5` exactly when it exceeds `1`.
fn arg_max_output(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> Option<usize> {
    let value = args.get(index);
    if value.is_null_or_undefined() {
        return None;
    }
    let n = value.number_value(scope)?;
    if !n.is_finite() || n < 1.0 {
        return None;
    }
    Some(n.min(usize::MAX as f64) as usize)
}

/// The optional `finishFlush` argument of the zlib ops (node's option of that
/// name, range-checked by the shim): zlib's Z_FINISH when absent.
fn arg_finish_flush(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> i32 {
    let value = args.get(index);
    if value.is_null_or_undefined() {
        return oam_core::zlib::Z_FINISH;
    }
    value.int32_value(scope).unwrap_or(oam_core::zlib::Z_FINISH)
}

/// Throw the error for a one-shot zlib result. An output past
/// `maxOutputLength` is a plain error carrying that sentinel message alone
/// (see `oam_core::zlib::OUTPUT_TOO_LARGE`); the shim turns it into node's
/// `RangeError [ERR_BUFFER_TOO_LARGE]` with the caller's number in it.
///
/// A decode failure is node's coded zlib error (#166): see `throw_zlib_coded`.
fn throw_zlib_error(scope: &mut v8::PinScope<'_, '_>, e: &std::io::Error) {
    if let Some(coded) = oam_core::zlib::zlib_error(e) {
        throw_zlib_coded(scope, &coded);
        return;
    }
    let text = e.to_string();
    let message = if text == oam_core::zlib::OUTPUT_TOO_LARGE {
        text
    } else {
        format!("zlib: {text}")
    };
    let message = v8::String::new(scope, &message).unwrap();
    let exception = v8::Exception::error(scope, message);
    scope.throw_exception(exception);
}

/// Throw node's zlib error: a plain `Error` with zlib's message and own
/// `errno` then `code` (lib/zlib.js `zlibOnError`), the shape the async forms
/// reject with too.
fn throw_zlib_coded(scope: &mut v8::PinScope<'_, '_>, coded: &oam_core::zlib::ZlibError) {
    let message = v8::String::new(scope, coded.message).unwrap();
    let exception = v8::Exception::error(scope, message);
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
        let errno_key = v8::String::new(scope, "errno").unwrap();
        let errno = v8::Integer::new(scope, coded.errno);
        obj.create_data_property(scope, errno_key.into(), errno.into());
        let code_key = v8::String::new(scope, "code").unwrap();
        let code = v8::String::new(scope, coded.code).unwrap();
        obj.create_data_property(scope, code_key.into(), code.into());
    }
    scope.throw_exception(exception);
}

/// zlibSync(bytes, format, level, compress, maxOutputLength?, finishFlush?,
/// dictionary?) — synchronous transform on the isolate thread (the *Sync API
/// contract). "unzip" auto-detects on decode. `maxOutputLength` (node's
/// option of that name) bounds the output: while it is produced for a
/// decode, on the finished buffer for an encode. `finishFlush` (node's
/// option, Z_FINISH by default) decides whether a decode that stops inside
/// the stream fails. `dictionary` is node's option, validated by the shim.
fn op_zlib_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(bytes) = arg_bytes(scope, &args, 0) else {
        throw_type_error(scope, "zlib requires data");
        return;
    };
    let format = arg_string(scope, &args, 1).unwrap_or_default();
    let level = args.get(2).int32_value(scope).unwrap_or(-1);
    let compress = args.get(3).is_true();
    let max_output = arg_max_output(scope, &args, 4);
    let finish_flush = arg_finish_flush(scope, &args, 5);
    let dictionary = arg_bytes(scope, &args, 6);
    let dictionary = dictionary.as_deref();
    let result = if !compress && format == "unzip" {
        oam_core::zlib::unzip_capped(&bytes, max_output, finish_flush, dictionary)
    } else {
        match oam_core::zlib::Format::parse(&format) {
            Some(parsed) => {
                if compress {
                    oam_core::zlib::compress_capped(&bytes, parsed, level, max_output, dictionary)
                } else {
                    oam_core::zlib::decompress_capped(
                        &bytes,
                        parsed,
                        max_output,
                        finish_flush,
                        dictionary,
                    )
                }
            }
            None => {
                throw_type_error(scope, &format!("unknown zlib format '{format}'"));
                return;
            }
        }
    };
    match result {
        Ok(out) => {
            if let Some(value) = bytes_to_uint8array(scope, out) {
                rv.set(value);
            }
        }
        Err(e) => throw_zlib_error(scope, &e),
    }
}

/// zlibAsync(bytes, format, level, compress, maxOutputLength?, finishFlush?,
/// dictionary?) -> Promise<Uint8Array>.
fn op_zlib_async(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(bytes) = arg_bytes(scope, &args, 0) else {
        throw_type_error(scope, "zlib requires data");
        return;
    };
    let format = arg_string(scope, &args, 1).unwrap_or_default();
    let level = args.get(2).int32_value(scope).unwrap_or(-1);
    let compress = args.get(3).is_true();
    let max_output = arg_max_output(scope, &args, 4);
    let finish_flush = arg_finish_flush(scope, &args, 5);
    let dictionary = arg_bytes(scope, &args, 6);
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::zlib_transform(
            bytes,
            format,
            level,
            compress,
            max_output,
            finish_flush,
            dictionary,
        ),
    );
}

/// zlibStreamCreate(format, level, compress, dictionary?) -> Promise<{handle}>.
/// Allocates an incremental compressor or decompressor in the stream
/// registry. The handle is passed to subsequent write/flush/close calls.
fn op_zlib_stream_create(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let format = arg_string(scope, &args, 0).unwrap_or_default();
    let level = args.get(1).int32_value(scope).unwrap_or(-1);
    let compress = args.get(2).is_true();
    let dictionary = arg_bytes(scope, &args, 3);
    let core = core_runtime!(scope);
    let streams = core.zlib_streams();
    let ids = core.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::ops::zlib_stream_create(streams, ids, format, level, compress, dictionary),
    );
}

/// zlibStreamWrite(handle, chunk) -> Promise<Uint8Array>.
/// Feed one chunk into an existing stream. Resolves with bytes produced
/// immediately (may be empty if the encoder is still filling a block).
fn op_zlib_stream_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let Some(chunk) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "zlibStreamWrite requires data");
        return;
    };
    let streams = core_runtime!(scope).zlib_streams();
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::zlib_stream_write(streams, handle, chunk),
    );
}

/// zlibStreamFlush(handle, finishFlush?) -> Promise<Uint8Array>.
/// Finalize the stream and return tail bytes. The stream handle is
/// removed from the registry after this call. `finishFlush` is node's
/// option for an inflate stream (Z_FINISH by default).
fn op_zlib_stream_flush(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let finish_flush = arg_finish_flush(scope, &args, 1);
    let streams = core_runtime!(scope).zlib_streams();
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::zlib_stream_flush(streams, handle, finish_flush),
    );
}

/// zlibStreamParams(handle, level?) -> Promise<Uint8Array>.
/// node's `params()` on a stream: a deflater's sync-flushed bytes, after
/// which it compresses at `level` (an int32, as node's binding reads it).
/// Without a level the stream only flushes, as node's gzip stream does.
fn op_zlib_stream_params(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let level = args.get(1);
    let level = if level.is_undefined() {
        None
    } else {
        Some(level.int32_value(scope).unwrap_or(-1))
    };
    let streams = core_runtime!(scope).zlib_streams();
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::zlib_stream_params(streams, handle, level),
    );
}

/// zlibStreamClose(handle) -> void (synchronous).
/// Discard the stream without flushing. Used when the stream is destroyed
/// before it completes normally.
fn op_zlib_stream_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let streams = core_runtime!(scope).zlib_streams();
    oam_core::ops::zlib_stream_close(&streams, handle);
}

/// zlibHandleCreate(mode, level, dictionary?) -> handle (number).
/// Allocates a low-level deflater or inflater for Node's internal
/// zlib binding interface (ssh2's ZlibHandle pattern).
fn op_zlib_handle_create(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let mode = args.get(0).int32_value(scope).unwrap_or(0);
    let level = args.get(1).int32_value(scope).unwrap_or(-1);
    let dictionary = arg_bytes(scope, &args, 2);
    let core = core_runtime!(scope);
    let streams = core.zlib_streams();
    let ids = core.body_ids();
    match oam_core::ops::zlib_handle_create(&streams, &ids, mode, level, dictionary.as_deref()) {
        Ok(handle) => {
            let val = v8::Number::new(scope, handle as f64);
            rv.set(val.into());
        }
        Err(e) => {
            throw_type_error(scope, &e);
        }
    }
}

/// zlibHandleWriteSync(handle, flush, input, outBuf, outOff, outLen)
///   -> [availOutAfter, availInAfter].
/// Synchronous incremental compress/decompress. Writes output directly
/// into outBuf's backing store at outOff.
fn op_zlib_handle_write_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let flush = args.get(1).int32_value(scope).unwrap_or(0);
    let input = arg_bytes(scope, &args, 2).unwrap_or_default();
    let out_off = args.get(4).int32_value(scope).unwrap_or(0) as usize;
    let out_len = args.get(5).int32_value(scope).unwrap_or(0) as usize;
    // `out_off` and `out_len` are unvalidated int32s (a negative value casts
    // to ~usize::MAX), and the span they name has to lie inside the output
    // VIEW -- its own byte length, not the ArrayBuffer under it, which for a
    // pooled Buffer also holds other Buffers' bytes. node's binding checks
    // exactly this before it runs the stream (IsWithinBounds(out_off,
    // out_len, Buffer::Length(out_buf)), fatal there); refused here the same
    // way, before any input is consumed, with a RangeError. It also bounds
    // `vec![0u8; out_len]`, which would abort this non-unwindable callback on
    // a huge length.
    let view_len = v8::Local::<v8::ArrayBufferView>::try_from(args.get(3))
        .map(|v| v.byte_length())
        .unwrap_or(0);
    if !matches!(out_off.checked_add(out_len), Some(end) if end <= view_len) {
        let message = v8::String::new(
            scope,
            "zlib: output span out of bounds (offset + length exceeds buffer length)",
        )
        .unwrap();
        let exception = v8::Exception::range_error(scope, message);
        scope.throw_exception(exception);
        return;
    }

    let streams = core_runtime!(scope).zlib_streams();

    let mut output = vec![0u8; out_len];
    let result =
        oam_core::ops::zlib_handle_write_sync(&streams, handle, flush, &input, &mut output);

    match result {
        Ok((avail_out, avail_in)) => {
            let produced = out_len - avail_out;
            if produced > 0 {
                let out_buf_value = args.get(3);
                if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(out_buf_value)
                    && let Some(buf) = view.buffer(scope)
                {
                    let store = buf.get_backing_store();
                    if let Some(data) = store.data() {
                        // `out_off` is an unvalidated JS int32 (a negative value
                        // casts to ~usize::MAX); fold the bounds adds through
                        // checked_add so a wrap can't slip an OOB write past the
                        // length check.
                        // And inside the VIEW first (`out_off + produced` within
                        // its byte length): the store-wide check alone let a
                        // write run past the view into whatever else shares
                        // the ArrayBuffer.
                        if let Some(view_end) = out_off.checked_add(produced)
                            && view_end <= view.byte_length()
                            && let Some(byte_offset) = view.byte_offset().checked_add(out_off)
                            && let Some(end) = byte_offset.checked_add(produced)
                            && end <= store.byte_length()
                        {
                            // SAFETY: the enclosing `if` bounds-checks the
                            // write via checked_add (PR #52): `byte_offset =
                            // view.byte_offset() + out_off` and `end =
                            // byte_offset + produced` are both checked_add (so
                            // a JS-supplied wrap cannot slip past), and `end <=
                            // store.byte_length()` is confirmed. `data` is the
                            // ArrayBuffer's live backing store, so `dest = data
                            // + byte_offset` is valid for `produced` bytes.
                            // `output` is a distinct local Vec of `out_len >=
                            // produced` bytes, so source and dest do not overlap.
                            unsafe {
                                let dest = (data.as_ptr() as *mut u8).add(byte_offset);
                                std::ptr::copy_nonoverlapping(output.as_ptr(), dest, produced);
                            }
                        } else {
                            let message = v8::String::new(
                                    scope,
                                    "zlib: output buffer overflow (offset + produced exceeds buffer length)",
                                ).unwrap();
                            let exception = v8::Exception::range_error(scope, message);
                            scope.throw_exception(exception);
                            return;
                        }
                    }
                }
            }
            let ao = v8::Number::new(scope, avail_out as f64);
            let ai = v8::Number::new(scope, avail_in as f64);
            let arr = v8::Array::new(scope, 2);
            arr.set_index(scope, 0, ao.into());
            arr.set_index(scope, 1, ai.into());
            rv.set(arr.into());
        }
        Err(e) => {
            if let Some(coded) = oam_core::zlib::zlib_error(&e) {
                throw_zlib_coded(scope, &coded);
                return;
            }
            let message = v8::String::new(scope, &e.to_string()).unwrap();
            let exception = v8::Exception::error(scope, message);
            scope.throw_exception(exception);
        }
    }
}

/// Throw an `Error` with `message` and an own `code`, the shape node's C++
/// `THROW_ERR_*` helpers give (no `[CODE]` in the stack's first line).
fn throw_coded_error(scope: &mut v8::PinScope<'_, '_>, message: &str, code: &str) {
    let message = v8::String::new(scope, message).unwrap();
    let exception = v8::Exception::error(scope, message);
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
        let code_key = v8::String::new(scope, "code").unwrap();
        let code = v8::String::new(scope, code).unwrap();
        obj.create_data_property(scope, code_key.into(), code.into());
    }
    scope.throw_exception(exception);
}

/// Throw node's zstd codec error: libzstd's message with own `errno` then
/// `code` (lib/zlib.js `zlibOnError`).
fn throw_zstd_error(scope: &mut v8::PinScope<'_, '_>, error: &oam_core::zstd::ZstdError) {
    throw_zlib_coded(
        scope,
        &oam_core::zlib::ZlibError {
            code: error.code,
            errno: error.errno,
            message: error.message,
        },
    );
}

/// The zstd engine `handle` names, or a thrown Error when it is closed (the
/// shim never writes to a closed handle; node's binding CHECKs the same).
fn zstd_engine(
    scope: &mut v8::PinScope<'_, '_>,
    handle: u64,
) -> Option<std::sync::Arc<std::sync::Mutex<oam_core::zstd::ZstdHandle>>> {
    // Not `core_runtime!`: that macro's early `return;` only fits a `()` op.
    if let Err(e) = crate::ensure_core_runtime_in_scope(scope) {
        crate::throw_runtime_start_error(scope, &e);
        return None;
    }
    let Some(core) = scope.get_slot::<oam_core::CoreRuntime>() else {
        throw_type_error(scope, "internal: runtime not initialized");
        return None;
    };
    let streams = core.zlib_streams();
    let engine = oam_core::ops::zstd_handle(&streams, handle);
    if engine.is_none() {
        let message = v8::String::new(scope, &format!("zstd handle {handle} is closed")).unwrap();
        let exception = v8::Exception::error(scope, message);
        scope.throw_exception(exception);
    }
    engine
}

/// zstdHandleCreate(compress, params, pledgedSrcSize?, dictionary?,
/// rejectGarbageAfterEnd?) -> handle.
/// node's zstd binding `init()`. `params` is node's `initParamsArray` (a
/// Uint32Array indexed by parameter key, 0xFFFFFFFF for "not set"); each set
/// entry goes to libzstd as the int32 node's binding passes. The shim has
/// already validated the keys; `pledgedSrcSize` is the caller's value, read
/// here as node's binding reads it. A step libzstd refuses
/// throws node's `ERR_ZLIB_INITIALIZATION_FAILED` with node's message.
fn op_zstd_handle_create(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let compress = args.get(0).is_true();
    let mut params = Vec::new();
    if let Ok(array) = v8::Local::<v8::Uint32Array>::try_from(args.get(1)) {
        for index in 0..array.length() as u32 {
            let Some(value) = array.get_index(scope, index) else {
                continue;
            };
            let value = value.uint32_value(scope).unwrap_or(u32::MAX);
            if value != u32::MAX {
                params.push((index, value as i32));
            }
        }
    }
    // node v26.13.1's binding: undefined is "unknown"; anything else must be
    // a number (TypeError ERR_INVALID_ARG_TYPE), a safe integer (RangeError
    // ERR_OUT_OF_RANGE, which takes NaN, the infinities and fractions) and
    // not negative (RangeError ERR_OUT_OF_RANGE), each thrown as node's C++
    // THROW_ERR_* throws: the message alone, the code an own property.
    let pledged = args.get(2);
    let pledged = if pledged.is_undefined() {
        None
    } else {
        let refusal = if !pledged.is_number() {
            Some((
                true,
                "pledgedSrcSize must be a number",
                "ERR_INVALID_ARG_TYPE",
            ))
        } else {
            let size = pledged.number_value(scope).unwrap_or(f64::NAN);
            if !(size.is_finite() && size.trunc() == size && size.abs() <= 9_007_199_254_740_991.0)
            {
                Some((
                    false,
                    "pledgedSrcSize must be a safe integer",
                    "ERR_OUT_OF_RANGE",
                ))
            } else if size < 0.0 {
                Some((
                    false,
                    "pledgedSrcSize must be non-negative",
                    "ERR_OUT_OF_RANGE",
                ))
            } else {
                None
            }
        };
        if let Some((type_error, message, code)) = refusal {
            let message = v8::String::new(scope, message).unwrap();
            let exception = if type_error {
                v8::Exception::type_error(scope, message)
            } else {
                v8::Exception::range_error(scope, message)
            };
            if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
                let code_key = v8::String::new(scope, "code").unwrap();
                let code = v8::String::new(scope, code).unwrap();
                obj.create_data_property(scope, code_key.into(), code.into());
            }
            scope.throw_exception(exception);
            return;
        }
        Some(pledged.number_value(scope).unwrap_or(0.0) as u64)
    };
    let dictionary = arg_bytes(scope, &args, 3);
    let reject_garbage_after_end = args.get(4).is_true();
    let core = core_runtime!(scope);
    let streams = core.zlib_streams();
    let ids = core.body_ids();
    match oam_core::ops::zstd_handle_create(
        &streams,
        &ids,
        compress,
        pledged,
        dictionary.as_deref(),
        &params,
        reject_garbage_after_end,
    ) {
        Ok(handle) => {
            let value = v8::Number::new(scope, handle as f64);
            rv.set(value.into());
        }
        Err(message) => throw_coded_error(scope, message, "ERR_ZLIB_INITIALIZATION_FAILED"),
    }
}

/// zstdHandleWriteSync(handle, flush, input, outLen) -> Uint8Array: one
/// libzstd call on the isolate thread (node's `writeSync`), answered as
/// `oam_core::ops::zstd_write_result` lays it out. `input` is a new chunk
/// (copied into the handle once) or undefined to read on through the chunk
/// the handle holds, so node's once-per-output-window loop does not copy the
/// unconsumed rest of a large chunk on every call. A codec failure throws
/// node's coded zstd error.
fn op_zstd_handle_write_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let flush = args.get(1).int32_value(scope).unwrap_or(0);
    let input = arg_bytes(scope, &args, 2);
    let out_len = args.get(3).uint32_value(scope).unwrap_or(0) as usize;
    let Some(engine) = zstd_engine(scope, handle) else {
        return;
    };
    let result = {
        let mut engine = engine.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(input) = input {
            engine.set_input(input);
        }
        engine.write(flush, out_len)
    };
    match result {
        Ok((consumed, output)) => {
            let bytes = oam_core::ops::zstd_write_result(consumed, output);
            if let Some(value) = bytes_to_uint8array(scope, bytes) {
                rv.set(value);
            }
        }
        Err(error) => throw_zstd_error(scope, &error),
    }
}

/// zstdHandleWrite(handle, flush, input, outLen) -> Promise<Uint8Array>:
/// node's async `write()`, the libzstd call on the blocking pool. `input`
/// is as the sync form takes it. Resolves as the sync form returns; rejects
/// with node's coded zstd error.
fn op_zstd_handle_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let flush = args.get(1).int32_value(scope).unwrap_or(0);
    let input = arg_bytes(scope, &args, 2);
    let out_len = args.get(3).uint32_value(scope).unwrap_or(0) as usize;
    let Some(engine) = zstd_engine(scope, handle) else {
        return;
    };
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::zstd_handle_write(engine, flush, input, out_len),
    );
}

/// zstdHandleReset(handle) -> undefined | [message, errno, code]: node's
/// `reset()`, a new session on the same context. Returns the error node's
/// binding emits when it refuses -- a half-written frame, or libzstd -- which
/// the shim reports as node's binding does (an error on the stream), or
/// undefined.
fn op_zstd_handle_reset(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let Some(engine) = zstd_engine(scope, handle) else {
        return;
    };
    let result = engine.lock().unwrap_or_else(|e| e.into_inner()).reset();
    if let Err(error) = result
        && let (Some(message), Some(code)) = (
            v8::String::new(scope, error.message),
            v8::String::new(scope, error.code),
        )
    {
        let errno = v8::Integer::new(scope, error.errno);
        let failure =
            v8::Array::new_with_elements(scope, &[message.into(), errno.into(), code.into()]);
        rv.set(failure.into());
    }
}

fn op_url_parse_href(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(input) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "Invalid URL");
        return;
    };
    let base = args.get(1);
    let base = if base.is_null_or_undefined() {
        None
    } else {
        match base.to_string(scope).map(|s| s.to_rust_string_lossy(scope)) {
            Some(base) => Some(base),
            None => {
                throw_type_error(scope, "Invalid base URL");
                return;
            }
        }
    };
    // An input that does not parse leaves the return value `undefined`; it is
    // not a throw. The caller builds node's ERR_INVALID_URL, whose shape
    // differs between `new URL()` and the `href` setter and carries the input
    // and base as properties -- none of which a message thrown from here
    // could express.
    if let Ok(parsed) = ada_url::Url::parse(&input, base.as_deref())
        && let Some(s) = v8::String::new(scope, parsed.href())
    {
        rv.set(s.into());
    }
}

fn op_url_can_parse(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(input) = arg_string(scope, &args, 0) else {
        rv.set(v8::Boolean::new(scope, false).into());
        return;
    };
    let base = args.get(1);
    let base = if base.is_null_or_undefined() {
        None
    } else {
        match base.to_string(scope).map(|s| s.to_rust_string_lossy(scope)) {
            Some(base) => Some(base),
            None => {
                rv.set(v8::Boolean::new(scope, false).into());
                return;
            }
        }
    };
    let ok = ada_url::Url::can_parse(&input, base.as_deref());
    rv.set(v8::Boolean::new(scope, ok).into());
}

/// One URL component parsed straight from href (or from input + base, for
/// the fallback when a serialized href does not parse back), for the lazy
/// per-property accessor (`URL.prototype._part` in `js/node_compat.js`).
/// `part` is the component name the getter passes; an unknown name throws.
/// Keeps a single getter (`url.hostname`) to ONE string allocated by V8
/// instead of all eleven, at the price of a re-parse of the href (ada is
/// ~0.4 us per short URL): measured ~130 ms/20k for `new URL(u).hostname`
/// through the eager 11-string parse against ~32 ms/20k through this op.
fn op_url_part(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let (Some(href), Some(part)) = (arg_string(scope, &args, 0), arg_string(scope, &args, 2))
    else {
        throw_type_error(scope, "urlPart requires href, base and part");
        return;
    };
    let base = args.get(1);
    let base = if base.is_null_or_undefined() {
        None
    } else {
        match base.to_string(scope).map(|s| s.to_rust_string_lossy(scope)) {
            Some(base) => Some(base),
            None => {
                throw_type_error(scope, "Invalid base URL");
                return;
            }
        }
    };
    let Ok(parsed) = ada_url::Url::parse(&href, base.as_deref()) else {
        throw_type_error(scope, &format!("Invalid URL: {href}"));
        return;
    };
    let origin;
    let value: &str = match part.as_str() {
        "href" => parsed.href(),
        "protocol" => parsed.protocol(),
        "username" => parsed.username(),
        "password" => parsed.password(),
        "hostname" => parsed.hostname(),
        "port" => parsed.port(),
        "host" => parsed.host(),
        "pathname" => parsed.pathname(),
        "search" => parsed.search(),
        "hash" => parsed.hash(),
        "origin" => {
            origin = parsed.origin();
            &origin
        }
        other => {
            throw_type_error(scope, &format!("urlPart: unknown part '{other}'"));
            return;
        }
    };
    if let Some(s) = v8::String::new(scope, value) {
        rv.set(s.into());
    }
}

fn op_url_update(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let (Some(href), Some(part), Some(value)) = (
        arg_string(scope, &args, 0),
        arg_string(scope, &args, 1),
        arg_string(scope, &args, 2),
    ) else {
        throw_type_error(scope, "urlUpdate requires href, part, value");
        return;
    };
    match update_url(&href, &part, &value) {
        Ok(parsed) => return_url_array(scope, &mut rv, &parsed),
        Err(msg) => throw_type_error(scope, &msg),
    }
}

fn update_url(href: &str, part: &str, value: &str) -> Result<ada_url::Url, String> {
    let mut parsed = ada_url::Url::parse(href, None).map_err(|_| format!("Invalid URL: {href}"))?;
    match part {
        "__noop" => {}
        "protocol" => {
            let _ = parsed.set_protocol(value);
        }
        "username" => {
            let _ = parsed.set_username(Some(value));
        }
        "password" => {
            let _ = parsed.set_password(if value.is_empty() { None } else { Some(value) });
        }
        "host" => {
            let _ = parsed.set_host(Some(value));
        }
        "hostname" => {
            let _ = parsed.set_hostname(Some(value));
        }
        "port" => {
            let _ = parsed.set_port(if value.is_empty() { None } else { Some(value) });
        }
        "pathname" => {
            let _ = parsed.set_pathname(Some(value));
        }
        "search" => {
            if value.is_empty() {
                parsed.set_search(None);
            } else {
                parsed.set_search(Some(value));
            }
        }
        "hash" => {
            if value.is_empty() {
                parsed.set_hash(None);
            } else {
                parsed.set_hash(Some(value));
            }
        }
        other => return Err(format!("urlUpdate: unknown part '{other}'")),
    }
    Ok(parsed)
}

/// UTS #46 ToASCII. `""` on invalid input -- ada's contract, and Node's:
/// `internalBinding('encoding_binding').toASCII` is the same `ada::idna`
/// entry point, and `lib/url.js` treats the empty result as "hostname
/// spoofing attempt" and throws ERR_INVALID_URL.
fn op_idna_to_ascii(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let input = arg_string(scope, &args, 0).unwrap_or_default();
    if let Some(s) = v8::String::new(scope, &ada_url::Idna::ascii(&input)) {
        rv.set(s.into());
    }
}

/// UTS #46 ToUnicode. `""` on invalid input, matching ada and Node's
/// `url.domainToUnicode`.
fn op_idna_to_unicode(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let input = arg_string(scope, &args, 0).unwrap_or_default();
    if let Some(s) = v8::String::new(scope, &ada_url::Idna::unicode(&input)) {
        rv.set(s.into());
    }
}

/// Run a domain through the WHATWG *host parser* the way Node's
/// `url.domainToASCII` / `domainToUnicode` do: assign it as the hostname of a
/// throwaway special-scheme URL and read back what the parser made of it,
/// with `""` for a domain the setter rejects. This is deliberately NOT bare
/// UTS #46 -- host parsing also percent-decodes, stops at the first `/?#`,
/// and rejects forbidden host code points, so `'a/b'` is `'a'` and `'a:80'`
/// is `""` where bare ToASCII would hand both straight back.
fn domain_via_host_parser(input: &str) -> Option<String> {
    let mut url = ada_url::Url::parse("http://x", None).ok()?;
    url.set_hostname(Some(input)).ok()?;
    Some(url.hostname().to_owned())
}

fn op_url_domain_to_ascii(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let input = arg_string(scope, &args, 0).unwrap_or_default();
    let out = domain_via_host_parser(&input).unwrap_or_default();
    if let Some(s) = v8::String::new(scope, &out) {
        rv.set(s.into());
    }
}

fn op_url_domain_to_unicode(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let input = arg_string(scope, &args, 0).unwrap_or_default();
    let out = domain_via_host_parser(&input)
        .map(|host| ada_url::Idna::unicode(&host))
        .unwrap_or_default();
    if let Some(s) = v8::String::new(scope, &out) {
        rv.set(s.into());
    }
}

/// Read the current continuation frame (an immutable Map of
/// AsyncLocalStorage -> store, or undefined). V8 snapshots this value into
/// every promise reaction at creation and restores it when the reaction
/// runs — which is exactly AsyncLocalStorage's await semantics, for free.
fn op_get_continuation_data(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    rv.set(scope.get_continuation_preserved_embedder_data());
}

fn op_dispatch_microtask_throw(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    match crate::modules::dispatch_microtask_throw(scope, args.get(0)) {
        Ok(handled) => rv.set_bool(handled),
        Err(thrown) => {
            let thrown = v8::Local::new(scope, &thrown);
            scope.throw_exception(thrown);
        }
    }
}

fn op_set_continuation_data(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    scope.set_continuation_preserved_embedder_data(args.get(0));
}

// V8's Object::GetConstructorName reads the constructor from the object's MAP,
// which survives Object.setPrototypeOf(obj, null) -- so util.inspect can label a
// null-prototype object "[Foo: null prototype]" the way Node does (impossible
// from pure JS once the prototype chain is gone). Returns "" for non-objects.
fn op_get_constructor_name(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let value = args.get(0);
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(value) {
        let name = obj.get_constructor_name();
        rv.set(name.into());
    } else {
        let empty = v8::String::empty(scope);
        rv.set(empty.into());
    }
}

/// `promiseMarkAsHandled(promise)`: V8's `Promise::MarkAsHandled`, node's
/// `internalBinding('util').markPromiseAsHandled`. A promise so marked
/// that rejects is not reported as an unhandled rejection, and adding no
/// handler to it does not change that -- unlike `.catch(() => {})`, which
/// creates a derived promise and, on an already-reported rejection, fires
/// 'rejectionHandled'.
fn op_promise_mark_as_handled(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Ok(promise) = v8::Local::<v8::Promise>::try_from(args.get(0)) else {
        throw_type_error(scope, "promiseMarkAsHandled: argument must be a Promise");
        return;
    };
    promise.mark_as_handled();
}

fn op_make_require(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(filename) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "createRequire requires a filename or file URL");
        return;
    };
    if let Some(require) = crate::cjs::make_require(scope, &filename) {
        rv.set(require.into());
    }
}

/// node:module's `Module._cache`: the same object every `require.cache` is.
fn op_require_cache(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(cache) = crate::cjs::require_cache(scope) {
        rv.set(cache.into());
    }
}

// ------------------------------------------------------------ fs sync ops

fn op_fs_read_file_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Read,
        "readFileSync requires a path",
    ) else {
        return;
    };
    // Always raw bytes: encodings decode JS-side via Buffer#toString, so
    // 'base64'/'hex'/'latin1' behave instead of utf8-lossy garbage.
    match oam_core::read_whole_file(path.os()) {
        Ok(bytes) => {
            if let Some(value) = bytes_to_uint8array(scope, bytes) {
                rv.set(value);
            }
        }
        Err(e) => throw_whole_file_error(scope, oam_core::FsSite::ReadFile, &path, &e),
    }
}

fn op_fs_read_file_utf8_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Read,
        "readFileSync requires a path",
    ) else {
        return;
    };
    match oam_core::read_whole_file(path.os()) {
        Ok(bytes) => {
            if let Some(s) = v8::String::new_from_utf8(scope, &bytes, v8::NewStringType::Normal) {
                rv.set(s.into());
            }
        }
        Err(e) => throw_whole_file_error(scope, oam_core::FsSite::ReadFile, &path, &e),
    }
}

fn op_fs_write_file_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "writeFileSync requires a path",
    ) else {
        return;
    };
    let Some(bytes) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "writeFileSync requires data");
        return;
    };
    let append = args.get(2).is_true();
    let mode = open_mode_arg(scope, &args, 3);
    let result = oam_core::write_whole_file(path.os(), &bytes, append, mode);
    oam_loader::default_fs_layout_changed();
    if let Err(e) = result {
        let site = if append {
            oam_core::FsSite::AppendFile
        } else {
            oam_core::FsSite::WriteFile
        };
        throw_whole_file_error(scope, site, &path, &e);
    }
}

/// `fsOsPathOf(path)`: the path node's fs binding hands the OS for `path`
/// (`oam_core::fs_os_path`: on Windows resolved against the process's real
/// cwd and `\\?\`-prefixed, elsewhere `path`). For the messages node renders
/// with the namespaced path, prefix and all (cpSync's, loadEnvFile's).
fn op_fs_os_path_of(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_string(scope, &args, 0).unwrap_or_default();
    if let Some(value) = v8::String::new(scope, &oam_core::fs_os_path(&path)) {
        rv.set(value.into());
    }
}

/// `fsShownPathOf(path)`: the path node's fs errors name for `path`
/// (`oam_core::fs_error_path`: the OS path with the prefix taken off). The
/// errors built in JS use it, so they name the real cwd as the native ops'
/// errors do, never a patched `process.cwd`.
fn op_fs_shown_path_of(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let path = arg_string(scope, &args, 0).unwrap_or_default();
    if let Some(value) = v8::String::new(scope, &oam_core::fs_error_path(&path)) {
        rv.set(value.into());
    }
}

fn op_fs_exists_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = arg_string(scope, &args, 0) else {
        rv.set_bool(false);
        return;
    };
    let Some(path) = fs_path_of(scope, path, FsAccess::Read) else {
        return;
    };
    rv.set_bool(std::path::Path::new(path.os()).exists());
}

fn op_fs_stat_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Read, "statSync requires a path")
    else {
        return;
    };
    let lstat = args.get(1).is_true();
    // args[3]: the Float64Array the stat is written into and returned.
    let Some(values) = stat_values_arg(scope, &args, 3) else {
        return;
    };
    // statSync / lstatSync's `throwIfNoEntry`, passed as the caller gave
    // it: as in node's binding only `false` itself turns the throw off, and
    // then only for a path that is not there, which answers undefined
    // (#392): ENOENT, and for statSync alone ENOTDIR (a path under a file).
    // node's Stat binding spares both, its LStat binding ENOENT only
    // (is_uv_error_except_no_entry_dir vs is_uv_error_except_no_entry,
    // src/node_file.cc), so lstatSync('<file>/x', { throwIfNoEntry: false })
    // still throws ENOTDIR on POSIX. Returning undefined
    // here rather than catching in JS spares the existence check the error
    // object and its stack, which is the point of the option.
    let no_throw_if_no_entry = args.get(2).is_false();
    match oam_core::ops::stat_path_record(path.os(), lstat) {
        Ok(record) => return_stat_record(scope, &mut rv, values, &record),
        Err(e)
            if no_throw_if_no_entry
                && match oam_core::node_error_code(&e) {
                    "ENOENT" => true,
                    "ENOTDIR" => !lstat,
                    _ => false,
                } =>
        {
            rv.set_undefined();
        }
        Err(e) => throw_node_error(scope, if lstat { "lstat" } else { "stat" }, &path, &e),
    }
}

/// `__oam.node.fsWatchStart(path, recursive, shown) -> handle`: start an
/// `fs.watch` watcher. Throws node's error for a path that cannot be watched
/// -- syscall `watch`, naming the path as the caller gave it (`shown`), which
/// is how libuv's error reaches node's `FSWatcher` (`ENOENT: no such file or
/// directory, watch 'nope'`, v22.22.2) -- and, at inotify's watch limit,
/// node's own ENOSPC message.
fn op_fs_watch_start(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Read,
        "fsWatchStart requires a path",
    ) else {
        return;
    };
    let recursive = args.get(1).is_true();
    let shown = arg_string(scope, &args, 2).unwrap_or_else(|| path.shown().into_owned());
    let registry = core_runtime!(scope).fs_watches();
    match oam_core::fs_watch::start(&registry, path.os(), recursive) {
        Ok(handle) => rv.set_double(handle as f64),
        Err(oam_core::fs_watch::WatchStartError::Io(e)) => {
            throw_node_error_as_passed(scope, "watch", &shown, &e)
        }
        Err(oam_core::fs_watch::WatchStartError::LimitReached) => {
            let e = std::io::Error::from_raw_os_error(28);
            let message = format!(
                "ENOSPC: System limit for number of file watchers reached, watch '{shown}'"
            );
            throw_system_error(scope, "ENOSPC", &message, "watch", Some(&shown), &e);
        }
    }
}

/// `__oam.node.fsWatchNext(handle, callback)`: the watcher's parked read.
/// `callback(err, event)` is called from the event loop with the next event
/// (a Uint8Array framed by `oam_core::fs_watch::encode`), with no event once
/// the watcher is closed, or with the error the watch failed with -- a
/// callback, not a promise, so each event is its own top-level callback as
/// node's FSEvent `onchange` is (see `crate::ops::spawn_handle_callback_op`).
/// Filed under the watcher's handle key so an unref'd watcher does not keep
/// the process alive (node's `persistent: false` / `watcher.unref()`).
fn op_fs_watch_next(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let Ok(callback) = v8::Local::<v8::Function>::try_from(args.get(1)) else {
        throw_type_error(scope, "fsWatchNext requires a callback");
        return;
    };
    let registry = core_runtime!(scope).fs_watches();
    crate::ops::spawn_handle_callback_op(
        scope,
        oam_core::HandleKey::FsWatch(handle),
        oam_core::fs_watch::next(&registry, handle),
        callback,
    );
}

/// `__oam.node.fsWatchClose(handle)`: stop the OS watch; the parked read
/// settles empty.
fn op_fs_watch_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let registry = core_runtime!(scope).fs_watches();
    oam_core::fs_watch::close(&registry, handle);
    core_runtime_mut!(scope).forget_handle(oam_core::HandleKey::FsWatch(handle));
}

/// `__oam.node.fsWatchSetRef(handle, referenced)`: `watcher.ref()` /
/// `watcher.unref()`. The watch keeps running either way; only whether its
/// parked read holds the event loop open changes.
fn op_fs_watch_set_ref(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = handle_id_arg(scope, &args, 0);
    let referenced = args.get(1).boolean_value(scope);
    core_runtime_mut!(scope).set_handle_ref(oam_core::HandleKey::FsWatch(handle), referenced);
}

fn op_fs_statfs_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Read,
        "statfsSync requires a path",
    ) else {
        return;
    };
    match oam_core::ops::statfs_json(path.os()) {
        Ok(json) => return_json(scope, &mut rv, &json),
        Err(e) => throw_node_error(scope, "statfs", &path, &e),
    }
}

fn op_fs_readdir_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // args[1]: the file system's own order, for opendir's Dir (see
    // oam_core::ops::read_dir_listing).
    let raw = args.get(1).is_true();
    // args[2]: with `raw`, a failure names the path, as the directory a
    // recursive Dir descends into is opened by node's sync binding with its
    // path (`ENOENT: ..., opendir '<dir>'`), where opendirSync's own open is
    // not (#286).
    let named = args.get(2).is_true();
    let Some(path) = scandir_path_arg(scope, &args, raw, "readdirSync requires a path") else {
        return;
    };
    match oam_core::ops::read_dir_listing(path.os(), raw) {
        Ok(listing) => {
            if let Some(value) = listing_value(scope, &listing) {
                rv.set(value);
            }
        }
        Err(e) if raw && named => throw_node_error(scope, "opendir", &path, &e),
        // node's opendirSync names its syscall and no path (`ENOTDIR: not a
        // directory, opendir`), on every platform; opendir and
        // fs.promises.opendir name the path too.
        Err(e) if raw => {
            let code = node_error_code(&e);
            let message = oam_core::node_error_message_fd(code, "opendir", &e);
            throw_system_error(scope, code, &message, "opendir", None, &e);
        }
        Err(e) => throw_node_error(scope, "scandir", &path, &e),
    }
}

/// fsMkdirSync(path, recursive, mode) -> the first directory a recursive
/// call made, or undefined.
fn op_fs_mkdir_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "mkdirSync requires a path",
    ) else {
        return;
    };
    let recursive = args.get(1).is_true();
    let mode = dir_mode_arg(scope, &args, 2);
    let result = oam_core::make_dir(path.os(), mode, recursive, false);
    oam_loader::default_fs_layout_changed();
    match result {
        // The first directory a recursive call made, as node returns it.
        Ok(Some(first)) => {
            if let Some(first) = v8::String::new(scope, &first) {
                rv.set(first.into());
            }
        }
        Ok(None) => {}
        // The synchronous form names the path asked for, whichever
        // component it was that failed.
        Err(failure) => throw_fs_error(
            scope,
            oam_core::FsSite::Mkdir { recursive },
            "mkdir",
            &path,
            &failure.error,
        ),
    }
}

/// The `mode` of a mkdir, as the shim hands it over (already through node's
/// parseFileMode); 0o777, node's default, for anything else.
fn dir_mode_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> u32 {
    let value = args.get(index);
    if value.is_number() {
        value.uint32_value(scope).unwrap_or(0o777)
    } else {
        0o777
    }
}

fn op_fs_rm_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "rmSync requires a path") else {
        return;
    };
    let recursive = args.get(1).is_true();
    let force = args.get(2).is_true();
    let result = oam_core::remove_path(path.os(), recursive);
    oam_loader::default_fs_layout_changed();
    match result {
        Ok(()) => {}
        Err(e) if force && e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => throw_node_error(scope, "rm", &path, &e),
    }
}

fn op_fs_rename_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let (Some(from), Some(to)) = (arg_string(scope, &args, 0), arg_string(scope, &args, 1)) else {
        throw_type_error(scope, "renameSync requires from and to paths");
        return;
    };
    let Some(from) = fs_path_of(scope, from, FsAccess::Write) else {
        return;
    };
    let Some(to) = fs_path_of(scope, to, FsAccess::Write) else {
        return;
    };
    let result = std::fs::rename(&from, &to);
    oam_loader::default_fs_layout_changed();
    if let Err(e) = result {
        let (path, dest) = (from.shown(), to.shown());
        throw_node_error_dest(scope, "rename", &path, &dest, &e);
    }
}

fn op_fs_copy_file_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let (Some(from), Some(to)) = (arg_string(scope, &args, 0), arg_string(scope, &args, 1)) else {
        throw_type_error(scope, "copyFileSync requires from and to paths");
        return;
    };
    // The COPYFILE_* bits, checked in JS (copyFileMode).
    let copy_mode = args.get(2).uint32_value(scope).unwrap_or(0);
    let Some(from) = fs_path_of(scope, from, FsAccess::Read) else {
        return;
    };
    let Some(to) = fs_path_of(scope, to, FsAccess::Write) else {
        return;
    };
    let result = oam_core::copy_file(&from, &to, copy_mode);
    oam_loader::default_fs_layout_changed();
    if let Err(e) = result {
        let (path, dest) = (from.shown(), to.shown());
        throw_node_error_dest(scope, "copyfile", &path, &dest, &e);
    }
}

fn op_fs_unlink_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "unlinkSync requires a path",
    ) else {
        return;
    };
    let result = oam_core::unlink_path(path.as_ref());
    oam_loader::default_fs_layout_changed();
    if let Err(e) = result {
        throw_node_error(scope, "unlink", &path, &e);
    }
}

fn op_fs_access_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Read,
        "accessSync requires a path",
    ) else {
        return;
    };
    let mode = args.get(1).int32_value(scope).unwrap_or(0);
    match oam_core::check_access(&path, mode) {
        Ok(()) => {}
        Err((code, message, errno, win_error)) => {
            // EPERM/EACCES with the path attached, same shape as
            // throw_node_error but with the access-specific code: errno
            // FIRST, then code, syscall, path, as node orders them (errno
            // was set last, after path).
            let message_v8 = v8::String::new(scope, &message)
                .unwrap_or_else(|| v8::String::new(scope, &code).unwrap());
            let exception = v8::Exception::error(scope, message_v8);
            if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
                if let Some(errno) = errno
                    && let Some(key) = v8::String::new(scope, "errno")
                {
                    let value = v8::Integer::new(scope, errno);
                    obj.set(scope, key.into(), value.into());
                }
                let shown = path.shown();
                let props: [(&str, &str); 3] =
                    [("code", &code), ("syscall", "access"), ("path", &shown)];
                for (name, value) in props {
                    let key = v8::String::new(scope, name).unwrap();
                    if let Some(value) = v8::String::new(scope, value) {
                        obj.set(scope, key.into(), value.into());
                    }
                }
                keep_win32_code(scope, obj, win_error);
            }
            scope.throw_exception(exception);
        }
    }
}

fn op_fs_realpath_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Read,
        "realpathSync requires a path",
    ) else {
        return;
    };
    match std::fs::canonicalize(&path) {
        Ok(real) => {
            let text = oam_core::strip_unc_prefix(&real);
            if let Some(value) = v8::String::new(scope, &text) {
                rv.set(value.into());
            }
        }
        Err(e) => throw_node_error(scope, "realpath", &path, &e),
    }
}

// ----------------------------------------------------------- fs async ops

fn op_fs_read_file(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Read, "readFile requires a path")
    else {
        return;
    };
    // Always raw bytes; encodings decode JS-side (see the sync twin).
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_read_file(path));
}

fn op_fs_write_file(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "writeFile requires a path",
    ) else {
        return;
    };
    let Some(bytes) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "writeFile requires data");
        return;
    };
    let append = args.get(2).is_true();
    let mode = open_mode_arg(scope, &args, 3);
    crate::ops::spawn_fs_layout_op(
        scope,
        &mut rv,
        oam_core::ops::fs_write_file(path, bytes, append, mode),
    );
}

fn op_fs_stat(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Read, "stat requires a path") else {
        return;
    };
    let lstat = args.get(1).is_true();
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_stat(path, lstat));
}

fn op_fs_fstat(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let files = core_runtime!(scope).sync_files();
    let Some(file) = registered_fd(scope, &files, fd, "fstat") else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_fstat(file));
}

// --------------------------------------------------------- fd-based fs ops
//
// fsync / fdatasync / ftruncate / fchmod / fchown / futimes, async and sync.
// All exempt-by-capability in `permission_audit`: the fd can only have come
// from an `open` that was checked, and there is no path here to re-check.

/// A descriptor argument as the fd table keys it -- and ONLY the fd table:
/// descriptors are numbered there (`oam_core::FileState`, lowest free first)
/// and not from the shared id counter, so the same number may be a live
/// socket's, body's or child's id. Every op that takes one resolves it with
/// `registered_file` / `close_descriptor` and nothing else, and no socket,
/// body or child op takes one, so neither kind can be reached through the
/// other's number. node's binding takes an
/// int32 descriptor, and a negative, fractional or out-of-range number is no
/// descriptor at all: it reaches the table as [`NO_FD`], which nothing holds or
/// adopts, so the op fails EBADF. A saturating `as u64` cast turned -1 and
/// -2147483648 into 0 -- the inherited stdin -- so `writeFileSync(-1, 'x')`
/// wrote to stdin where node fails EBADF.
fn fd_arg(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<'_, v8::Value>) -> u64 {
    match value.number_value(scope) {
        Some(n) if n >= 0.0 && n <= f64::from(i32::MAX) && n.fract() == 0.0 => n as u64,
        _ => NO_FD,
    }
}

/// The descriptor [`fd_arg`] gives a value that is not one.
const NO_FD: u64 = u64::MAX;

/// Resolve an fd to its shared handle (see `oam_core::OpenFile`), adopting a
/// descriptor the parent passed in. Throws EBADF and returns None when the fd
/// is not open. The registry lock is held only for the lookup, never for the
/// op's IO, so a slow descriptor stalls nothing else -- and nothing is taken
/// out of the table, so concurrent ops on one descriptor all find it.
///
/// The registry comes in as a parameter rather than from `core_runtime!`: that
/// macro expands to a bare `return;`, which only compiles inside a function
/// returning `()`. The op callbacks do; this does not.
fn registered_fd(
    scope: &mut v8::PinScope<'_, '_>,
    files: &oam_core::SyncFileRegistry,
    fd: u64,
    syscall: &str,
) -> Option<oam_core::OpenFile> {
    let file = oam_core::registered_file(files, fd);
    if file.is_none() {
        throw_ebadf(scope, syscall);
    }
    file
}

/// Run a synchronous fd operation, throwing on failure.
fn with_registered_fd<F>(scope: &mut v8::PinScope<'_, '_>, fd: u64, syscall: &str, action: F)
where
    F: FnOnce(&std::fs::File) -> std::io::Result<()>,
{
    let files = core_runtime!(scope).sync_files();
    let Some(file) = registered_fd(scope, &files, fd, syscall) else {
        return;
    };
    if let Err(e) = action(&file) {
        throw_fd_op_error(scope, syscall, &e);
    }
}

/// atime/mtime as milliseconds since the epoch. The JS layer already turned
/// numbers, Dates and numeric strings into plain numbers.
fn utime_args(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    first: i32,
) -> (f64, f64) {
    let atime = args.get(first).number_value(scope).unwrap_or(0.0);
    let mtime = args.get(first + 1).number_value(scope).unwrap_or(0.0);
    (atime, mtime)
}

fn op_fs_fsync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let files = core_runtime!(scope).sync_files();
    let Some(file) = registered_fd(scope, &files, fd, "fsync") else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_fsync(file, false));
}

fn op_fs_fdatasync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let files = core_runtime!(scope).sync_files();
    let Some(file) = registered_fd(scope, &files, fd, "fdatasync") else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_fsync(file, true));
}

fn op_fs_ftruncate(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let len = args.get(1).integer_value(scope).unwrap_or(0).max(0) as u64;
    let files = core_runtime!(scope).sync_files();
    let Some(file) = registered_fd(scope, &files, fd, "ftruncate") else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_ftruncate(file, len));
}

fn op_fs_fchmod(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let mode = args.get(1).uint32_value(scope).unwrap_or(0o644);
    let files = core_runtime!(scope).sync_files();
    let Some(file) = registered_fd(scope, &files, fd, "fchmod") else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_fchmod(file, mode));
}

fn op_fs_fchown(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let uid = args.get(1).uint32_value(scope).unwrap_or(0);
    let gid = args.get(2).uint32_value(scope).unwrap_or(0);
    let files = core_runtime!(scope).sync_files();
    let Some(file) = registered_fd(scope, &files, fd, "fchown") else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_fchown(file, uid, gid));
}

fn op_fs_futimes(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let (atime, mtime) = utime_args(scope, &args, 1);
    let files = core_runtime!(scope).sync_files();
    let Some(file) = registered_fd(scope, &files, fd, "futime") else {
        return;
    };
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::fs_futimes(file, atime, mtime),
    );
}

fn op_fs_fsync_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    with_registered_fd(scope, fd, "fsync", |file| file.sync_all());
}

fn op_fs_fdatasync_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    with_registered_fd(scope, fd, "fdatasync", |file| file.sync_data());
}

fn op_fs_ftruncate_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let len = args.get(1).integer_value(scope).unwrap_or(0).max(0) as u64;
    with_registered_fd(scope, fd, "ftruncate", |file| file.set_len(len));
}

fn op_fs_fchmod_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let mode = args.get(1).uint32_value(scope).unwrap_or(0o644);
    with_registered_fd(scope, fd, "fchmod", |file| {
        oam_core::ops::fs_fchmod_sync(file, mode)
    });
}

fn op_fs_fchown_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let uid = args.get(1).uint32_value(scope).unwrap_or(0);
    let gid = args.get(2).uint32_value(scope).unwrap_or(0);
    with_registered_fd(scope, fd, "fchown", |file| {
        oam_core::ops::fs_fchown_sync(file, uid, gid)
    });
}

fn op_fs_futimes_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let (atime, mtime) = utime_args(scope, &args, 1);
    with_registered_fd(scope, fd, "futime", |file| {
        oam_core::ops::fs_futimes_sync(file, atime, mtime)
    });
}

// ------------------------------------------- path-based ownership / time ops
//
// chown / lchown / utimes / lutimes / lchmod. These NAME a path, so unlike the
// fd family they are not exempt-by-capability -- every one takes a write check.
// `lchown` and `lutimes` act on the link itself, which is the whole point of
// their existence, so the check is on the link path as written.

/// uid/gid pair. node passes -1 through unsigned to mean "leave unchanged".
fn chown_args(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
) -> (u32, u32) {
    let uid = args.get(1).uint32_value(scope).unwrap_or(u32::MAX);
    let gid = args.get(2).uint32_value(scope).unwrap_or(u32::MAX);
    (uid, gid)
}

fn op_fs_chown(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "chown requires a path") else {
        return;
    };
    let (uid, gid) = chown_args(scope, &args);
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::fs_chown(path, uid, gid, true),
    );
}

fn op_fs_lchown(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "lchown requires a path") else {
        return;
    };
    let (uid, gid) = chown_args(scope, &args);
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::fs_chown(path, uid, gid, false),
    );
}

fn op_fs_utimes(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "utimes requires a path") else {
        return;
    };
    let (atime, mtime) = utime_args(scope, &args, 1);
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::fs_utimes(path, atime, mtime, true),
    );
}

fn op_fs_lutimes(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "lutimes requires a path")
    else {
        return;
    };
    let (atime, mtime) = utime_args(scope, &args, 1);
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::fs_utimes(path, atime, mtime, false),
    );
}

fn op_fs_lchmod(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "lchmod requires a path") else {
        return;
    };
    let mode = args.get(1).uint32_value(scope).unwrap_or(0o644);
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_lchmod(path, mode));
}

fn op_fs_chown_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "chownSync requires a path",
    ) else {
        return;
    };
    let (uid, gid) = chown_args(scope, &args);
    if let Err(e) = oam_core::ops::fs_chown_sync(path.os(), uid, gid, true) {
        throw_node_error(scope, "chown", &path, &e);
    }
}

fn op_fs_lchown_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "lchownSync requires a path",
    ) else {
        return;
    };
    let (uid, gid) = chown_args(scope, &args);
    if let Err(e) = oam_core::ops::fs_chown_sync(path.os(), uid, gid, false) {
        throw_node_error(scope, "lchown", &path, &e);
    }
}

fn op_fs_utimes_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "utimesSync requires a path",
    ) else {
        return;
    };
    let (atime, mtime) = utime_args(scope, &args, 1);
    // node reports the SINGULAR `utime` here, not `utimes`.
    if let Err(e) = oam_core::ops::fs_utimes_sync(path.os(), atime, mtime, true) {
        throw_node_error(scope, "utime", &path, &e);
    }
}

fn op_fs_lutimes_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "lutimesSync requires a path",
    ) else {
        return;
    };
    let (atime, mtime) = utime_args(scope, &args, 1);
    if let Err(e) = oam_core::ops::fs_utimes_sync(path.os(), atime, mtime, false) {
        throw_node_error(scope, "lutime", &path, &e);
    }
}

fn op_fs_lchmod_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "lchmodSync requires a path",
    ) else {
        return;
    };
    let mode = args.get(1).uint32_value(scope).unwrap_or(0o644);
    if let Err(e) = oam_core::ops::fs_lchmod_sync(path.os(), mode) {
        throw_node_error(scope, "lchmod", &path, &e);
    }
}

fn op_fs_statfs(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Read, "statfs requires a path") else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_statfs(path));
}

fn op_fs_readdir(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let raw = args.get(1).is_true();
    let Some(path) = scandir_path_arg(scope, &args, raw, "readdir requires a path") else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_readdir(path, raw));
}

fn op_fs_mkdir(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "mkdir requires a path") else {
        return;
    };
    let recursive = args.get(1).is_true();
    let mode = dir_mode_arg(scope, &args, 2);
    crate::ops::spawn_fs_layout_op(
        scope,
        &mut rv,
        oam_core::ops::fs_mkdir(path, recursive, mode),
    );
}

fn op_fs_rm(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "rm requires a path") else {
        return;
    };
    let recursive = args.get(1).is_true();
    let force = args.get(2).is_true();
    crate::ops::spawn_fs_layout_op(scope, &mut rv, oam_core::ops::fs_rm(path, recursive, force));
}

fn op_fs_rename(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let (Some(from), Some(to)) = (arg_string(scope, &args, 0), arg_string(scope, &args, 1)) else {
        throw_type_error(scope, "rename requires from and to paths");
        return;
    };
    let Some(from) = fs_path_of(scope, from, FsAccess::Write) else {
        return;
    };
    let Some(to) = fs_path_of(scope, to, FsAccess::Write) else {
        return;
    };
    crate::ops::spawn_fs_layout_op(scope, &mut rv, oam_core::ops::fs_rename(from, to));
}

fn op_fs_copy_file(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let (Some(from), Some(to)) = (arg_string(scope, &args, 0), arg_string(scope, &args, 1)) else {
        throw_type_error(scope, "copyFile requires from and to paths");
        return;
    };
    // The COPYFILE_* bits, checked in JS (copyFileMode).
    let copy_mode = args.get(2).uint32_value(scope).unwrap_or(0);
    let Some(from) = fs_path_of(scope, from, FsAccess::Read) else {
        return;
    };
    let Some(to) = fs_path_of(scope, to, FsAccess::Write) else {
        return;
    };
    crate::ops::spawn_fs_layout_op(
        scope,
        &mut rv,
        oam_core::ops::fs_copy_file(from, to, copy_mode),
    );
}

fn op_fs_unlink(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "unlink requires a path") else {
        return;
    };
    crate::ops::spawn_fs_layout_op(scope, &mut rv, oam_core::ops::fs_unlink(path));
}

fn op_fs_access(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Read, "access requires a path") else {
        return;
    };
    let mode = args.get(1).int32_value(scope).unwrap_or(0);
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_access(path, mode));
}

fn op_fs_realpath(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Read, "realpath requires a path")
    else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_realpath(path));
}

fn op_fs_mkdtemp(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let prefix = arg_string(scope, &args, 0).unwrap_or_default();
    // As in the sync twin: the template is checked, and that same template
    // goes to the op.
    let template = oam_core::mkdtemp_template(&prefix);
    if !check_fs_as_given(scope, &template, FsAccess::Write) {
        return;
    }
    crate::ops::spawn_fs_layout_op(scope, &mut rv, oam_core::ops::fs_mkdtemp(template));
}

fn op_fs_symlink(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(target) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "symlink requires a target");
        return;
    };
    let Some(link) = arg_string(scope, &args, 1) else {
        throw_type_error(scope, "symlink requires a path");
        return;
    };
    let kind = oam_core::SymlinkType::from_arg(arg_string(scope, &args, 2).as_deref());
    // With no type, node's callback and promise forms stat the probe and
    // fall back to a file link on any failure, a refused read included: no
    // error, and nothing learnt about a path the read grant refuses. A type
    // given is used as it is, with no probe.
    #[cfg(windows)]
    let probe = (kind == oam_core::SymlinkType::Probe)
        .then(|| oam_core::FsPath::new(oam_core::symlink_probe_path(&link, &target)))
        .filter(|probe| get_permissions(scope).check_read_path(probe).is_ok());
    #[cfg(not(windows))]
    let probe = None;
    let stored = oam_core::symlink_stored_target(&link, &target, kind);
    let Some(path) = fs_path_of(scope, link, FsAccess::Write) else {
        return;
    };
    crate::ops::spawn_fs_layout_op(
        scope,
        &mut rv,
        oam_core::ops::fs_symlink(stored, kind, probe, path),
    );
}

fn op_fs_readlink(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Read, "readlink requires a path")
    else {
        return;
    };
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_readlink(path));
}

/// The existing path of a hard link, checked for read AND write, as node's
/// binding checks a link's source: the new name is the same file, so it is
/// written through whatever grant covers the new name's directory, and a
/// read grant alone on the source must not become a write to it.
fn fs_link_source(scope: &mut v8::PinScope<'_, '_>, existing: String) -> Option<oam_core::FsPath> {
    let existing = fs_path_of(scope, existing, FsAccess::Read)?;
    fs_path_checked(scope, existing, FsAccess::Write)
}

fn op_fs_link(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(existing) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "link requires an existing path");
        return;
    };
    let Some(new_path) = arg_string(scope, &args, 1) else {
        throw_type_error(scope, "link requires a new path");
        return;
    };
    let Some(existing) = fs_link_source(scope, existing) else {
        return;
    };
    let Some(new_path) = fs_path_of(scope, new_path, FsAccess::Write) else {
        return;
    };
    crate::ops::spawn_fs_layout_op(scope, &mut rv, oam_core::ops::fs_link(existing, new_path));
}

fn op_fs_chmod(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(scope, &args, 0, FsAccess::Write, "chmod requires a path") else {
        return;
    };
    let mode = args.get(1).uint32_value(scope).unwrap_or(0o644);
    crate::ops::spawn_threadpool_op(scope, &mut rv, oam_core::ops::fs_chmod(path, mode));
}

fn op_fs_symlink_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(target) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "symlinkSync requires a target");
        return;
    };
    let Some(link) = arg_string(scope, &args, 1) else {
        throw_type_error(scope, "symlinkSync requires a path");
        return;
    };
    let kind = oam_core::SymlinkType::from_arg(arg_string(scope, &args, 2).as_deref());
    // With no type, node's symlinkSync picks a directory or a file link with
    // `statSync(path.resolve(link, '..', target), { throwIfNoEntry: false })`
    // before anything else: the target is taken relative to the link's
    // parent, the read grant is checked on it, and a failure other than
    // ENOENT or ENOTDIR is thrown as that stat's error. A type given is used
    // as it is, with no probe: `dir` and `junction` make a directory link
    // even to a target that is not there yet.
    #[cfg(windows)]
    let is_dir = match kind {
        oam_core::SymlinkType::File => false,
        oam_core::SymlinkType::Dir | oam_core::SymlinkType::Junction => true,
        oam_core::SymlinkType::Probe => {
            let probe = oam_core::symlink_probe_path(&link, &target);
            let Some(probe) = fs_path_of(scope, probe, FsAccess::Read) else {
                return;
            };
            match std::fs::metadata(&probe) {
                Ok(meta) => meta.is_dir(),
                Err(e) if matches!(oam_core::node_error_code(&e), "ENOENT" | "ENOTDIR") => false,
                Err(e) => {
                    throw_node_error(scope, "stat", &probe, &e);
                    return;
                }
            }
        }
    };
    let target = oam_core::symlink_stored_target(&link, &target, kind);
    let Some(path) = fs_path_of(scope, link, FsAccess::Write) else {
        return;
    };
    #[cfg(windows)]
    let result = if is_dir {
        std::os::windows::fs::symlink_dir(&*target, &path)
    } else {
        std::os::windows::fs::symlink_file(&*target, &path)
    };
    #[cfg(not(windows))]
    let result = std::os::unix::fs::symlink(&*target, &path);
    oam_loader::default_fs_layout_changed();
    if let Err(e) = result {
        // The target as stored, strip-only, and the link's own path.
        let shown = oam_core::fs_shown_path(&target);
        throw_node_error_dest(scope, "symlink", &shown, &path.shown(), &e);
    }
}

fn op_fs_readlink_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Read,
        "readlinkSync requires a path",
    ) else {
        return;
    };
    match std::fs::read_link(&path) {
        Ok(target) => {
            let text = oam_core::strip_unc_prefix(&target);
            if let Some(value) = v8::String::new(scope, &text) {
                rv.set(value.into());
            }
        }
        Err(e) => throw_fs_error(scope, oam_core::FsSite::Readlink, "readlink", &path, &e),
    }
}

fn op_fs_link_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(existing) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "linkSync requires an existing path");
        return;
    };
    let Some(new_path) = arg_string(scope, &args, 1) else {
        throw_type_error(scope, "linkSync requires a new path");
        return;
    };
    let Some(existing) = fs_link_source(scope, existing) else {
        return;
    };
    let Some(new_path) = fs_path_of(scope, new_path, FsAccess::Write) else {
        return;
    };
    let result = std::fs::hard_link(&existing, &new_path);
    oam_loader::default_fs_layout_changed();
    if let Err(e) = result {
        let path = existing.shown();
        throw_node_error_dest(scope, "link", &path, &new_path.shown(), &e);
    }
}

fn op_fs_chmod_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = fs_path_arg(
        scope,
        &args,
        0,
        FsAccess::Write,
        "chmodSync requires a path",
    ) else {
        return;
    };
    let mode = args.get(1).uint32_value(scope).unwrap_or(0o644);
    if let Err(e) = oam_core::chmod_path(&path, mode) {
        throw_node_error(scope, "chmod", &path, &e);
    }
}

fn op_fs_mkdtemp_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let prefix = arg_string(scope, &args, 0).unwrap_or_default();
    // node's binding checks write permission on the template it hands libuv
    // (prefix + XXXXXX, unresolved): the directory is created beside it.
    let template = oam_core::mkdtemp_template(&prefix);
    if !check_fs_as_given(scope, &template, FsAccess::Write) {
        return;
    }
    let result = oam_core::mkdtemp(&template);
    oam_loader::default_fs_layout_changed();
    match result {
        Ok(dir) => {
            if let Some(value) = v8::String::new(scope, &dir) {
                rv.set(value.into());
            }
        }
        // node's sync error names the template on every platform, never
        // the name mkdtemp(3) last tried (see `oam_core::mkdtemp`).
        Err((e, _)) => throw_node_error_as_passed(scope, "mkdtemp", &template, &e),
    }
}

// ---------------------------------------------------------- fs stream ops

/// The path of an open, checked for every grant the open needs: the read
/// grant unless it is write-only (`OpenFlags::reads`), and the write grant
/// unless it can only read (`OpenFlags::writes`) -- both, for an open that
/// reads and writes. node's order: read, then write. One answer for fsOpen
/// and fsOpenSync, which share one descriptor space.
fn open_path_of(
    scope: &mut v8::PinScope<'_, '_>,
    path: String,
    flags: oam_core::OpenFlags,
) -> Option<oam_core::FsPath> {
    let mut path = oam_core::FsPath::new(path);
    if flags.reads() {
        path = fs_path_checked(scope, path, FsAccess::Read)?;
    }
    if flags.writes() {
        path = fs_path_checked(scope, path, FsAccess::Write)?;
    }
    Some(path)
}

/// The flags argument of an open: the platform's O_* bits, which the JS
/// layer has already made of whatever the caller passed (node's
/// stringToFlags). Absent, read-only.
fn open_flags_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> oam_core::OpenFlags {
    let value = args.get(index);
    let bits = if value.is_number() {
        value.int32_value(scope).unwrap_or(0)
    } else {
        0
    };
    oam_core::OpenFlags(bits)
}

/// The `mode` of an open that may create its file, as the shim hands it
/// over (already through node's parseFileMode); 0o666, node's default, for
/// anything else.
fn open_mode_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
) -> u32 {
    let value = args.get(index);
    if value.is_number() {
        value.uint32_value(scope).unwrap_or(0o666)
    } else {
        0o666
    }
}

/// fsOpenFlagBits() -> [[name, value], ...]: `fs.constants`' open flags on
/// this platform (see `oam_core::open_flag_table`).
fn op_fs_open_flag_bits(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let table: Vec<(&str, i32)> = oam_core::open_flag_table();
    let json = serde_json::to_string(&table).unwrap_or_else(|_| "[]".to_string());
    return_json(scope, &mut rv, &json);
}

fn op_fs_open(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "fsOpen requires a path");
        return;
    };
    let flags = open_flags_arg(scope, &args, 1);
    let mode = open_mode_arg(scope, &args, 2);
    let Some(path) = open_path_of(scope, path, flags) else {
        return;
    };
    let files = core_runtime!(scope).files();
    let op = oam_core::ops::fs_open(files, path, flags, mode);
    if flags.writes() {
        crate::ops::spawn_fs_layout_op(scope, &mut rv, op);
    } else {
        crate::ops::spawn_threadpool_op(scope, &mut rv, op);
    }
}

fn op_fs_read_chunk(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = fd_arg(scope, args.get(0));
    let len = read_len_arg(scope, &args, 1);
    // `fs_read_chunk_of` allocates exactly `len`: past the largest byte
    // length a Uint8Array can have, the answer could not be handed back
    // anyway, so such a length is refused here rather than allocated.
    if len > v8::TypedArray::MAX_BYTE_LENGTH {
        let message = v8::String::new(
            scope,
            "fsReadChunk: the length exceeds the largest buffer a read can fill",
        )
        .unwrap();
        let exception = v8::Exception::range_error(scope, message);
        scope.throw_exception(exception);
        return;
    }
    // Optional third arg: a read POSITION. Absent/null means "from the
    // cursor", which is what the stream readers pass.
    let position = optional_position(scope, &args, 2);
    let files = core_runtime!(scope).files();
    // Resolved here, at the call: the number may be closed and reissued to
    // another file before the read runs (see `fs_read_chunk_of`).
    let file = oam_core::registered_file(&files, handle);
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::fs_read_chunk_of(file, len, position),
    );
}

fn op_fs_write_chunk(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = fd_arg(scope, args.get(0));
    let Some(bytes) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "fsWriteChunk requires data");
        return;
    };
    // Optional third arg: a write POSITION (pwrite). Absent/null appends at the
    // cursor, which is what the stream writers pass.
    let position = optional_position(scope, &args, 2);
    let files = core_runtime!(scope).files();
    // Resolved at the call, as op_fs_read_chunk does.
    let file = oam_core::registered_file(&files, handle);
    // No layout announce here: a descriptor was created or truncated by an
    // `fs.open` with a writing flag, and that open already bumped the epoch.
    // Bumping on every write would drop the resolver's memos on each log or
    // stream chunk.
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::ops::fs_write_chunk_of(file, bytes, position),
    );
}

/// Synchronous: dropping the registry's reference closes the file once no op
/// in flight on it still holds one (see `oam_core::OpenFile`).
fn op_fs_close(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let handle = fd_arg(scope, args.get(0));
    let files = core_runtime!(scope).files();
    close_fd(&files, handle);
}

/// Throw an `Error` carrying `.code`/`.syscall` for a bad/missing fd. Node
/// uses EBADF; mirrors throw_node_error's object shape without an io::Error.
fn throw_ebadf(scope: &mut v8::PinScope<'_, '_>, syscall: &str) {
    let msg = format!("EBADF: bad file descriptor, {syscall}");
    let msg_v8 =
        v8::String::new(scope, &msg).unwrap_or_else(|| v8::String::new(scope, "EBADF").unwrap());
    let exception = v8::Exception::error(scope, msg_v8);
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
        // errno FIRST -- `Object.keys(err)` is observable and node enumerates
        // errno, code, syscall. See the same note in throw_node_error.
        // EBADF: libuv-win -4083, -EBADF (-9) on Unix.
        if let Some(key) = v8::String::new(scope, "errno") {
            let errno = if cfg!(windows) { -4083 } else { -9 };
            let val = v8::Integer::new(scope, errno);
            obj.set(scope, key.into(), val.into());
        }
        for (name, value) in [("code", "EBADF"), ("syscall", syscall)] {
            let key = v8::String::new(scope, name).unwrap();
            if let Some(v) = v8::String::new(scope, value) {
                obj.set(scope, key.into(), v.into());
            }
        }
    }
    scope.throw_exception(exception);
}

/// fsOpenSync(path, flags, mode) -> fd. Synchronous open backed by std::fs::File in
/// the sync-file registry; the returned number is the integer fd. The classic
/// callback/`*Sync` fd API some packages (graceful-fs/playwright lock probe)
/// require -- they read `err.code === "ENOENT"` to distinguish missing from
/// locked, so a faithful error code is the whole point.
fn op_fs_open_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(path) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "openSync requires a path");
        return;
    };
    let flags = open_flags_arg(scope, &args, 1);
    let mode = open_mode_arg(scope, &args, 2);
    let Some(path) = open_path_of(scope, path, flags) else {
        return;
    };
    let opened = flags.open_with_mode(&path, mode);
    if flags.writes() {
        oam_loader::default_fs_layout_changed();
    }
    match opened {
        Ok(file) => {
            // The descriptor table's lowest free number (3 for a program's
            // first file), not an id from the shared counter.
            let claimed = core_runtime!(scope)
                .sync_files()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(file);
            match claimed {
                Ok(fd) => {
                    let val = v8::Number::new(scope, fd as f64);
                    rv.set(val.into());
                }
                Err(e) => throw_fs_error(scope, oam_core::FsSite::Open(flags), "open", &path, &e),
            }
        }
        Err(e) => throw_fs_error(scope, oam_core::FsSite::Open(flags), "open", &path, &e),
    }
}

/// fsReadSync(fd, buffer, offset, length, position) -> bytesRead. Reads into
/// buffer's backing store at `offset`; a numeric `position` is a `pread`
/// (`oam_core::read_at`: the cursor does not move -- node gives
/// `readSync(fd, b, 0, 3, 10)` then `readSync(fd, b, 0, 3, null)` -> "KLM" then
/// "ABC"), null reads from the cursor.
fn op_fs_read_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let offset = args.get(2).number_value(scope).unwrap_or(0.0) as usize;
    let length = args.get(3).number_value(scope).unwrap_or(0.0) as usize;
    let pos_seek = optional_position(scope, &args, 4);

    let files = core_runtime!(scope).sync_files();
    // An fd missing from the registry that the startup snapshot says the
    // parent handed us is the parent's to adopt (`registered_file` does); the
    // table never issues such a number for a file of oam's own while the
    // parent's descriptor holds it. This is what lets oam BE the child of an
    // extra-fd spawn.
    let Some(file) = registered_fd(scope, &files, fd, "read") else {
        return;
    };
    // `length` is an unvalidated JS number; its saturating f64->usize cast can
    // reach usize::MAX, and `vec![0u8; length]` would abort this non-unwindable
    // callback (capacity-overflow panic). A read can never usefully exceed the
    // destination buffer, so clamp the allocation to its capacity.
    let view_length = v8::Local::<v8::ArrayBufferView>::try_from(args.get(1))
        .map(|v| v.byte_length())
        .unwrap_or(0);
    let length = length.min(view_length);
    // The span is checked against the VIEW, before anything is read: the
    // copy below is bounded only by the whole ArrayBuffer, so `offset` past
    // the view would land in a neighbouring pooled Buffer, and a span the
    // copy then refused was read off the fd (the cursor moved) and dropped.
    // fs.readSync validates the span first (validateReadSpan); this is the
    // backstop under it, as op_zlib_handle_write_sync has.
    if offset
        .checked_add(length)
        .is_none_or(|end| end > view_length)
    {
        let message = v8::String::new(
            scope,
            "fsReadSync: read span out of bounds (offset + length exceeds buffer length)",
        )
        .unwrap();
        let exception = v8::Exception::range_error(scope, message);
        scope.throw_exception(exception);
        return;
    }
    let mut tmp = vec![0u8; length];
    match oam_core::read_at(&file, &mut tmp, pos_seek) {
        Err(e) => throw_fd_error(scope, "read", &e),
        Ok(n) => {
            if n > 0 {
                let buf_value = args.get(1);
                if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(buf_value)
                    && let Some(buffer) = view.buffer(scope)
                {
                    let store = buffer.get_backing_store();
                    if let Some(data) = store.data() {
                        // `offset` is an unvalidated JS number whose saturating
                        // f64->usize cast can reach usize::MAX; fold the bounds
                        // adds through checked_add so a wrap can't slip an OOB
                        // write past the length check.
                        if let Some(byte_offset) = view.byte_offset().checked_add(offset)
                            && let Some(end) = byte_offset.checked_add(n)
                            && end <= store.byte_length()
                        {
                            // SAFETY: the enclosing `if` bounds-checks the
                            // write via checked_add (PR #52): `byte_offset =
                            // view.byte_offset() + offset` and `end =
                            // byte_offset + n` are both checked_add, with `end
                            // <= store.byte_length()` confirmed -- a JS-supplied
                            // wrap cannot slip past. `data` is the ArrayBuffer's
                            // live backing store, so `dest` is valid for `n`
                            // bytes. `tmp` is a separate local Vec of `length >=
                            // n` bytes read from the fd, so source and dest are
                            // non-overlapping.
                            unsafe {
                                let dest = (data.as_ptr() as *mut u8).add(byte_offset);
                                std::ptr::copy_nonoverlapping(tmp.as_ptr(), dest, n);
                            }
                        }
                    }
                }
            }
            let val = v8::Number::new(scope, n as f64);
            rv.set(val.into());
        }
    }
}

/// fsWriteSync(fd, data, position?) -> bytesWritten. `data` is bytes (Buffer)
/// or a string (UTF-8). A numeric `position` is a `pwrite`
/// (`oam_core::write_all_at`); null writes at the cursor.
fn op_fs_write_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let Some(bytes) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "writeSync requires data");
        return;
    };
    let pos_seek = optional_position(scope, &args, 2);
    let files = core_runtime!(scope).sync_files();
    // Adopts an inherited fd, as in op_fs_read_sync.
    let Some(file) = registered_fd(scope, &files, fd, "write") else {
        return;
    };
    let result = oam_core::write_all_at(&file, &bytes, pos_seek);
    match result {
        Err(e) => throw_fd_error(scope, "write", &e),
        Ok(()) => {
            let val = v8::Number::new(scope, bytes.len() as f64);
            rv.set(val.into());
        }
    }
}

/// fsCloseSync(fd). Dropping the File closes it. Throws EBADF if the fd is
/// unknown (Node parity).
fn op_fs_close_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let files = core_runtime!(scope).sync_files();
    // Adopts and closes an inherited descriptor, and treats 0-2 as node does
    // on each platform: see close_descriptor.
    if !close_fd(&files, fd) {
        throw_ebadf(scope, "close");
    }
}

/// fsFstatSync(fd, values) -> values, the stat written into it as statSync
/// writes one. Throws EBADF if the fd is unknown.
fn op_fs_fstat_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let fd = fd_arg(scope, args.get(0));
    let Some(values) = stat_values_arg(scope, &args, 1) else {
        return;
    };
    let files = core_runtime!(scope).sync_files();
    // Adopts an inherited fd, as in op_fs_read_sync. fstat has no path to
    // reopen from, so the extra fields come off the descriptor itself.
    let Some(file) = registered_fd(scope, &files, fd, "fstat") else {
        return;
    };
    match oam_core::ops::fstat_record(&file) {
        Err(e) => throw_fd_op_error(scope, "fstat", &e),
        Ok(record) => return_stat_record(scope, &mut rv, values, &record),
    }
}

// ------------------------------------------------- permission helpers / query

/// Throw Node's `ERR_ACCESS_DENIED`: message "Access to this API has been
/// restricted. Use <flag> to manage permissions."
/// ([`crate::permissions::access_denied_message`]), plus the `permission`
/// and `resource` own properties Node
/// attaches (and its fatal reporter prints).
pub(crate) fn throw_permission_denied(
    scope: &mut v8::PinScope<'_, '_>,
    denial: &crate::permissions::PermissionDenial,
) {
    let exception = access_denied_error(scope, denial.permission, &denial.resource);
    scope.throw_exception(exception);
}

/// The error every `--permission` refusal surfaces as, thrown by a
/// synchronous gate ([`throw_permission_denied`]) or rejected by an async op
/// that refused mid-flight (`OpOutcome::AccessDenied`: a fetch redirect to a
/// host the net grant does not cover). One builder, so the two cannot drift:
/// a caller branching on `err.code === 'ERR_ACCESS_DENIED'` or reading
/// `err.resource` sees the same shape either way.
pub(crate) fn access_denied_error<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    permission: &str,
    resource: &str,
) -> v8::Local<'s, v8::Value> {
    let msg_v8 = v8::String::new(
        scope,
        &crate::permissions::access_denied_message(permission),
    )
    .unwrap_or_else(|| v8::String::new(scope, "ERR_ACCESS_DENIED").unwrap());
    let exception = v8::Exception::error(scope, msg_v8);
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(exception) {
        for (key, value) in [
            ("code", "ERR_ACCESS_DENIED"),
            ("permission", permission),
            ("resource", resource),
        ] {
            if let (Some(k), Some(v)) = (v8::String::new(scope, key), v8::String::new(scope, value))
            {
                obj.set(scope, k.into(), v.into());
            }
        }
    }
    exception
}

/// The isolate's permission set, for code that needs to HAND IT to a child
/// rather than check it (worker / fork spawn).
pub(crate) fn permissions_of(
    scope: &v8::PinScope<'_, '_>,
) -> std::sync::Arc<crate::permissions::Permissions> {
    get_permissions(scope)
}

fn get_permissions(
    scope: &v8::PinScope<'_, '_>,
) -> std::sync::Arc<crate::permissions::Permissions> {
    scope
        .get_slot::<std::sync::Arc<crate::permissions::Permissions>>()
        .cloned()
        // Every runtime sets the slot as it is built (`JsRuntime::new_inner`).
        // An isolate without one is held to nothing-granted, never to the
        // all-granted `Permissions::default()`.
        .unwrap_or_else(|| std::sync::Arc::new(crate::permissions::Permissions::denied()))
}

/// Which fs grant an op's path needs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FsAccess {
    Read,
    Write,
}

/// The path argument `index` of an fs op as the OS path node's binding hands
/// libuv (`oam_core::FsPath`: on Windows resolved against the cwd of the
/// moment and `\\?\`-prefixed, elsewhere the path as passed), once `access`
/// is granted for it. Throws a TypeError with `missing` when the argument is
/// absent, or `ERR_ACCESS_DENIED` naming the OS path, and returns `None`.
///
/// Every fs op that takes a path goes through this (or `fs_path_of`), so the
/// path that is checked is the path that is opened, and an error shows that
/// path with the prefix taken off (`FsPath::shown`), never resolved again.
/// An async op builds its `FsPath` here, on the isolate thread, so a
/// relative path means what it meant when the op was called.
fn fs_path_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    index: i32,
    access: FsAccess,
    missing: &str,
) -> Option<oam_core::FsPath> {
    let Some(path) = arg_string(scope, args, index) else {
        throw_type_error(scope, missing);
        return None;
    };
    fs_path_of(scope, path, access)
}

/// `fs_path_arg` for a listing's path, argument 0: `readdir`'s is the
/// one that keeps a trailing separator (`FsPath::for_scandir`); `opendir`'s
/// (`raw`) is a path like any other.
fn scandir_path_arg(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    raw: bool,
    missing: &str,
) -> Option<oam_core::FsPath> {
    let Some(path) = arg_string(scope, args, 0) else {
        throw_type_error(scope, missing);
        return None;
    };
    let path = if raw {
        oam_core::FsPath::new(path)
    } else {
        oam_core::FsPath::for_scandir(path)
    };
    fs_path_checked(scope, path, FsAccess::Read)
}

/// `fs_path_arg` for a path already read from the arguments.
fn fs_path_of(
    scope: &mut v8::PinScope<'_, '_>,
    path: String,
    access: FsAccess,
) -> Option<oam_core::FsPath> {
    fs_path_checked(scope, oam_core::FsPath::new(path), access)
}

/// The permission check on a path that is already the OS path.
fn fs_path_checked(
    scope: &mut v8::PinScope<'_, '_>,
    path: oam_core::FsPath,
    access: FsAccess,
) -> Option<oam_core::FsPath> {
    let permissions = get_permissions(scope);
    let verdict = match access {
        FsAccess::Read => permissions.check_read_path(&path),
        FsAccess::Write => permissions.check_write_path(&path),
    };
    match verdict {
        Ok(()) => Some(path),
        Err(denial) => {
            throw_permission_denied(scope, &denial);
            None
        }
    }
}

/// Check `access` for a path the op hands the OS exactly as given -- the
/// mkdtemp template, which node's binding passes to libuv unresolved -- and
/// throw `ERR_ACCESS_DENIED` naming it as given. Returns whether it passed.
fn check_fs_as_given(scope: &mut v8::PinScope<'_, '_>, path: &str, access: FsAccess) -> bool {
    let permissions = get_permissions(scope);
    let verdict = match access {
        FsAccess::Read => permissions.check_read(path),
        FsAccess::Write => permissions.check_write(path),
    };
    match verdict {
        Ok(()) => true,
        Err(denial) => {
            throw_permission_denied(scope, &denial);
            false
        }
    }
}

/// Check `worker` permission (starting a worker / forked isolate).
pub(crate) fn check_worker_perm(scope: &mut v8::PinScope<'_, '_>, resource: &str) -> bool {
    if let Err(denial) = get_permissions(scope).check_worker(resource) {
        throw_permission_denied(scope, &denial);
        false
    } else {
        true
    }
}

/// Check `child` permission (spawning or replacing the process).
fn check_child_perm(scope: &mut v8::PinScope<'_, '_>, resource: &str) -> bool {
    if let Err(denial) = get_permissions(scope).check_child(resource) {
        throw_permission_denied(scope, &denial);
        false
    } else {
        true
    }
}

/// Check `net` permission for `host`.
fn check_net_perm(scope: &mut v8::PinScope<'_, '_>, host: &str) -> bool {
    if let Err(denial) = get_permissions(scope).check_net(host) {
        throw_permission_denied(scope, &denial);
        false
    } else {
        true
    }
}

/// permissionsQuery(name: string, target: string | null) -> {state: string}
///
/// Called by js/permissions.js to implement `permissions.query()`.
fn op_permissions_query(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let name = arg_string(scope, &args, 0).unwrap_or_default();
    // Second arg is null (no target) or a string path/host.
    let target = if args.get(1).is_null_or_undefined() {
        None
    } else {
        arg_string(scope, &args, 1)
    };
    let state = get_permissions(scope).query_state(&name, target.as_deref());
    let result = v8::Object::new(scope);
    let state_key = v8::String::new(scope, "state").unwrap();
    let state_val = v8::String::new(scope, state).unwrap();
    result.set(scope, state_key.into(), state_val.into());
    rv.set(result.into());
}

/// permissionEnabled() -> boolean: whether the permission model is on,
/// node's `permission.isEnabled()` (child_process reads it to hand a child
/// the permission flags in NODE_OPTIONS, as node's does).
fn op_permission_enabled(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let enabled = get_permissions(scope).enabled;
    rv.set(v8::Boolean::new(scope, enabled).into());
}

// -------------------------------------------------------------- worker_threads

fn op_worker_new(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(script_path) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "workerNew requires a script path");
        return;
    };
    let worker_data = if args.get(1).is_null_or_undefined() {
        None
    } else {
        arg_string(scope, &args, 1)
    };

    // arg 2: JSON options from the JS Worker constructor
    // ({ stdout, stderr, execArgv, env }).
    let options = match arg_string(scope, &args, 2) {
        None => serde_json::Value::Null,
        Some(json) => match serde_json::from_str::<serde_json::Value>(&json) {
            Ok(options) => options,
            Err(_) => {
                throw_type_error(scope, "workerNew: malformed options");
                return;
            }
        },
    };
    // An `env` the worker cannot be given is refused, never replaced by the
    // process environment.
    let env = match options.get("env") {
        None => None,
        Some(value) => match crate::worker::WorkerEnv::from_json(value) {
            Some(env) => Some(env),
            None => {
                throw_type_error(scope, "workerNew: malformed env");
                return;
            }
        },
    };
    let flag = |key: &str| options.get(key).and_then(serde_json::Value::as_bool) == Some(true);
    let worker_options = crate::worker::WorkerOptions {
        pipe_stdout: flag("stdout"),
        pipe_stderr: flag("stderr"),
        exec_argv: options
            .get("execArgv")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    // `--` terminates option parsing; it is a separator, not
                    // an option, and Node does not report it in execArgv.
                    .filter(|s| *s != "--")
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        env,
        // Absent (an older caller): the creator's options, as before.
        inherit_flags: options
            .get("inheritFlags")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        // A worker creating one hands it its own options to inherit.
        creator_flags: scope
            .get_slot::<crate::CreatorFlags>()
            .map(|flags| flags.0.clone()),
    };

    // Not looked for here: node's Worker constructor never opens its entry,
    // so a missing one is the started thread's MODULE_NOT_FOUND 'error'
    // event, not a throw (#287; JsRuntime::worker_entry finds it there).
    let path = PathBuf::from(&script_path);
    // The worker INHERITS this isolate's permissions (see spawn_worker), so
    // this gates starting one at all rather than what it may then do.
    if !check_worker_perm(scope, &script_path) {
        return;
    }

    let core = core_runtime!(scope);
    let workers = core.workers();

    let worker_id = workers.lock().unwrap_or_else(|e| e.into_inner()).next_id();

    let (parent_to_worker_tx, parent_to_worker_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let (worker_to_parent_tx, worker_to_parent_rx) =
        std::sync::mpsc::channel::<oam_core::worker::WorkerEvent>();

    let thread = match crate::worker::spawn_worker(
        path,
        worker_data,
        worker_id,
        parent_to_worker_rx,
        worker_to_parent_tx,
        worker_options,
        get_permissions(scope),
    ) {
        Ok(thread) => thread,
        // The OS refused the thread. node's Worker::StartThread throws
        // ERR_WORKER_INIT_FAILED with libuv's name for the error as the
        // message (src/node_worker.cc); nothing was registered for it.
        Err(e) => {
            throw_coded_error(
                scope,
                oam_core::node_error_code(&e),
                "ERR_WORKER_INIT_FAILED",
            );
            return;
        }
    };

    {
        let mut guard = workers.lock().unwrap_or_else(|e| e.into_inner());
        guard.handles.insert(
            worker_id,
            oam_core::worker::WorkerHandle {
                to_worker: parent_to_worker_tx,
                thread: Some(thread),
            },
        );
        guard.receivers.insert(worker_id, worker_to_parent_rx);
    }

    let result = v8::Object::new(scope);
    let id_key = v8::String::new(scope, "workerId").unwrap();
    let id_val = v8::Number::new(scope, worker_id as f64);
    result.set(scope, id_key.into(), id_val.into());
    let tid_key = v8::String::new(scope, "threadId").unwrap();
    let tid_val = v8::Number::new(scope, worker_id as f64);
    result.set(scope, tid_key.into(), tid_val.into());
    rv.set(result.into());
}

fn op_worker_post_message(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let worker_id = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let Some(json) = arg_string(scope, &args, 1) else {
        throw_type_error(scope, "workerPostMessage requires data");
        return;
    };
    let workers = core_runtime!(scope).workers();
    if let Err(msg) = oam_core::worker::parent_post(&workers, worker_id, json.into_bytes()) {
        let msg_v8 = v8::String::new(scope, &msg).unwrap();
        let exception = v8::Exception::error(scope, msg_v8);
        scope.throw_exception(exception);
    }
}

fn op_worker_recv_message(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let worker_id = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let workers = core_runtime!(scope).workers();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::worker::parent_recv(workers, worker_id),
    );
}

fn op_worker_terminate(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let worker_id = args.get(0).number_value(scope).unwrap_or(0.0) as u64;
    let workers = core_runtime!(scope).workers();
    oam_core::worker::parent_terminate(&workers, worker_id);
}

fn op_parent_port_post_message(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(json) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "parentPortPostMessage requires data");
        return;
    };
    let ctx = scope.get_slot::<oam_core::worker::WorkerContext>();
    let Some(ctx) = ctx else {
        throw_type_error(scope, "not in a worker thread");
        return;
    };
    let outbox = ctx.outbox.clone();
    if let Err(msg) = oam_core::worker::worker_post(&outbox, json.into_bytes()) {
        let msg_v8 = v8::String::new(scope, &msg).unwrap();
        let exception = v8::Exception::error(scope, msg_v8);
        scope.throw_exception(exception);
    }
}

fn op_parent_port_recv_message(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let ctx = scope.get_slot::<oam_core::worker::WorkerContext>();
    let Some(ctx) = ctx else {
        throw_type_error(scope, "not in a worker thread");
        return;
    };
    let inbox = ctx.inbox.clone();
    // Filed under the parentPort handle, so `parentPortSetRef(false)` --
    // the port's last 'message' listener going -- stops the parked receive
    // holding the worker's loop open, as node's unref'd port does (#401).
    crate::ops::spawn_handle_op(
        scope,
        &mut rv,
        oam_core::HandleKey::ParentPort,
        oam_core::worker::worker_recv(inbox),
    );
}

/// `__oam.node.parentPortSetRef(referenced)`: a worker's `parentPort.ref()`
/// / `.unref()`, which its first 'message' listener and the removal of its
/// last one do. Nothing is cancelled: an unref'd receive still delivers a
/// message that arrives, it just no longer keeps the worker alive (#401).
fn op_parent_port_set_ref(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let referenced = args.get(0).boolean_value(scope);
    core_runtime_mut!(scope).set_handle_ref(oam_core::HandleKey::ParentPort, referenced);
}

fn op_worker_thread_id(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let thread_id = scope
        .get_slot::<oam_core::worker::WorkerContext>()
        .map(|ctx| ctx.thread_id)
        .unwrap_or(0);
    rv.set(v8::Number::new(scope, thread_id as f64).into());
}

fn op_worker_is_main_thread(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let is_main = scope
        .get_slot::<oam_core::worker::WorkerContext>()
        .is_none();
    rv.set(v8::Boolean::new(scope, is_main).into());
}

fn op_worker_get_data(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let data = scope
        .get_slot::<oam_core::worker::WorkerContext>()
        .and_then(|ctx| ctx.worker_data.clone());
    match data {
        Some(json) => {
            let parsed = v8::String::new(scope, &json).and_then(|s| v8::json::parse(scope, s));
            match parsed {
                Some(value) => rv.set(value),
                None => rv.set(v8::null(scope).into()),
            }
        }
        None => rv.set(v8::null(scope).into()),
    }
}

// -------------------------------------------------------- child_process ops

/// node's `detached` spawn option, read as the JS layer normalized it (`!!`).
/// On Windows it keeps the child out of the kill-on-close job, so it survives
/// this process being killed; see oam_core's job_win.rs.
fn opt_detached(scope: &mut v8::PinScope<'_, '_>, opts: Option<v8::Local<'_, v8::Object>>) -> bool {
    opts.and_then(|o| {
        let key = v8::String::new(scope, "detached")?;
        o.get(scope, key.into())
    })
    .is_some_and(|v| v.is_true())
}

/// node's `windowsHide` spawn option, read as the JS layer normalized it
/// (`!!`, after node's boolean check). On Windows it decides
/// `CREATE_NO_WINDOW` as libuv does; see oam_core's
/// `child::windows_creation_flags`.
fn opt_windows_hide(
    scope: &mut v8::PinScope<'_, '_>,
    opts: Option<v8::Local<'_, v8::Object>>,
) -> bool {
    opts.and_then(|o| {
        let key = v8::String::new(scope, "windowsHide")?;
        o.get(scope, key.into())
    })
    .is_some_and(|v| v.is_true())
}

/// node's `windowsVerbatimArguments` spawn option, read as the JS layer
/// normalized it (`!!`, after node's boolean check). On Windows it decides the
/// command line form as libuv's `UV_PROCESS_WINDOWS_VERBATIM_ARGUMENTS` does:
/// every token as written, joined by single spaces, nothing quoted or escaped
/// (`child::spawn_child` / `child::spawn_sync` / `child_win::spawn_extra_with`
/// all take it; the shell paths already imply it). Ignored on POSIX, as under
/// node.
fn opt_windows_verbatim(
    scope: &mut v8::PinScope<'_, '_>,
    opts: Option<v8::Local<'_, v8::Object>>,
) -> bool {
    opts.and_then(|o| {
        let key = v8::String::new(scope, "windowsVerbatimArguments")?;
        o.get(scope, key.into())
    })
    .is_some_and(|v| v.is_true())
}

/// The `argv0` spawn option: the name the child's command line starts with.
/// Node unshifts it onto the child's argv (lib/child_process.js, after any
/// `shell` rewrite), so it becomes the child's `process.argv0` and -- under an
/// interpreter -- its `process.argv[0]`; the program node runs is still
/// `command`. Only a string is honored, as node honors it.
fn opt_argv0(
    scope: &mut v8::PinScope<'_, '_>,
    opts: Option<v8::Local<'_, v8::Object>>,
) -> Option<String> {
    opts.and_then(|o| {
        let key = v8::String::new(scope, "argv0")?;
        let val = o.get(scope, key.into())?;
        if !val.is_string() {
            return None;
        }
        val.to_string(scope).map(|s| s.to_rust_string_lossy(scope))
    })
}

/// The `env` spawn option: the child's whole environment, as the JS layer
/// built it (child_process's childEnv -- the caller's env or process.env, with
/// node's and libuv's adjustments). Absent only for a caller that wants this
/// process's environment inherited.
fn opt_env_pairs(
    scope: &mut v8::PinScope<'_, '_>,
    opts: Option<v8::Local<'_, v8::Object>>,
) -> Option<Vec<(String, String)>> {
    opts.and_then(|o| {
        let key = v8::String::new(scope, "env")?;
        let val = o.get(scope, key.into())?;
        env_pairs_of(scope, val)
    })
}

/// An environment object's own enumerable string-keyed properties as
/// `(name, value)` pairs, each stringified; `None` for null, undefined or a
/// value that is no object. The one reader behind the spawn ops' `env` option
/// and `clusterFork`'s environment argument.
fn env_pairs_of(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<'_, v8::Value>,
) -> Option<Vec<(String, String)>> {
    if val.is_null_or_undefined() {
        return None;
    }
    let env_obj = v8::Local::<v8::Object>::try_from(val).ok()?;
    let names = env_obj.get_own_property_names(scope, Default::default())?;
    let mut pairs = Vec::new();
    for i in 0..names.length() {
        if let Some(name) = names.get_index(scope, i)
            && let Some(val) = env_obj.get(scope, name)
            && let (Some(k), Some(v)) = (
                name.to_string(scope).map(|s| s.to_rust_string_lossy(scope)),
                val.to_string(scope).map(|s| s.to_rust_string_lossy(scope)),
            )
        {
            pairs.push((k, v));
        }
    }
    Some(pairs)
}

/// A spawn op's argument array (arg 1): each element stringified; anything
/// that is not an array is no arguments. One reader for spawnSync, spawnAsync
/// and spawnExtra.
fn spawn_args_of(scope: &mut v8::PinScope<'_, '_>, val: v8::Local<'_, v8::Value>) -> Vec<String> {
    let mut child_args: Vec<String> = Vec::new();
    if let Ok(arr) = v8::Local::<v8::Array>::try_from(val) {
        for i in 0..arr.length() {
            if let Some(v) = arr.get_index(scope, i)
                && let Some(s) = v.to_string(scope)
            {
                child_args.push(s.to_rust_string_lossy(scope));
            }
        }
    }
    child_args
}

/// A spawn op's options object (arg 2): `None` for null, undefined or a
/// non-object.
fn spawn_opts_of<'s>(val: v8::Local<'s, v8::Value>) -> Option<v8::Local<'s, v8::Object>> {
    if val.is_null_or_undefined() {
        None
    } else {
        v8::Local::<v8::Object>::try_from(val).ok()
    }
}

/// The `cwd` spawn option, stringified; absent for null or undefined.
fn opt_cwd(
    scope: &mut v8::PinScope<'_, '_>,
    opts: Option<v8::Local<'_, v8::Object>>,
) -> Option<String> {
    opts.and_then(|o| {
        let key = v8::String::new(scope, "cwd")?;
        let val = o.get(scope, key.into())?;
        if val.is_null_or_undefined() {
            return None;
        }
        val.to_string(scope).map(|s| s.to_rust_string_lossy(scope))
    })
}

/// The `shell` spawn option: only `true` asks for the platform shell (the JS
/// layer hands a boolean).
fn opt_shell(scope: &mut v8::PinScope<'_, '_>, opts: Option<v8::Local<'_, v8::Object>>) -> bool {
    opts.and_then(|o| {
        let key = v8::String::new(scope, "shell")?;
        o.get(scope, key.into())
    })
    .is_some_and(|v| v.is_true())
}

/// A dup of the registered descriptor `target`, for a numbered stdio slot
/// (`stdio: ['ignore', logFd, logFd]`): a dup, so handing it to the child
/// leaves the caller's fd usable and independently closable. The parent may
/// have handed US this descriptor, so it is adopted first and a pass-through
/// of an inherited fd resolves like any other.
///
/// `None` when the number names no open descriptor; both spawn paths then
/// fall back to inheriting the parent's slot and say so on stderr, so the two
/// cannot drift.
fn dup_stdio_descriptor(files: &oam_core::SyncFileRegistry, target: u64) -> Option<std::fs::File> {
    oam_core::adopt_inherited_fd(files, target);
    let dup = files
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(target)
        .and_then(|f| f.try_clone().ok());
    if dup.is_none() {
        eprintln!(
            "oam: stdio fd {target} did not resolve to an open descriptor; child inherits parent stdio"
        );
    }
    dup
}

/// One standard slot (`index` 0..=2) of a `StdioSpec` as the raw-create
/// spawn's `StdioFd`. `ChildRead` is the end the CHILD reads (the parent
/// writes): stdin. `ChildWrite` is the end the child writes and the parent
/// reads: stdout / stderr. A numbered slot borrows the spec's file, which the
/// caller keeps alive until the spawn has handed the child its copy.
#[cfg(windows)]
fn stdio_mode_to_fd(
    index: usize,
    mode: &oam_core::child::StdioMode,
) -> oam_core::child_extra::StdioFd {
    use oam_core::child_extra::StdioFd;
    use std::os::windows::io::AsRawHandle;
    match mode {
        oam_core::child::StdioMode::Ignore => StdioFd::Ignore,
        oam_core::child::StdioMode::Inherit => StdioFd::Inherit,
        oam_core::child::StdioMode::Pipe => {
            if index == 0 {
                StdioFd::ChildRead
            } else {
                StdioFd::ChildWrite
            }
        }
        oam_core::child::StdioMode::File(file) => {
            StdioFd::Descriptor(file.as_raw_handle() as isize)
        }
    }
}

fn op_spawn_sync(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(command) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "spawnSync: command required");
        return;
    };
    // Spawning hands control to a binary this permission set does not
    // describe, so it is gated in its own right -- without this, --permission
    // was a one-line escape (spawn a shell, do anything).
    if !check_child_perm(scope, &command) {
        return;
    }

    let child_args = spawn_args_of(scope, args.get(1));
    let opts = spawn_opts_of(args.get(2));
    let cwd = opt_cwd(scope, opts);
    let shell = opt_shell(scope, opts);
    let timeout_ms = opts
        .and_then(|o| {
            let key = v8::String::new(scope, "timeout")?;
            let val = o.get(scope, key.into())?;
            val.number_value(scope)
        })
        .unwrap_or(0.0) as u64;
    let detached = opt_detached(scope, opts);
    let windows_hide = opt_windows_hide(scope, opts);
    let windows_verbatim = opt_windows_verbatim(scope, opts);
    let max_buffer = opts
        .and_then(|o| {
            let key = v8::String::new(scope, "maxBuffer")?;
            let val = o.get(scope, key.into())?;
            val.number_value(scope)
        })
        .map(|n| n as usize)
        .unwrap_or(50 * 1024 * 1024);

    let input = opts.and_then(|o| {
        let key = v8::String::new(scope, "input")?;
        let val = o.get(scope, key.into())?;
        if val.is_null_or_undefined() {
            return None;
        }
        if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(val) {
            let mut bytes = vec![0u8; view.byte_length()];
            let copied = view.copy_contents(&mut bytes);
            bytes.truncate(copied);
            return Some(bytes);
        }
        let text = val.to_string(scope)?.to_rust_string_lossy(scope);
        Some(text.into_bytes())
    });

    let env_pairs = opt_env_pairs(scope, opts);

    let files = core_runtime!(scope).sync_files();
    let stdio = arg_stdio_spec(scope, opts, &files);

    // Read argv0 from the options object (node's spawn/child_process API).
    let argv0 = opt_argv0(scope, opts);

    // node's `killSignal`, as the JS layer validated it: a signal NAME of
    // this platform, or absent for the default (SIGTERM). It is what ends a
    // child that outlives `timeout` or overflows `maxBuffer`.
    let kill_signal = opts.and_then(|o| {
        let key = v8::String::new(scope, "killSignal")?;
        let val = o.get(scope, key.into())?;
        if !val.is_string() {
            return None;
        }
        val.to_string(scope).map(|s| s.to_rust_string_lossy(scope))
    });

    // A sync spawn with an argv0: the raw-create path when the platform has
    // one (Windows CreateProcessW is the only way to set the first token), the
    // std path -- which carries argv0 through CommandExt::arg0 -- otherwise.
    // `spawn_sync_argv0_with` exists only in child_win.rs, so this is
    // Windows-only.
    #[cfg(windows)]
    if let Some(argv0) = argv0.as_deref() {
        // `stdio` stays alive to the end of this block: a numbered slot's
        // handle is borrowed from it until the child has its own copy.
        let stdio_fds: Vec<oam_core::child_extra::StdioFd> = stdio
            .iter()
            .enumerate()
            .map(|(index, mode)| stdio_mode_to_fd(index, mode))
            .collect();
        // `shell` is applied here, as child::spawn_sync applies it on the std
        // path: the shell becomes the program, the command its one verbatim
        // argument, and argv0 still names the command line's first token
        // (node unshifts argv0 after the shell rewrite).
        let (program, program_args) = if shell {
            oam_core::child::shell_command(&command, &child_args)
        } else {
            (command, child_args)
        };
        let result = oam_core::child_extra::spawn_sync_argv0_with(
            &program,
            &program_args,
            cwd.as_deref(),
            env_pairs.as_deref(),
            input.as_deref(),
            &stdio_fds,
            detached,
            windows_hide,
            Some(argv0),
            timeout_ms,
            max_buffer,
            kill_signal.as_deref(),
            // Verbatim command line: a shell spawn always (cmd.exe parses its
            // own quoting), or the caller's windowsVerbatimArguments.
            shell || windows_verbatim,
        );
        rv.set(spawn_sync_result_to_js(scope, result).into());
        return;
    }

    let result = oam_core::child::spawn_sync(
        &command,
        &child_args,
        cwd.as_deref(),
        env_pairs.as_deref(),
        input.as_deref(),
        shell,
        timeout_ms,
        max_buffer,
        kill_signal.as_deref(),
        stdio,
        detached,
        windows_hide,
        argv0,
        windows_verbatim,
    );

    let obj = spawn_sync_result_to_js(scope, result);
    rv.set(obj.into());
}

/// The JS object `spawnSync` returns: stdout/stderr buffers (piped slots
/// only), pid, status, signal, and -- on failure -- the {code,errno,message}
/// error node puts on `result.error`. Shared by the std path and the
/// raw-create argv0 path so both report identically.
fn spawn_sync_result_to_js<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    result: oam_core::child::SpawnSyncResult,
) -> v8::Local<'s, v8::Object> {
    let obj = v8::Object::new(scope);
    if let Some(stdout) = bytes_to_uint8array(scope, result.stdout) {
        let key = v8::String::new(scope, "stdout").unwrap();
        obj.set(scope, key.into(), stdout);
    }
    if let Some(stderr) = bytes_to_uint8array(scope, result.stderr) {
        let key = v8::String::new(scope, "stderr").unwrap();
        obj.set(scope, key.into(), stderr);
    }
    let key = v8::String::new(scope, "pid").unwrap();
    let val = v8::Number::new(scope, result.pid as f64);
    obj.set(scope, key.into(), val.into());

    let key = v8::String::new(scope, "status").unwrap();
    match result.status {
        Some(code) => {
            let val = v8::Number::new(scope, code as f64);
            obj.set(scope, key.into(), val.into());
        }
        None => {
            obj.set(scope, key.into(), v8::null(scope).into());
        }
    }

    let key = v8::String::new(scope, "signal").unwrap();
    match &result.signal {
        Some(sig) => {
            let val = v8::String::new(scope, sig).unwrap();
            obj.set(scope, key.into(), val.into());
        }
        None => {
            obj.set(scope, key.into(), v8::null(scope).into());
        }
    }

    if let Some(error) = &result.error {
        let err_obj = v8::Object::new(scope);
        let k = v8::String::new(scope, "code").unwrap();
        let v = v8::String::new(scope, &error.code).unwrap();
        err_obj.set(scope, k.into(), v.into());
        if let Some(errno) = error.errno {
            let k = v8::String::new(scope, "errno").unwrap();
            let v = v8::Integer::new(scope, errno);
            err_obj.set(scope, k.into(), v.into());
        }
        let k = v8::String::new(scope, "message").unwrap();
        let v = v8::String::new(scope, &error.message).unwrap();
        err_obj.set(scope, k.into(), v.into());
        // The Win32 code behind an UNKNOWN (#450), a plain field of this
        // record: the JS puts it on result.error non-enumerably.
        if let Some(win32) = error.win_error {
            let k = v8::String::new(scope, "winError").unwrap();
            let v = v8::Integer::new_from_unsigned(scope, win32);
            err_obj.set(scope, k.into(), v.into());
        }
        let key = v8::String::new(scope, "error").unwrap();
        obj.set(scope, key.into(), err_obj.into());
    }

    obj
}

fn op_spawn_async(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(command) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "spawn: command required");
        return;
    };
    // Spawning hands control to a binary this permission set does not
    // describe, so it is gated in its own right -- without this, --permission
    // was a one-line escape (spawn a shell, do anything).
    if !check_child_perm(scope, &command) {
        return;
    }

    let child_args = spawn_args_of(scope, args.get(1));
    let opts = spawn_opts_of(args.get(2));
    let cwd = opt_cwd(scope, opts);
    let shell = opt_shell(scope, opts);

    let env_pairs = opt_env_pairs(scope, opts);

    let files = core_runtime!(scope).sync_files();
    let stdio = arg_stdio_spec(scope, opts, &files);
    let detached = opt_detached(scope, opts);
    let windows_hide = opt_windows_hide(scope, opts);
    let windows_verbatim = opt_windows_verbatim(scope, opts);

    // Read argv0 from the options object (node's spawn/child_process API).
    // Honored here on POSIX only (spawn_child: Command::arg0). On Windows an
    // argv0 needs the raw-create path, whose child lives in the OTHER registry
    // (raw_children) and is driven by the spawnExtra* ops; the JS layer routes
    // every Windows argv0 spawn there (child_process spawn -> spawnExtra), so
    // this op never creates a child its own spawnWait / spawnRead* / spawnKill
    // could not find.
    let argv0 = opt_argv0(scope, opts);

    let children = core_runtime!(scope).children();
    let ids = core_runtime!(scope).body_ids();

    // SYNCHRONOUS spawn (node's uv_spawn is synchronous): the child exists and
    // its pid is known before this op returns, so JS can set `child.pid`
    // immediately -- execa, tree-kill and pidusage all read it the instant
    // spawn() returns. The runtime-context guard is required: tokio's
    // Command::spawn registers the child with the signal-driver reactor.
    let spawned = {
        let core = core_runtime!(scope);
        let _guard = core.enter();
        oam_core::child::spawn_child(
            command,
            child_args,
            cwd,
            env_pairs,
            shell,
            stdio,
            detached,
            windows_hide,
            argv0,
            windows_verbatim,
        )
    };
    match spawned {
        Ok((child, pid)) => {
            let handle = ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            {
                let mut guard = children.lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(
                    handle,
                    oam_core::child::ChildProcess::new(child, pid).with_detached(detached),
                );
            }
            let json = serde_json::json!({ "handle": handle, "pid": pid });
            if let Some(s) = v8::String::new(scope, &json.to_string()) {
                rv.set(s.into());
            }
        }
        Err(msg) => {
            // Keep the failure shape callers already parse (a JSON error
            // body), surfaced synchronously as a thrown Error.
            let text = v8::String::new(scope, &msg).unwrap();
            let err = v8::Exception::error(scope, text);
            scope.throw_exception(err);
        }
    }
}

fn op_spawn_kill(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnKill: valid child handle required");
        return;
    };
    let signal = arg_kill_signal(scope, &args, 1);
    let children = core_runtime!(scope).children();
    oam_core::child::child_kill(&children, handle, signal);
}

/// Read the `stdio` option: a 3-element array the JS layer derives from node's
/// `stdio` option, where 0=ignore, 1=inherit, 2=pipe and **anything >= 3 is a
/// DESCRIPTOR NUMBER** -- the `stdio: ['ignore', logFd, logFd]` shape.
///
/// A numbered slot is resolved here rather than in oam_core because only the
/// engine can reach the descriptor registry. Those slots used to collapse to
/// `inherit`, which sent the child's output to the parent's console instead of
/// the file the caller named. An fd that resolves to nothing keeps the old
/// inherit fallback -- it is the same descriptor oam would EBADF on, and a
/// silent inherit is a smaller lie than a dead slot.
///
/// Absent or malformed means node's default, all three piped.
/// `files` is passed in rather than taken from the scope: `core_runtime!`
/// early-returns `()` on failure, so it cannot be used in a function that
/// returns a value.
fn arg_stdio_spec(
    scope: &mut v8::PinScope<'_, '_>,
    opts: Option<v8::Local<'_, v8::Object>>,
    files: &oam_core::SyncFileRegistry,
) -> oam_core::child::StdioSpec {
    let mut spec = oam_core::child::stdio_pipe_all();
    let Some(arr) = opts.and_then(|o| {
        let key = v8::String::new(scope, "stdio")?;
        let val = o.get(scope, key.into())?;
        v8::Local::<v8::Array>::try_from(val).ok()
    }) else {
        return spec;
    };
    for (fd, slot) in spec.iter_mut().enumerate() {
        let Some(code) = arr
            .get_index(scope, fd as u32)
            .and_then(|v| v.number_value(scope))
            .filter(|c| c.is_finite())
        else {
            continue;
        };
        *slot = if code >= 3.0 {
            match dup_stdio_descriptor(files, code as u64) {
                Some(file) => oam_core::child::StdioMode::File(file),
                None => oam_core::child::StdioMode::Inherit,
            }
        } else {
            oam_core::child::StdioMode::from_code(code as u8)
        };
    }
    spec
}

/// Extract an optional signal-name string argument (e.g. "SIGTERM").
fn arg_kill_signal(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    idx: i32,
) -> Option<String> {
    let v = args.get(idx);
    if v.is_string() {
        v.to_string(scope).map(|s| s.to_rust_string_lossy(scope))
    } else {
        None
    }
}

/// Extract a child-registry handle argument. Returns Some only for a finite
/// number >= 0; a non-numeric/undefined/NaN value is None so the caller can
/// reject it instead of silently coercing to handle 0 (a real child).
fn arg_child_handle(
    scope: &mut v8::PinScope<'_, '_>,
    args: &v8::FunctionCallbackArguments<'_>,
    idx: i32,
) -> Option<u64> {
    args.get(idx)
        .number_value(scope)
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n as u64)
}

fn op_spawn_read_stdout(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnReadStdout: valid child handle required");
        return;
    };
    let children = core_runtime!(scope).children();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::child::child_read_stdout(children, handle),
    );
}

fn op_spawn_read_stderr(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnReadStderr: valid child handle required");
        return;
    };
    let children = core_runtime!(scope).children();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::child::child_read_stderr(children, handle),
    );
}

fn op_spawn_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnWrite: valid child handle required");
        return;
    };
    let Some(data) = arg_bytes(scope, &args, 1) else {
        throw_type_error(scope, "spawnWrite: data required");
        return;
    };
    let children = core_runtime!(scope).children();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::child::child_write_stdin(children, handle, data),
    );
}

fn op_spawn_close_stdin(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnCloseStdin: valid child handle required");
        return;
    };
    let children = core_runtime!(scope).children();
    oam_core::child::child_close_stdin(&children, handle);
}

fn op_spawn_wait(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnWait: valid child handle required");
        return;
    };
    let children = core_runtime!(scope).children();
    crate::ops::spawn_handle_op(
        scope,
        &mut rv,
        oam_core::HandleKey::Child(handle),
        oam_core::child::child_wait(children, handle),
    );
}

/// `__oam.node.spawnSetRef(handle, referenced)`: `child.ref()` /
/// `child.unref()` (node's ChildProcess#ref/#unref). The child keeps running
/// either way; only whether its parked wait holds the event loop open
/// changes. Applies to both registries: the plain one and the raw
/// extra-fd/argv0 one, whose wait ops share the same `HandleKey::Child(handle)`
/// key. Piped stdio reads are not filed under it (node keeps those alive
/// after unref() too).
fn op_spawn_set_ref(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnSetRef: valid child handle required");
        return;
    };
    let referenced = args.get(1).boolean_value(scope);
    core_runtime_mut!(scope).set_handle_ref(oam_core::HandleKey::Child(handle), referenced);
}

/// `__oam.node.spawnForget(handle)`: drop the child's handle-ref bookkeeping
/// once its `spawnWait` settled (the child is gone; node drops the handle at
/// that point too). Without it an unref'd child's entry would stay in the
/// runtime's handle map for the rest of the process.
fn op_spawn_forget(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        return;
    };
    core_runtime_mut!(scope).forget_handle(oam_core::HandleKey::Child(handle));
}

// ------------------------------------- extra-fd stdio (the raw-create spawn)
// spawnExtra(command, args, opts, stdioCodes) -> {handle, pid} (synchronous,
// like Node's spawn). stdioCodes is a number per fd: 0=ignore 1=inherit
// 2=child-read(parent writes) 3=child-write(parent reads). Used for
// CDP-over-pipe so a browser child gets numbered fds 3/4, and for every
// async spawn with an `argv0` the plain path cannot carry.
//
// Both shipped families have a backend behind `oam_core::child_extra`:
// child_win.rs (CreateProcessW + the CRT fd table) and child_unix.rs
// (Command + pre_exec dup2). The ops are `cfg(any(windows, unix))` because
// that alias exists nowhere else; there are no stand-in ops for other
// targets.

#[cfg(any(windows, unix))]
fn op_spawn_extra(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    use oam_core::child_extra::StdioFd;
    let Some(command) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "spawnExtra: command required");
        return;
    };
    // A spawn entry point in its own right (extra-fd stdio), not a helper on
    // an already-permitted child -- so it carries the same gate.
    if !check_child_perm(scope, &command) {
        return;
    }
    let child_args = spawn_args_of(scope, args.get(1));
    let opts = spawn_opts_of(args.get(2));
    let cwd = opt_cwd(scope, opts);
    let shell = opt_shell(scope, opts);
    let env_pairs = opt_env_pairs(scope, opts);

    // stdio codes (arg 3): one number per fd. 0-3 are dispositions; anything
    // at or above DESCRIPTOR_CODE_BASE is `base + <descriptor number>`, the
    // `stdio: ['ignore','pipe','pipe', logFd]` form. The offset encoding keeps
    // the two meanings from overlapping -- a bare number would collide with the
    // disposition codes.
    const DESCRIPTOR_CODE_BASE: u32 = 1000;
    let files = core_runtime!(scope).sync_files();
    // Dups stay alive until spawn_extra has handed copies to the child; drop
    // closes ours and leaves the caller's descriptor untouched.
    let mut held: Vec<std::fs::File> = Vec::new();
    let mut stdio: Vec<StdioFd> = Vec::new();
    if let Ok(arr) = v8::Local::<v8::Array>::try_from(args.get(3)) {
        for i in 0..arr.length() {
            let code = arr
                .get_index(scope, i)
                .map(|v| v.uint32_value(scope).unwrap_or(0))
                .unwrap_or(0);
            if code >= DESCRIPTOR_CODE_BASE {
                let target = u64::from(code - DESCRIPTOR_CODE_BASE);
                match dup_stdio_descriptor(&files, target) {
                    Some(file) => {
                        #[cfg(windows)]
                        let raw = {
                            use std::os::windows::io::AsRawHandle;
                            file.as_raw_handle() as isize
                        };
                        #[cfg(unix)]
                        let raw = {
                            use std::os::fd::AsRawFd;
                            file.as_raw_fd()
                        };
                        held.push(file);
                        stdio.push(StdioFd::Descriptor(raw));
                    }
                    // Unresolvable descriptor: the same inherit fallback (and
                    // the same stderr note, from dup_stdio_descriptor) the
                    // 0/1/2 path takes, rather than giving the child NUL.
                    None => stdio.push(StdioFd::Inherit),
                }
                continue;
            }
            stdio.push(match code {
                1 => StdioFd::Inherit,
                2 => StdioFd::ChildRead,
                3 => StdioFd::ChildWrite,
                _ => StdioFd::Ignore,
            });
        }
    }
    if stdio.is_empty() {
        throw_type_error(scope, "spawnExtra: stdio codes required");
        return;
    }

    let detached = opt_detached(scope, opts);
    let windows_hide = opt_windows_hide(scope, opts);
    let windows_verbatim = opt_windows_verbatim(scope, opts);
    // POSIX passes argv as an array either way, so only the Windows arm below
    // reads it; keep the binding's call (and so the JS getter) on both.
    #[cfg(not(windows))]
    let _ = windows_verbatim;

    // Read argv0 from the options object (node's spawn/child_process API).
    let argv0 = opt_argv0(scope, opts);

    // `shell`, as the std path applies it (child::spawn_child): the platform
    // shell becomes the program and the command its one argument; argv0 still
    // names the first token of the child's command line, as node unshifts it
    // after the shell rewrite. This op used to ignore the option, so an argv0
    // or extra-fd spawn with `shell: true` tried to run the command string as
    // a program.
    let (program, program_args) = if shell {
        oam_core::child::shell_command(&command, &child_args)
    } else {
        (command, child_args)
    };

    let reg = core_runtime!(scope).raw_children();
    let ids = core_runtime!(scope).body_ids();
    // Windows hands cmd.exe its command line verbatim (see
    // child_win::spawn_extra_verbatim), and does the same for a caller's
    // windowsVerbatimArguments: true (node's option, libuv's
    // UV_PROCESS_WINDOWS_VERBATIM_ARGUMENTS); POSIX passes argv as an array
    // either way.
    #[cfg(windows)]
    let spawned = if shell || windows_verbatim {
        oam_core::child_extra::spawn_extra_verbatim(
            &program,
            &program_args,
            cwd.as_deref(),
            env_pairs.as_deref(),
            &stdio,
            detached,
            windows_hide,
            argv0.as_deref(),
        )
    } else {
        oam_core::child_extra::spawn_extra(
            &program,
            &program_args,
            cwd.as_deref(),
            env_pairs.as_deref(),
            &stdio,
            detached,
            windows_hide,
            argv0.as_deref(),
        )
    };
    #[cfg(unix)]
    let spawned = oam_core::child_extra::spawn_extra(
        &program,
        &program_args,
        cwd.as_deref(),
        env_pairs.as_deref(),
        &stdio,
        detached,
        windows_hide,
        argv0.as_deref(),
    );
    match spawned {
        Ok(child) => {
            let handle = ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let pid = child.pid;
            reg.lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(handle, child);
            let json = serde_json::json!({ "handle": handle, "pid": pid });
            if let Some(s) = v8::String::new(scope, &json.to_string()) {
                rv.set(s.into());
            }
        }
        Err(msg) => {
            // The failure shape the plain spawn op throws (a JSON error body
            // on an Error), so the JS layer parses one form from both.
            let text = v8::String::new(scope, &msg).unwrap();
            let err = v8::Exception::error(scope, text);
            scope.throw_exception(err);
        }
    }
}

#[cfg(any(windows, unix))]
fn op_spawn_extra_read(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnExtraRead: valid child handle required");
        return;
    };
    let fd = args.get(1).uint32_value(scope).unwrap_or(0);
    let reg = core_runtime!(scope).raw_children();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::child_extra::raw_read(reg, handle, fd),
    );
}

#[cfg(any(windows, unix))]
fn op_spawn_extra_write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnExtraWrite: valid child handle required");
        return;
    };
    let fd = args.get(1).uint32_value(scope).unwrap_or(0);
    let Some(data) = arg_bytes(scope, &args, 2) else {
        throw_type_error(scope, "spawnExtraWrite: data required");
        return;
    };
    let reg = core_runtime!(scope).raw_children();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::child_extra::raw_write(reg, handle, fd, data),
    );
}

#[cfg(any(windows, unix))]
fn op_spawn_extra_close_fd(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnExtraCloseFd: valid child handle required");
        return;
    };
    let fd = args.get(1).uint32_value(scope).unwrap_or(0);
    let reg = core_runtime!(scope).raw_children();
    oam_core::child_extra::raw_close_fd(&reg, handle, fd);
}

#[cfg(any(windows, unix))]
fn op_spawn_extra_wait(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnExtraWait: valid child handle required");
        return;
    };
    let reg = core_runtime!(scope).raw_children();
    crate::ops::spawn_handle_op(
        scope,
        &mut rv,
        oam_core::HandleKey::Child(handle),
        oam_core::child_extra::raw_wait(reg, handle),
    );
}

#[cfg(any(windows, unix))]
fn op_spawn_extra_kill(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "spawnExtraKill: valid child handle required");
        return;
    };
    let signal = arg_kill_signal(scope, &args, 1);
    let reg = core_runtime!(scope).raw_children();
    oam_core::child_extra::raw_kill(&reg, handle, signal);
}

// ================================================================ cluster

fn op_cluster_fork(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(script_path) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "clusterFork: script path required");
        return;
    };
    // Fork re-execs this runtime with `script_path` as argv, so the child is
    // gated on the script it will run -- the same escape hatch spawn would be.
    if !check_child_perm(scope, &script_path) {
        return;
    }
    let Some(worker_id) = arg_string(scope, &args, 1) else {
        throw_type_error(scope, "clusterFork: worker id required");
        return;
    };
    // The worker's whole environment, as the JS layer built it (cluster_fork
    // clears the inherited one); read by the same reader as the spawn ops'
    // `env`. No object is an empty environment, as it always was here.
    let env_pairs: Vec<(String, String)> = env_pairs_of(scope, args.get(2)).unwrap_or_default();
    let rt = core_runtime!(scope);
    let children = rt.children();
    let ids = rt.body_ids();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::cluster::cluster_fork(children, ids, script_path, worker_id, env_pairs),
    );
}

fn op_cluster_worker_wait(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "clusterWorkerWait: valid child handle required");
        return;
    };
    let children = core_runtime!(scope).children();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::cluster::cluster_worker_wait(children, handle),
    );
}

fn op_cluster_worker_kill(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(handle) = arg_child_handle(scope, &args, 0) else {
        throw_type_error(scope, "clusterWorkerKill: valid child handle required");
        return;
    };
    let signal = arg_kill_signal(scope, &args, 1);
    let children = core_runtime!(scope).children();
    oam_core::cluster::cluster_worker_kill(&children, handle, signal);
}

fn op_cluster_is_worker(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // `__oam.node.clusterIsWorker()`: the cluster worker id this process was
    // forked with, or `undefined` for a process that is no worker. Taken out
    // of the environment as it is read, as node deletes NODE_UNIQUE_ID during
    // worker bootstrap (and as op_fork_ipc_port does its own variable): the
    // worker's children and worker threads must not read as workers of this
    // primary. Called once per process, at startup (installRuntimeGlobals).
    let Some(id) = oam_core::cluster::worker_id_from_env() else {
        return;
    };
    set_process_env(oam_core::cluster::WORKER_ID_VAR, None);
    if let Some(id) = v8::String::new(scope, &id) {
        rv.set(id.into());
    }
}

// ================================================================ dns

/// The one name the dns ops answer without asking a resolver: a name with a
/// NUL byte in it. The C resolvers read a name only up to the NUL, so they
/// would look up a name other than the one given; node reports ENOTFOUND for
/// it (measured on node v22.22.2, Windows: `dns.lookup('a\0b', cb)` and
/// `dns.resolve4('a\0b', cb)` both call back with code ENOTFOUND).
///
/// The failure is the op's REJECTION, not a throw: node delivers every
/// resolution failure to the callback (or the promise), and a synchronous
/// throw out of `dns.lookup()` / `dns.resolve*()` is one no caller catches.
/// An empty or over-long name is no longer refused here at all -- the
/// resolver answers those with its own code (`dns_lookup` / `dns_resolve`).
fn nul_in_hostname(hostname: &str) -> Option<oam_core::OpOutcome> {
    if !hostname.contains('\0') {
        return None;
    }
    let message = format!("ENOTFOUND {hostname}");
    Some(oam_core::OpOutcome::node_failed("ENOTFOUND", message))
}

fn op_dns_lookup(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let hostname: String = args.get(0).to_rust_string_lossy(scope);
    if let Some(refused) = nul_in_hostname(&hostname) {
        crate::ops::spawn_op(scope, &mut rv, async move { refused });
        return;
    }

    let family = if args.get(1).is_number() {
        args.get(1).number_value(scope).unwrap_or(0.0) as i32
    } else {
        0
    };
    let all = args.get(2).is_true();
    // args[3]: node's `hints`, the platform's AI_* bits (see
    // oam_core::dns::dns_lookup).
    let flags = if args.get(3).is_number() {
        args.get(3).number_value(scope).unwrap_or(0.0) as i32
    } else {
        0
    };
    // node's GetAddrInfo hands getaddrinfo the UTS #46 ToASCII form.
    let name = ada_url::Idna::ascii(&hostname);

    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::dns::dns_lookup(hostname, name, family, all, flags),
    );
}

/// `dns.lookupService(address, port)`: getnameinfo. The JS side has
/// validated both as node does (an IP literal; a port 0..=65535).
fn op_dns_lookup_service(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let address = args.get(0).to_rust_string_lossy(scope);
    let port = args
        .get(1)
        .uint32_value(scope)
        .and_then(|port| u16::try_from(port).ok())
        .unwrap_or(0);
    crate::ops::spawn_threadpool_op(
        scope,
        &mut rv,
        oam_core::dns::dns_lookup_service(address, port),
    );
}

/// Which node dns API a call came through (0 callback, 1 promises, or a
/// Resolver instance's id from `dnsResolverNew`); it picks the channel, see
/// `oam_core::dns::Api`.
fn dns_api(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> oam_core::dns::Api {
    oam_core::dns::Api::from_index(value.uint32_value(scope).unwrap_or(0))
}

fn op_dns_resolve(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let hostname: String = args.get(0).to_rust_string_lossy(scope);
    if let Some(refused) = nul_in_hostname(&hostname) {
        crate::ops::spawn_op(scope, &mut rv, async move { refused });
        return;
    }
    let rrtype: String = args.get(1).to_rust_string_lossy(scope);
    let api = dns_api(scope, args.get(2));
    let instances = core_runtime!(scope).dns_instances();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::dns::dns_resolve(&instances, hostname, rrtype, api),
    );
}

fn op_dns_reverse(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let ip: String = args.get(0).to_rust_string_lossy(scope);
    let api = dns_api(scope, args.get(1));
    let instances = core_runtime!(scope).dns_instances();
    crate::ops::spawn_op(
        scope,
        &mut rv,
        oam_core::dns::dns_reverse(&instances, ip, api),
    );
}

/// `dns.getServers()` -- SYNCHRONOUS in node (it returns an array, not a
/// promise), so this reads the captured config directly rather than going
/// through spawn_op.
fn op_dns_get_servers(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let api = dns_api(scope, args.get(0));
    let instances = core_runtime!(scope).dns_instances();
    let servers = oam_core::dns::dns_get_servers(&instances, api);
    let out = v8::Array::new(scope, servers.len() as i32);
    for (i, server) in servers.iter().enumerate() {
        let Some(value) = v8::String::new(scope, server) else {
            continue;
        };
        out.set_index(scope, i as u32, value.into());
    }
    rv.set(out.into());
}

/// `dns.setServers()` / `dns.promises.setServers()` (the API in argument 0)
/// -- replaces that API's default channel. The JS
/// side has already validated and parsed node's string forms (ResolverBase
/// .setServers) and hands over `[[address, port], ...]` as JSON, so anything
/// unparseable here is an internal error, not a caller one.
fn op_dns_set_servers(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let api = dns_api(scope, args.get(0));
    let json = args.get(1).to_rust_string_lossy(scope);
    let parsed: Result<Vec<(String, u16)>, _> = serde_json::from_str(&json);
    let servers: Option<Vec<(std::net::IpAddr, u16)>> = parsed.ok().and_then(|list| {
        list.into_iter()
            .map(|(ip, port)| ip.parse().ok().map(|ip| (ip, port)))
            .collect()
    });
    match servers {
        Some(servers) => {
            let instances = core_runtime!(scope).dns_instances();
            oam_core::dns::dns_set_servers(&instances, api, &servers);
        }
        None => throw_type_error(scope, "dnsSetServers: expected [[address, port], ...]"),
    }
}

/// `new dns.Resolver(options)` / `new dns.promises.Resolver(options)`: a new
/// instance channel, returning its id. The JS side has validated the options
/// as node's ResolverBase does (timeout -1..=i32::MAX, tries >= 1,
/// maxTimeout a uint32), so the values arrive in range. An argument that is
/// not a number takes node's default (timeout -1, tries 4, maxTimeout 0):
/// int32_value / uint32_value read `undefined` as 0, never as the fallback.
fn op_dns_resolver_new(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let timeout = args.get(0);
    let timeout_ms = timeout
        .is_number()
        .then(|| timeout.int32_value(scope))
        .flatten()
        .unwrap_or(-1);
    let tries = args.get(1);
    let tries = tries
        .is_number()
        .then(|| tries.uint32_value(scope))
        .flatten()
        .unwrap_or(4);
    let max_timeout = args.get(2);
    let max_timeout_ms = max_timeout
        .is_number()
        .then(|| max_timeout.uint32_value(scope))
        .flatten()
        .unwrap_or(0);
    let instances = core_runtime!(scope).dns_instances();
    let id = oam_core::dns::dns_resolver_new(&instances, timeout_ms, tries, max_timeout_ms);
    rv.set(v8::Integer::new_from_unsigned(scope, id).into());
}

/// A Resolver instance was collected (its FinalizationRegistry callback).
fn op_dns_resolver_free(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    if let Some(id) = args.get(0).uint32_value(scope) {
        let instances = core_runtime!(scope).dns_instances();
        oam_core::dns::dns_resolver_free(&instances, id);
    }
}

/// `resolver.cancel()`: the instance's pending queries fail ECANCELLED.
fn op_dns_cancel(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let api = dns_api(scope, args.get(0));
    let instances = core_runtime!(scope).dns_instances();
    oam_core::dns::dns_cancel(&instances, api);
}

/// `resolver.setLocalAddress()`: argument 1 is the IPv4 address and argument 2
/// the IPv6 one, each "" for "any". The JS side has already applied node's
/// rules (which argument is which family, two of one family refused), so an
/// address that does not parse here is an internal error.
fn op_dns_set_local_address(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let api = dns_api(scope, args.get(0));
    let v4 = args.get(1).to_rust_string_lossy(scope);
    let v6 = args.get(2).to_rust_string_lossy(scope);
    let parse_v4 = |s: &str| (!s.is_empty()).then(|| s.parse::<std::net::Ipv4Addr>());
    let parse_v6 = |s: &str| (!s.is_empty()).then(|| s.parse::<std::net::Ipv6Addr>());
    match (parse_v4(&v4).transpose(), parse_v6(&v6).transpose()) {
        (Ok(v4), Ok(v6)) => {
            let instances = core_runtime!(scope).dns_instances();
            oam_core::dns::dns_set_local_address(
                &instances,
                api,
                oam_core::dns::LocalAddrs { v4, v6 },
            );
        }
        _ => throw_type_error(
            scope,
            "dnsSetLocalAddress: expected an IPv4 and an IPv6 address",
        ),
    }
}

// ============================================================== stdin

fn op_stdin_read(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    // The same per-handle ref accounting a socket's read uses, under the
    // stdin key. One op spans the whole of `oam_core::stdin_read`, the
    // retries the pending-read gate drives included: when a console-mode
    // switch cancels the blocked read, the discarded result is dropped and
    // the read re-issued INSIDE this same op. So the id stays valid across a
    // cancel, the gate and the handle bookkeeping never race over it, a read
    // retired by `stdinSetRef(false)` stays retired across those retries, and
    // a cancel never resurrects one.
    crate::ops::spawn_handle_op(
        scope,
        &mut rv,
        oam_core::HandleKey::Stdin,
        oam_core::stdin_read(),
    );
}

/// `__oam.node.stdinSetRef(referenced)`: node's `process.stdin.ref()` /
/// `.unref()`, and what destroying the stream does. A blocking stdin read
/// cannot be cancelled, so retiring it means dropping it from the event
/// loop's in-flight count -- the read still completes if data arrives.
fn op_stdin_set_ref(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let referenced = args.get(0).boolean_value(scope);
    core_runtime_mut!(scope).set_handle_ref(oam_core::HandleKey::Stdin, referenced);
}

/// `__oam.node.stdinHandleType()`: what fd 0 is -- "TTY", "FILE", "PIPE" or
/// "UNKNOWN", libuv's `uv_guess_handle` names. node builds `process.stdin`'s
/// class from it, and the class decides whether EOF is followed by 'close'
/// (see `oam_core::stdin::HandleType`).
fn op_stdin_handle_type(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let name = oam_core::stdin::stdin_handle_type().as_str();
    let val = v8::String::new(scope, name).unwrap();
    rv.set(val.into());
}

// ============================================================== os extended

/// `__oam.node.osRelease(version)`: uname's `release` field for `os.release()`,
/// or, when `version` is true, its `version` field for `os.version()` (the
/// kernel build string on unix; see `os_version` for Windows).
fn op_os_release(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let release = if args.get(0).is_true() {
        os_version()
    } else {
        os_release()
    };
    let val = v8::String::new(scope, &release).unwrap();
    rv.set(val.into());
}

fn op_os_total_mem(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    rv.set(v8::Number::new(scope, total_mem() as f64).into());
}

fn op_os_free_mem(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    rv.set(v8::Number::new(scope, free_mem() as f64).into());
}

/// `os.getPriority(pid)`: the priority on node's scale, or the libuv code
/// name of the failure (a string) for node_compat.js to raise as
/// ERR_SYSTEM_ERROR. The pid is validated as an int32 in JS first.
fn op_os_get_priority(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let pid = args.get(0).int32_value(scope).unwrap_or(0);
    match oam_core::priority::get_priority(pid) {
        Ok(p) => rv.set(v8::Integer::new(scope, p).into()),
        Err(code) => rv.set(v8::String::new(scope, code).unwrap().into()),
    }
}

/// `os.setPriority(pid, priority)`: undefined on success, else the libuv
/// code name, as for `op_os_get_priority`.
fn op_os_set_priority(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let pid = args.get(0).int32_value(scope).unwrap_or(0);
    let priority = args.get(1).int32_value(scope).unwrap_or(0);
    if let Err(code) = oam_core::priority::set_priority(pid, priority) {
        rv.set(v8::String::new(scope, code).unwrap().into());
    }
}

#[cfg(windows)]
fn os_release() -> String {
    #[repr(C)]
    #[allow(non_snake_case)]
    #[allow(clippy::upper_case_acronyms)]
    struct OSVERSIONINFOW {
        dwOSVersionInfoSize: u32,
        dwMajorVersion: u32,
        dwMinorVersion: u32,
        dwBuildNumber: u32,
        dwPlatformId: u32,
        szCSDVersion: [u16; 128],
    }

    // ABI: the signature matches the ntdll RtlGetVersion ABI (one
    // OSVERSIONINFOW* in, NTSTATUS out); the `#[repr(C)]` OSVERSIONINFOW
    // mirrors the OS layout so the fields it fills line up.
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OSVERSIONINFOW) -> i32;
    }

    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        dwMajorVersion: 0,
        dwMinorVersion: 0,
        dwBuildNumber: 0,
        dwPlatformId: 0,
        szCSDVersion: [0; 128],
    };
    // SAFETY: `info` is a live stack OSVERSIONINFOW with `dwOSVersionInfoSize`
    // set to its own size before the call, as the API requires; `&mut info` is
    // valid for the out-write. RtlGetVersion succeeds on a correctly-sized
    // struct, so the (ignored) NTSTATUS is not needed.
    unsafe { RtlGetVersion(&mut info) };
    format!(
        "{}.{}.{}",
        info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
    )
}

/// The kernel release, uname(2)'s `release` field (what `uname -r` prints):
/// read through sysinfo (uname on linux, the `kern.osrelease` sysctl on
/// macOS), once per process -- it cannot change while the process runs. This
/// used to spawn a `uname -r` child on every `os.release()` / `os.version()`
/// call, and answered "" wherever no `uname` was on PATH.
#[cfg(not(windows))]
fn os_release() -> String {
    static RELEASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RELEASE
        .get_or_init(|| sysinfo::System::kernel_version().unwrap_or_default())
        .clone()
}

/// Windows has no uname: `os.version()` stays the `os.release()` string there
/// (node answers the product name; docs/node-divergences.md entry 15).
#[cfg(windows)]
fn os_version() -> String {
    os_release()
}

/// uname's `version` field, which is what node's `os.version()` returns on
/// unix (libuv's uv_os_uname).
///
/// Read once per process (it cannot change while the process runs), in
/// process through uname(2) itself, as libuv does -- no `uname -v` child, so
/// the answer depends neither on PATH nor on a child-process grant.
#[cfg(not(windows))]
fn os_version() -> String {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION
        .get_or_init(|| {
            rustix::system::uname()
                .version()
                .to_string_lossy()
                .into_owned()
        })
        .clone()
}

#[cfg(windows)]
#[repr(C)]
#[allow(non_snake_case)]
#[allow(clippy::upper_case_acronyms)]
struct MEMORYSTATUSEX {
    dwLength: u32,
    dwMemoryLoad: u32,
    ullTotalPhys: u64,
    ullAvailPhys: u64,
    ullTotalPageFile: u64,
    ullAvailPageFile: u64,
    ullTotalVirtual: u64,
    ullAvailVirtual: u64,
    ullAvailExtendedVirtual: u64,
}

// ABI: the signature matches the kernel32 GlobalMemoryStatusEx ABI (one
// MEMORYSTATUSEX* in, BOOL out); the `#[repr(C)]` MEMORYSTATUSEX mirrors the
// OS struct so the filled fields align.
#[cfg(windows)]
unsafe extern "system" {
    fn GlobalMemoryStatusEx(lpBuffer: *mut MEMORYSTATUSEX) -> i32;
}

#[cfg(windows)]
fn mem_status() -> MEMORYSTATUSEX {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };
    // SAFETY: `status` is a live stack MEMORYSTATUSEX with `dwLength` set to
    // its own size before the call, as the API requires; `&mut status` is valid
    // for the out-write. The BOOL result is ignored because a correctly-sized
    // struct does not fail here.
    unsafe { GlobalMemoryStatusEx(&mut status) };
    status
}

#[cfg(windows)]
fn total_mem() -> u64 {
    mem_status().ullTotalPhys
}

#[cfg(windows)]
fn free_mem() -> u64 {
    mem_status().ullAvailPhys
}

#[cfg(target_os = "linux")]
fn total_mem() -> u64 {
    use std::fs;
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse::<u64>().ok())
                .map(|kb| kb * 1024)
        })
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn free_mem() -> u64 {
    use std::fs;
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemAvailable:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse::<u64>().ok())
                .map(|kb| kb * 1024)
        })
        .unwrap_or(0)
}

// ======================================================== V8 heap statistics

fn op_heap_statistics(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let stats = scope.get_heap_statistics();
    let obj = v8::Object::new(scope);
    let pairs: &[(&str, usize)] = &[
        ("total_heap_size", stats.total_heap_size()),
        (
            "total_heap_size_executable",
            stats.total_heap_size_executable(),
        ),
        ("total_physical_size", stats.total_physical_size()),
        ("total_available_size", stats.total_available_size()),
        ("used_heap_size", stats.used_heap_size()),
        ("heap_size_limit", stats.heap_size_limit()),
        ("malloced_memory", stats.malloced_memory()),
        ("peak_malloced_memory", stats.peak_malloced_memory()),
        (
            "does_zap_garbage",
            if stats.does_zap_garbage() { 1 } else { 0 },
        ),
        (
            "number_of_native_contexts",
            stats.number_of_native_contexts(),
        ),
        (
            "number_of_detached_contexts",
            stats.number_of_detached_contexts(),
        ),
        ("external_memory", stats.external_memory()),
    ];
    for (key, val) in pairs {
        let k = v8::String::new(scope, key).unwrap();
        let v = v8::Number::new(scope, *val as f64);
        obj.set(scope, k.into(), v.into());
    }
    rv.set(obj.into());
}

// ========================================================== V8 heap snapshots

/// heapSnapshot() -> Uint8Array: a heap snapshot of THIS isolate, serialized
/// as the `.heapsnapshot` JSON Chrome DevTools loads. Backs
/// `v8.getHeapSnapshot()`, which node also takes synchronously at the call
/// (createHeapSnapshotStream) and only then streams out.
///
/// The JSON is collected whole rather than streamed into JS: V8 serializes
/// the snapshot in one synchronous pass (`HeapSnapshot::Serialize`), so there
/// is no point at which JS could run between chunks anyway, and holding the
/// bytes is what lets the stream hand them out on demand. It goes through the
/// v8 crate's safe `take_heap_snapshot`, which takes the snapshot with V8's
/// default options and deletes it once serialized -- no FFI of our own.
fn op_heap_snapshot(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let mut json = Vec::new();
    let mut ended = false;
    scope.take_heap_snapshot(|chunk| {
        // An empty chunk is the end-of-stream sentinel (see `snapshot_failed`).
        ended |= chunk.is_empty();
        json.extend_from_slice(chunk);
        true
    });
    if !ended {
        snapshot_failed(scope);
        return;
    }
    if let Some(array) = bytes_to_uint8array(scope, json) {
        rv.set(array);
    }
}

/// A name that is one file directly in the cwd: not empty, not `.` or `..`,
/// and with no separator (`/`, `\`) and no `:` (a Windows drive-relative
/// `C:x` or a stream name).
fn is_bare_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':'])
}

#[cfg(test)]
mod is_bare_file_name_tests {
    use super::is_bare_file_name;

    #[test]
    fn only_a_file_directly_in_the_cwd_is_bare() {
        assert!(is_bare_file_name(
            "Heap.20261122.101500.1234.0.001.heapsnapshot"
        ));
        assert!(!is_bare_file_name(""));
        assert!(!is_bare_file_name("."));
        assert!(!is_bare_file_name(".."));
        assert!(!is_bare_file_name("/etc/x"));
        assert!(!is_bare_file_name("../x"));
        assert!(!is_bare_file_name("dir/x"));
        assert!(!is_bare_file_name("dir\\x"));
        assert!(!is_bare_file_name("C:x"));
    }
}

/// fsWriteHeapSnapshot(path, isDefaultName) -> undefined: a heap snapshot of
/// this isolate, streamed straight into `path` -- node's `WriteSnapshot`
/// (src/heap_utils.cc), which opens O_WRONLY|O_CREAT|O_TRUNC with mode 0600
/// and writes each chunk V8 hands its OutputStream. Streaming to the file,
/// not collecting first, keeps a snapshot of a large heap from needing a
/// second copy of itself in memory.
///
/// A failed open throws node's `open` system error naming the path as node's
/// binding shows it (resolved on Windows, `ToNamespacedPath`). The write
/// permission is checked where node checks it: on the path, or -- for the
/// generated `Heap.*.heapsnapshot` name, which node writes into the cwd --
/// on the cwd itself, in which case `path` must be a bare file name
/// ([`is_bare_file_name`]) or the op throws.
fn op_fs_write_heap_snapshot(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(name) = arg_string(scope, &args, 0) else {
        throw_type_error(scope, "fsWriteHeapSnapshot requires a path");
        return;
    };
    let path = if args.get(1).is_true() {
        // The cwd check covers only a file directly in the cwd, so the
        // default-name form takes nothing else: a name with a directory part
        // (or `..`) would be written wherever it pointed with no check on
        // that place. The generated name never has one.
        if !is_bare_file_name(&name) {
            throw_type_error(
                scope,
                "fsWriteHeapSnapshot: a default name is a file name in the cwd",
            );
            return;
        }
        // node: THROW_IF_INSUFFICIENT_PERMISSIONS(kFileSystemWrite, cwd).
        let cwd = std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !check_fs_as_given(scope, &cwd, FsAccess::Write) {
            return;
        }
        oam_core::FsPath::new(name)
    } else {
        let Some(path) = fs_path_of(scope, name, FsAccess::Write) else {
            return;
        };
        path
    };
    let flags = oam_core::open_options_for("w");
    let file = match flags.open_with_mode(&path, 0o600) {
        Ok(file) => file,
        Err(e) => {
            throw_fs_error(scope, oam_core::FsSite::Open(flags), "open", &path, &e);
            return;
        }
    };
    let mut out = std::io::BufWriter::new(file);
    let mut failed: Option<std::io::Error> = None;
    let mut ended = false;
    scope.take_heap_snapshot(|chunk| {
        // An empty chunk is the end-of-stream sentinel (see `snapshot_failed`).
        ended |= chunk.is_empty();
        // Returning false aborts the serialization (kAbort): once a write has
        // failed there is no file worth finishing.
        match std::io::Write::write_all(&mut out, chunk) {
            Ok(()) => true,
            Err(e) => {
                failed = Some(e);
                false
            }
        }
    });
    if failed.is_none() && !ended {
        // No snapshot was taken, so nothing was written: drop the empty file
        // this op created rather than leave a 0-byte `.heapsnapshot` behind
        // under a name that looks like a result. Best effort -- the throw
        // below is what reports the failure.
        drop(out);
        let _ = std::fs::remove_file(&path);
        snapshot_failed(scope);
        return;
    }
    let flushed = match failed {
        Some(e) => Err(e),
        None => std::io::Write::flush(&mut out),
    };
    if let Err(e) = flushed {
        throw_fd_error(scope, "write", &e);
    }
}

/// Throws for a heap snapshot V8 could not take. The v8 crate's
/// `take_heap_snapshot` returns WITHOUT calling the callback at all when
/// `HeapProfiler::TakeHeapSnapshot` yields null (its binding.cc: "Snapshotting
/// failed, probably OOM"); on success V8's serializer always ends with
/// `EndOfStream`, which reaches the callback as an empty chunk, and it never
/// writes an empty data chunk. So "no empty chunk seen" (with no write abort
/// of ours) means no snapshot. node CHECKs the snapshot pointer and aborts
/// there; an Error is the closest a caller can handle, and either way no
/// empty result is handed out as if it were a snapshot.
fn snapshot_failed(scope: &mut v8::PinScope<'_, '_>) {
    let message = v8::String::new(scope, "heap snapshot failed").unwrap();
    let exception = v8::Exception::error(scope, message);
    scope.throw_exception(exception);
}

/// The sequence number in a generated diagnostic file name
/// (`Heap.<date>.<time>.<pid>.<tid>.<seq>.heapsnapshot`). node keeps ONE
/// counter per process (DiagnosticFilename's static `seq`), shared by every
/// thread, so a worker's snapshot continues the main thread's numbering
/// (measured: main 001..003, then the worker's 004). Hence a process-wide
/// static here rather than per-isolate state. First call returns 1.
static DIAGNOSTIC_FILE_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn op_heap_snapshot_seq(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let seq = DIAGNOSTIC_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    rv.set(v8::Number::new(scope, f64::from(seq)).into());
}

// ============================================================= process RSS

fn op_process_rss(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    rv.set(v8::Number::new(scope, process_rss() as f64).into());
}

#[cfg(windows)]
fn process_rss() -> usize {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct PROCESS_MEMORY_COUNTERS {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
    }

    // ABI: the signatures match the kernel32 ABI (K32GetProcessMemoryInfo:
    // HANDLE + PROCESS_MEMORY_COUNTERS* + DWORD size; GetCurrentProcess: no
    // args -> pseudo-handle). The `#[repr(C)]` PROCESS_MEMORY_COUNTERS mirrors
    // the OS layout.
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(
            hProcess: isize,
            ppsmemCounters: *mut PROCESS_MEMORY_COUNTERS,
            cb: u32,
        ) -> i32;
        fn GetCurrentProcess() -> isize;
    }

    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
    };
    // SAFETY: GetCurrentProcess returns the current-process pseudo-handle (no
    // cleanup needed); `counters` is a live stack struct whose `cb` is set to
    // its own size before the call, and `&mut counters` is valid for an
    // out-write of exactly `cb` bytes. Result ignored -- WorkingSetSize stays 0
    // on the rare failure.
    unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb);
    }
    counters.WorkingSetSize
}

#[cfg(target_os = "linux")]
fn process_rss() -> usize {
    use std::fs;
    fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<usize>().ok())
        // statm counts pages of the RUNNING kernel's size: 4 KiB on x86-64,
        // but 16 KiB or 64 KiB on some arm64 kernels, where a literal 4096
        // under-reported the resident set 4x or 16x.
        .map(|pages| pages.saturating_mul(rustix::param::page_size()))
        .unwrap_or(0)
}

// ============================================================= CPU info
//
// `os.cpus()`: one entry per logical CPU -- model, speed in MHz, and the
// five cumulative time counters node reports, in milliseconds. Each
// platform follows libuv 1.51.0's `uv_cpu_info`, the libuv node v22.22.2
// shipped when this was ported (src/win/util.c, src/unix/linux.c,
// src/unix/darwin.c; MIT, notice in THIRD_PARTY_LICENSES.md under
// "libuv"), so a sampler that differences
// two calls reads the same quantities under oam as under node (#441).
// node's lib/os.js folds the same seven values per CPU into these objects
// and answers `[]` when the call fails; node_compat.js does the same with
// the array this op returns.

/// One `os.cpus()` entry, in node's key order.
#[derive(serde::Serialize)]
struct CpuInfo {
    model: String,
    speed: u32,
    times: CpuTimes,
}

/// node's `times`: cumulative milliseconds per state since boot. Windows has
/// no `nice` and macOS no `irq` counter; libuv reports those as 0.
#[derive(serde::Serialize, Debug, Default, PartialEq, Eq)]
struct CpuTimes {
    user: u64,
    nice: u64,
    sys: u64,
    idle: u64,
    irq: u64,
}

fn op_cpu_info(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let json = serde_json::to_string(&cpu_info()).unwrap_or_else(|_| "[]".to_string());
    return_json(scope, &mut rv, &json);
}

/// Windows: one `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION` record, as
/// `NtQuerySystemInformation(SystemProcessorPerformanceInformation)` fills
/// one per logical processor of the caller's processor group. All five
/// counters are 100 ns units, and `kernel` INCLUDES `idle`. winternl.h
/// documents the first three and names the rest Reserved1[2] / Reserved2;
/// libuv reads them as DpcTime, InterruptTime and InterruptCount.
#[cfg(any(windows, test))]
#[repr(C)]
struct SystemProcessorPerformance {
    idle: i64,
    kernel: i64,
    user: i64,
    dpc: i64,
    interrupt: i64,
    interrupt_count: u32,
}

#[cfg(any(windows, test))]
impl SystemProcessorPerformance {
    const ZERO: Self = Self {
        idle: 0,
        kernel: 0,
        user: 0,
        dpc: 0,
        interrupt: 0,
        interrupt_count: 0,
    };

    /// libuv's arithmetic (src/win/util.c): 100 ns to ms, system time as
    /// kernel minus the idle it includes, no `nice`. A counter that is not
    /// positive -- which the kernel does not produce -- reads as 0 rather
    /// than wrapping.
    fn times(&self) -> CpuTimes {
        const TICKS_PER_MS: i64 = 10_000;
        let ms = |ticks: i64| u64::try_from(ticks / TICKS_PER_MS).unwrap_or(0);
        CpuTimes {
            user: ms(self.user),
            nice: 0,
            sys: ms(self.kernel.saturating_sub(self.idle)),
            idle: ms(self.idle),
            irq: ms(self.interrupt),
        }
    }
}

#[cfg(windows)]
fn cpu_info() -> Vec<CpuInfo> {
    const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: u32 = 8;
    // A processor group holds at most 64 logical processors (KAFFINITY is a
    // 64-bit mask) and this class describes the caller's group only, so 64
    // records is a ceiling, not a guess. It cannot be probed for: the
    // kernel fills as many whole records as fit and returns success with
    // ReturnLength set to what it wrote, so an undersized buffer is never
    // reported as STATUS_INFO_LENGTH_MISMATCH (measured on Windows 11
    // arm64). libuv sizes its buffer from GetSystemInfo's processor count
    // and asserts the two agree.
    const MAX_GROUP_CPUS: usize = 64;

    // ABI: the signature matches the ntdll ABI (NtQuerySystemInformation
    // with a class, a byte buffer and its length, and a ReturnLength
    // out-param).
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            SystemInformationClass: u32,
            SystemInformation: *mut u8,
            SystemInformationLength: u32,
            ReturnLength: *mut u32,
        ) -> i32;
    }

    let mut records = [SystemProcessorPerformance::ZERO; MAX_GROUP_CPUS];
    let record_size = std::mem::size_of::<SystemProcessorPerformance>();
    let buf_len = (record_size * MAX_GROUP_CPUS) as u32;
    let mut ret_len: u32 = 0;
    // SAFETY: `records` is a live, zero-initialized array of `#[repr(C)]`
    // records in the class's documented 48-byte layout and `buf_len` is
    // exactly its byte size, so the kernel writes within bounds; `ret_len`
    // is a live out-u32. The class reads system counters and changes
    // nothing.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
            records.as_mut_ptr().cast::<u8>(),
            buf_len,
            &mut ret_len,
        )
    };
    let written = ret_len as usize;
    if status != 0
        || written == 0
        || !written.is_multiple_of(record_size)
        || written > buf_len as usize
    {
        return Vec::new();
    }
    let count = written / record_size;

    // Model and speed per processor from the registry, as libuv reads them
    // (`HARDWARE\DESCRIPTION\System\CentralProcessor\<n>`, one open per
    // processor). node abandons the whole call when one key is unreadable;
    // oam reuses processor 0's values for that entry so the counters are
    // still reported. Processor 0 itself falls back to PROCESSOR_IDENTIFIER
    // and 0 MHz, as before #441.
    let (model0, speed0) = cpu_registry_entry(0).unwrap_or((None, None));
    let model0 =
        model0.unwrap_or_else(|| std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default());
    let speed0 = speed0.unwrap_or(0);
    records[..count]
        .iter()
        .enumerate()
        .map(|(cpu, record)| {
            let (model, speed) = if cpu == 0 {
                (model0.clone(), speed0)
            } else {
                let (model, speed) = cpu_registry_entry(cpu).unwrap_or((None, None));
                (
                    model.unwrap_or_else(|| model0.clone()),
                    speed.unwrap_or(speed0),
                )
            };
            CpuInfo {
                model,
                speed,
                times: record.times(),
            }
        })
        .collect()
}

/// Windows: processor `cpu`'s `ProcessorNameString` (verbatim -- node does not
/// trim it either; older Intel strings carry leading spaces) and `~MHz`, read
/// from `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\<cpu>` the way libuv
/// reads them: the key opened once, both values queried on that handle, the
/// key closed. None when the key cannot be opened; a value that cannot be read
/// is None inside.
#[cfg(windows)]
fn cpu_registry_entry(cpu: usize) -> Option<(Option<String>, Option<u32>)> {
    use std::ptr;

    const KEY_READ: u32 = 0x20019;
    const HKEY_LOCAL_MACHINE: isize = 0x80000002u32 as i32 as isize;

    // ABI: the signatures match the advapi32 registry ABI (RegOpenKeyExW,
    // RegQueryValueExW, RegCloseKey); every pointer argument is validated at
    // its call site below.
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hKey: isize,
            lpSubKey: *const u16,
            ulOptions: u32,
            samDesired: u32,
            phkResult: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hKey: isize,
            lpValueName: *const u16,
            lpReserved: *mut u32,
            lpType: *mut u32,
            lpData: *mut u8,
            lpcbData: *mut u32,
        ) -> i32;
        fn RegCloseKey(hKey: isize) -> i32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// One value of the open key `hkey` into `buf`: the byte count written, or
    /// None when the value is absent or larger than `buf`.
    fn query_value(hkey: isize, name: &str, buf: &mut [u8]) -> Option<usize> {
        let name = to_wide(name);
        let mut len = buf.len() as u32;
        let mut reg_type: u32 = 0;
        // SAFETY: `hkey` is a key the caller opened and has not yet closed.
        // `name` is a live NUL-terminated UTF-16 vec; `buf` is live storage
        // and `len` its length, so the API writes at most `len` bytes into it
        // and updates `len` in place. `reg_type` is a live out-u32; the
        // reserved arg is NULL as required.
        let result = unsafe {
            RegQueryValueExW(
                hkey,
                name.as_ptr(),
                ptr::null_mut(),
                &mut reg_type,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        (result == 0).then_some((len as usize).min(buf.len()))
    }

    let sub_key = to_wide(&format!(
        "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\{cpu}"
    ));
    let mut hkey: isize = 0;

    // SAFETY: `sub_key` is a live NUL-terminated UTF-16 vec valid for the read;
    // `&mut hkey` is a live stack out-handle. HKEY_LOCAL_MACHINE and KEY_READ
    // are the documented predefined-key / access constants. On non-zero (error)
    // the handle is not used; on success `hkey` is closed below.
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub_key.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return None;
    }

    // 512 bytes holds any ProcessorNameString (libuv reads it into 256
    // WCHARs) and the 4-byte ~MHz DWORD.
    let mut buf = [0u8; 512];
    let model = query_value(hkey, "ProcessorNameString", &mut buf).map(|len| {
        let wide: Vec<u16> = buf[..len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .take_while(|&c| c != 0)
            .collect();
        String::from_utf16_lossy(&wide)
    });
    let speed = query_value(hkey, "~MHz", &mut buf).and_then(|len| {
        let dword: [u8; 4] = buf.get(..len)?.get(..4)?.try_into().ok()?;
        Some(u32::from_le_bytes(dword))
    });
    // SAFETY: `hkey` was successfully opened by RegOpenKeyExW above and has not
    // been closed; closing it exactly once here releases the key. The return is
    // not needed.
    unsafe { RegCloseKey(hkey) };

    Some((model, speed))
}

/// Linux: the `cpu<N>` lines of /proc/stat as libuv reads them
/// (src/unix/linux.c `uv_cpu_info`): after the label, column 0 is user, 1
/// nice, 2 system, 3 idle, 4 iowait (skipped) and 5 irq (hard IRQs only;
/// softirq, steal and the guest columns are not added). The columns are
/// USER_HZ ticks, which the kernel fixes at 100 for the /proc ABI, so a tick
/// is 10 ms; libuv hard-codes the same multiplier. The kernel lists online
/// CPUs only, which is also node's count. Returns (processor number, times)
/// sorted by processor number; the aggregate `cpu ` line is skipped.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(text: &str) -> Vec<(usize, CpuTimes)> {
    const MS_PER_TICK: u64 = 10;
    let mut cpus: Vec<(usize, CpuTimes)> = text
        .lines()
        .filter_map(|line| {
            let (label, columns) = line.strip_prefix("cpu")?.split_once(' ')?;
            let cpu: usize = label.parse().ok()?;
            let mut ticks = columns.split_whitespace().map(|c| c.parse::<u64>().ok());
            let mut next = || ticks.next().flatten();
            let user = next()?;
            let nice = next()?;
            let sys = next()?;
            let idle = next()?;
            let _iowait = next()?;
            let irq = next()?;
            Some((
                cpu,
                CpuTimes {
                    user: user.saturating_mul(MS_PER_TICK),
                    nice: nice.saturating_mul(MS_PER_TICK),
                    sys: sys.saturating_mul(MS_PER_TICK),
                    idle: idle.saturating_mul(MS_PER_TICK),
                    irq: irq.saturating_mul(MS_PER_TICK),
                },
            ))
        })
        .collect();
    cpus.sort_by_key(|(cpu, _)| *cpu);
    cpus
}

/// Linux: the blank-line-separated blocks of /proc/cpuinfo that carry a
/// `processor` number, with that number.
#[cfg(any(target_os = "linux", test))]
fn proc_cpuinfo_blocks(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.split("\n\n").filter_map(|block| {
        let cpu = block
            .lines()
            .find_map(|line| line.strip_prefix("processor"))?
            .split_once(':')?
            .1
            .trim()
            .parse()
            .ok()?;
        Some((cpu, block))
    })
}

/// Linux: the model of each /proc/cpuinfo block, keyed by processor number.
/// libuv picks one marker per architecture when it is compiled; the same
/// markers are tried here in order at runtime, so one build covers every
/// architecture: "model name" (x86, arm), "Processor" (older arm), "CPU
/// part" (aarch64: a part code, translated through `arm_part_name`), "cpu
/// model" (mips), "cpu family" (loongarch), "cpu" (powerpc). A block with
/// none of them is "unknown", as libuv's is. Where libuv differs: it
/// reports the FIRST block's model for every CPU (an artefact of its model
/// dedup) and cuts a name at 63 bytes; oam reports each block's own name
/// whole. And libuv compiles in ONE marker per architecture (aarch64 reads
/// only "CPU part"), where oam tries them all: an aarch64 block that also
/// carries a "model name" or "Processor" line is named from that line here
/// and from the part table in node.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_cpuinfo_models(text: &str) -> Vec<(usize, String)> {
    const ARM_PART: &str = "CPU part\t: ";
    const MARKERS: [&str; 6] = [
        "model name\t: ",
        "Processor\t: ",
        ARM_PART,
        "cpu model\t\t: ",
        "cpu family\t\t: ",
        "cpu\t\t: ",
    ];
    proc_cpuinfo_blocks(text)
        .map(|(cpu, block)| {
            let model = MARKERS.iter().find_map(|marker| {
                let value = block.lines().find_map(|line| line.strip_prefix(marker))?;
                Some(if *marker == ARM_PART {
                    arm_part_name(value.trim()).to_string()
                } else {
                    value.trim().to_string()
                })
            });
            (cpu, model.unwrap_or_else(|| "unknown".to_string()))
        })
        .collect()
}

/// Linux: the `cpu MHz` of each /proc/cpuinfo block (x86 writes one), keyed
/// by processor number -- oam's speed where cpufreq is absent.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_cpuinfo_mhz(text: &str) -> Vec<(usize, u32)> {
    proc_cpuinfo_blocks(text)
        .filter_map(|(cpu, block)| {
            let mhz: f64 = block
                .lines()
                .find(|line| line.starts_with("cpu MHz"))?
                .split_once(':')?
                .1
                .trim()
                .parse()
                .ok()?;
            Some((cpu, mhz as u32))
        })
        .collect()
}

/// Linux: the model name node reports for an aarch64 `CPU part` code --
/// libuv's table (src/unix/linux.c, `parts`), reproduced so the two
/// runtimes name a core the same way. A code it does not list is
/// "unknown"; as of libuv 1.51.0 that is every Apple, Qualcomm and
/// post-2020 Arm core.
#[cfg(any(target_os = "linux", test))]
fn arm_part_name(code: &str) -> &'static str {
    const PARTS: &[(&str, &str)] = &[
        ("0x811", "ARM810"),
        ("0x920", "ARM920"),
        ("0x922", "ARM922"),
        ("0x926", "ARM926"),
        ("0x940", "ARM940"),
        ("0x946", "ARM946"),
        ("0x966", "ARM966"),
        ("0xa20", "ARM1020"),
        ("0xa22", "ARM1022"),
        ("0xa26", "ARM1026"),
        ("0xb02", "ARM11 MPCore"),
        ("0xb36", "ARM1136"),
        ("0xb56", "ARM1156"),
        ("0xb76", "ARM1176"),
        ("0xc05", "Cortex-A5"),
        ("0xc07", "Cortex-A7"),
        ("0xc08", "Cortex-A8"),
        ("0xc09", "Cortex-A9"),
        // libuv: "Originally A12"
        ("0xc0d", "Cortex-A17"),
        ("0xc0f", "Cortex-A15"),
        ("0xc0e", "Cortex-A17"),
        ("0xc14", "Cortex-R4"),
        ("0xc15", "Cortex-R5"),
        ("0xc17", "Cortex-R7"),
        ("0xc18", "Cortex-R8"),
        ("0xc20", "Cortex-M0"),
        ("0xc21", "Cortex-M1"),
        ("0xc23", "Cortex-M3"),
        ("0xc24", "Cortex-M4"),
        ("0xc27", "Cortex-M7"),
        ("0xc60", "Cortex-M0+"),
        ("0xd01", "Cortex-A32"),
        ("0xd03", "Cortex-A53"),
        ("0xd04", "Cortex-A35"),
        ("0xd05", "Cortex-A55"),
        ("0xd06", "Cortex-A65"),
        ("0xd07", "Cortex-A57"),
        ("0xd08", "Cortex-A72"),
        ("0xd09", "Cortex-A73"),
        ("0xd0a", "Cortex-A75"),
        ("0xd0b", "Cortex-A76"),
        ("0xd0c", "Neoverse-N1"),
        ("0xd0d", "Cortex-A77"),
        ("0xd0e", "Cortex-A76AE"),
        ("0xd13", "Cortex-R52"),
        ("0xd20", "Cortex-M23"),
        ("0xd21", "Cortex-M33"),
        ("0xd41", "Cortex-A78"),
        ("0xd42", "Cortex-A78AE"),
        ("0xd4a", "Neoverse-E1"),
        ("0xd4b", "Cortex-A78C"),
    ];
    PARTS
        .iter()
        .find(|(part, _)| *part == code)
        .map_or("unknown", |(_, name)| name)
}

#[cfg(target_os = "linux")]
fn cpu_info() -> Vec<CpuInfo> {
    use std::fs;
    let stat = fs::read_to_string("/proc/stat").unwrap_or_default();
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    linux_cpu_info(&stat, &cpuinfo, |cpu| {
        fs::read_to_string(format!(
            "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"
        ))
        .ok()
    })
}

/// Linux: one entry per `cpuN` row of /proc/stat (the online CPUs, by
/// processor number, which can have gaps), each with the model and the
/// `cpu MHz` of the /proc/cpuinfo block with the SAME processor number, never
/// the block in the same position. `cur_freq_khz(cpu)` is that CPU's cpufreq
/// `scaling_cur_freq` file, if it has one. Split from `cpu_info` so the join
/// can be tested without the host's /proc and /sys.
#[cfg(any(target_os = "linux", test))]
fn linux_cpu_info(
    stat: &str,
    cpuinfo: &str,
    cur_freq_khz: impl Fn(usize) -> Option<String>,
) -> Vec<CpuInfo> {
    let models = parse_proc_cpuinfo_models(cpuinfo);
    let mhz = parse_proc_cpuinfo_mhz(cpuinfo);
    parse_proc_stat(stat)
        .into_iter()
        .map(|(cpu, times)| {
            let model = models
                .iter()
                .find(|(n, _)| *n == cpu)
                .map_or_else(|| "unknown".to_string(), |(_, m)| m.clone());
            // libuv: the current cpufreq frequency in kHz, else 0. Where
            // cpufreq is absent (most VMs) oam falls back to the block's
            // "cpu MHz", a line node does not read.
            let speed = cur_freq_khz(cpu)
                .and_then(|khz| khz.trim().parse::<u64>().ok())
                .map(|khz| u32::try_from(khz / 1000).unwrap_or(u32::MAX))
                .or_else(|| mhz.iter().find(|(n, _)| *n == cpu).map(|(_, m)| *m))
                .unwrap_or(0);
            CpuInfo {
                model,
                speed,
                times,
            }
        })
        .collect()
}

/// macOS: CPU_STATE_MAX, the counters per processor in a
/// PROCESSOR_CPU_LOAD_INFO row.
#[cfg(any(target_vendor = "apple", test))]
const CPU_STATES: usize = 4;

/// macOS: `cpu_ticks` rows into node's times (libuv darwin.c: user = [0],
/// sys = [1], idle = [2], nice = [3], irq = 0), each counter times the ms
/// per tick. The counters are `natural_t`, unsigned 32-bit: taken as u32 so
/// a counter past 2^31 does not sign-extend. A trailing partial row is
/// dropped.
#[cfg(any(target_vendor = "apple", test))]
fn mach_cpu_times(ticks: &[u32], ms_per_tick: u64) -> Vec<CpuTimes> {
    ticks
        .as_chunks::<CPU_STATES>()
        .0
        .iter()
        .map(|&[user, system, idle, nice]| CpuTimes {
            user: u64::from(user) * ms_per_tick,
            nice: u64::from(nice) * ms_per_tick,
            sys: u64::from(system) * ms_per_tick,
            idle: u64::from(idle) * ms_per_tick,
            irq: 0,
        })
        .collect()
}

#[cfg(test)]
mod cpu_info_tests {
    use super::*;

    /// The Linux join: CPUs 0 and 3 online (1 and 2 offline, so /proc/stat
    /// and /proc/cpuinfo both skip them), the blocks listed out of order.
    /// Each CPU takes the model and MHz of the block with its own processor
    /// number; cpufreq's kHz wins over `cpu MHz` and is divided by 1000; a
    /// CPU with neither speed source is 0; an unparsable cpufreq file falls
    /// back; a value past u32 saturates rather than wrapping.
    #[test]
    fn linux_join_matches_by_processor_number_and_converts_khz() {
        let stat = "cpu  2 0 2 2 0 0 0 0 0 0\n\
                    cpu0 1 0 1 1 0 0 0 0 0 0\n\
                    cpu3 1 0 1 1 0 0 0 0 0 0\n";
        let cpuinfo = "processor\t: 3\nmodel name\t: Big Core\ncpu MHz\t\t: 2400.000\n\n\
                       processor\t: 0\nmodel name\t: Little Core\ncpu MHz\t\t: 1200.000\n\n";
        let freq = |cpu: usize| match cpu {
            3 => Some("3187200\n".to_string()),
            _ => None,
        };
        let cpus = linux_cpu_info(stat, cpuinfo, freq);
        let got: Vec<(&str, u32)> = cpus.iter().map(|c| (c.model.as_str(), c.speed)).collect();
        assert_eq!(got, [("Little Core", 1200), ("Big Core", 3187)]);

        // No speed source at all; a garbage cpufreq file falls back to MHz;
        // a kHz value past u32::MAX * 1000 saturates.
        let bare = linux_cpu_info(stat, "processor\t: 0\nmodel name\t: X\n\n", |_| None);
        assert_eq!(bare.iter().map(|c| c.speed).collect::<Vec<_>>(), [0, 0]);
        assert_eq!(bare[1].model, "unknown");
        let junk = linux_cpu_info(stat, cpuinfo, |_| Some("n/a".to_string()));
        assert_eq!(
            junk.iter().map(|c| c.speed).collect::<Vec<_>>(),
            [1200, 2400]
        );
        let huge = linux_cpu_info(stat, cpuinfo, |_| Some("99999999999999".to_string()));
        assert_eq!(huge[0].speed, u32::MAX);
    }

    // Every column distinct, so a swapped or shifted field is caught rather
    // than masked; cpu1 and cpu2 out of order to pin the sort.
    const PROC_STAT: &str = "cpu  190 0 494 4594 243 0 23 0 0 0\n\
                             cpu0 11 2 33 444 55 6 77 8 9 10\n\
                             cpu2 21 22 23 24 25 26 27 28 29 30\n\
                             cpu1 31 32 33 34 35 36 37 38 39 40\n\
                             intr 12345 0 1\n\
                             ctxt 777\n\
                             btime 1700000000\n";

    #[test]
    fn proc_stat_columns_multiplier_order_and_aggregate_line() {
        let cpus = parse_proc_stat(PROC_STAT);
        assert_eq!(
            cpus.len(),
            3,
            "the aggregate `cpu ` line and the other rows are not CPUs"
        );
        assert_eq!(
            cpus[0],
            (
                0,
                CpuTimes {
                    user: 110,
                    nice: 20,
                    sys: 330,
                    idle: 4440,
                    irq: 60,
                }
            )
        );
        assert_eq!(cpus[1].0, 1, "sorted by processor number, not file order");
        assert_eq!(
            cpus[2],
            (
                2,
                CpuTimes {
                    user: 210,
                    nice: 220,
                    sys: 230,
                    idle: 240,
                    irq: 260,
                }
            )
        );
    }

    #[test]
    fn proc_stat_skips_a_short_or_malformed_cpu_line() {
        assert!(parse_proc_stat("cpu0 1 2 3 4 5\n").is_empty());
        assert!(parse_proc_stat("cpu0 1 x 3 4 5 6 7\n").is_empty());
        assert!(parse_proc_stat("cpux 1 2 3 4 5 6 7\n").is_empty());
        assert!(parse_proc_stat("").is_empty());
    }

    const CPUINFO_X86: &str = "processor\t: 0\n\
                               vendor_id\t: GenuineIntel\n\
                               cpu family\t: 6\n\
                               model\t\t: 158\n\
                               model name\t: Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz\n\
                               cpu MHz\t\t: 2592.008\n\
                               \n\
                               processor\t: 1\n\
                               vendor_id\t: GenuineIntel\n\
                               cpu family\t: 6\n\
                               model name\t: Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz\n\
                               cpu MHz\t\t: 2600.000\n\
                               \n";

    #[test]
    fn cpuinfo_x86_model_name_and_mhz_per_block() {
        let name = "Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz".to_string();
        assert_eq!(
            parse_proc_cpuinfo_models(CPUINFO_X86),
            vec![(0, name.clone()), (1, name)]
        );
        assert_eq!(
            parse_proc_cpuinfo_mhz(CPUINFO_X86),
            vec![(0, 2592), (1, 2600)]
        );
    }

    // Captured on WSL (aarch64, a Qualcomm part libuv does not list), plus a
    // second block with a listed Arm part.
    const CPUINFO_AARCH64: &str = "processor\t: 0\n\
                                   BogoMIPS\t: 38.40\n\
                                   Features\t: fp asimd\n\
                                   CPU implementer\t: 0x51\n\
                                   CPU architecture: 8\n\
                                   CPU variant\t: 0x2\n\
                                   CPU part\t: 0x001\n\
                                   CPU revision\t: 1\n\
                                   \n\
                                   processor\t: 1\n\
                                   BogoMIPS\t: 38.40\n\
                                   CPU implementer\t: 0x41\n\
                                   CPU architecture: 8\n\
                                   CPU part\t: 0xd0c\n\
                                   CPU revision\t: 1\n\
                                   \n";

    #[test]
    fn cpuinfo_aarch64_part_codes_go_through_libuvs_table() {
        assert_eq!(
            parse_proc_cpuinfo_models(CPUINFO_AARCH64),
            vec![(0, "unknown".to_string()), (1, "Neoverse-N1".to_string())]
        );
        assert!(parse_proc_cpuinfo_mhz(CPUINFO_AARCH64).is_empty());
    }

    #[test]
    fn cpuinfo_other_markers_and_no_marker() {
        // arm32 "Processor", mips "cpu model", and a block with no marker.
        let text = "processor\t: 0\n\
                    Processor\t: ARMv7 Processor rev 4 (v7l)\n\
                    \n\
                    processor\t: 1\n\
                    cpu model\t\t: MIPS 74Kc V4.12\n\
                    \n\
                    processor\t: 2\n\
                    flags\t\t: fpu\n\
                    \n";
        assert_eq!(
            parse_proc_cpuinfo_models(text),
            vec![
                (0, "ARMv7 Processor rev 4 (v7l)".to_string()),
                (1, "MIPS 74Kc V4.12".to_string()),
                (2, "unknown".to_string()),
            ]
        );
    }

    #[test]
    fn arm_part_table_matches_libuv() {
        assert_eq!(arm_part_name("0xd03"), "Cortex-A53");
        assert_eq!(arm_part_name("0xc0d"), "Cortex-A17");
        assert_eq!(arm_part_name("0xd4b"), "Cortex-A78C");
        assert_eq!(arm_part_name("0x001"), "unknown");
        assert_eq!(
            arm_part_name("0xd0"),
            "unknown",
            "a prefix of a listed code is not a match"
        );
    }

    #[test]
    fn windows_record_layout_and_times_math() {
        assert_eq!(std::mem::size_of::<SystemProcessorPerformance>(), 48);
        assert_eq!(std::mem::align_of::<SystemProcessorPerformance>(), 8);
        // the zero record (the buffer's initial state) is zero times
        assert_eq!(
            SystemProcessorPerformance::ZERO.times(),
            CpuTimes::default()
        );
        let record = SystemProcessorPerformance {
            idle: 20_000_000,
            kernel: 50_000_000,
            user: 70_000_000,
            dpc: 1,
            interrupt: 1_234_567,
            interrupt_count: 9,
        };
        assert_eq!(
            record.times(),
            CpuTimes {
                user: 7000,
                nice: 0,
                sys: 3000,
                idle: 2000,
                irq: 123,
            }
        );
        // kernel below idle cannot happen; it reads as 0 rather than wrapping.
        let odd = SystemProcessorPerformance {
            idle: 30_000_000,
            kernel: 20_000_000,
            user: -1,
            dpc: 0,
            interrupt: 0,
            interrupt_count: 0,
        };
        assert_eq!(
            odd.times(),
            CpuTimes {
                user: 0,
                nice: 0,
                sys: 0,
                idle: 3000,
                irq: 0,
            }
        );
    }

    #[test]
    fn mach_rows_are_unsigned_and_in_libuvs_order() {
        let ticks: [u32; 9] = [1, 2, 3, 4, 0x8000_0001, 5, 6, 7, 99];
        let times = mach_cpu_times(&ticks, 10);
        assert_eq!(times.len(), 2, "a trailing partial row is dropped");
        assert_eq!(
            times[0],
            CpuTimes {
                user: 10,
                nice: 40,
                sys: 20,
                idle: 30,
                irq: 0,
            }
        );
        assert_eq!(
            times[1].user,
            0x8000_0001u64 * 10,
            "read as u32, not sign-extended"
        );
    }

    #[test]
    fn cpu_info_serializes_in_nodes_key_order() {
        let entry = CpuInfo {
            model: "m\"q".to_string(),
            speed: 2976,
            times: CpuTimes {
                user: 1,
                nice: 2,
                sys: 3,
                idle: 4,
                irq: 5,
            },
        };
        assert_eq!(
            serde_json::to_string(&entry).unwrap(),
            r#"{"model":"m\"q","speed":2976,"times":{"user":1,"nice":2,"sys":3,"idle":4,"irq":5}}"#
        );
    }
}

// ====================================================== network interfaces

fn op_network_interfaces(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    match network_interfaces() {
        Ok(interfaces) => {
            let json = serde_json::to_string(&interfaces).unwrap_or_else(|_| "{}".into());
            let val = v8::String::new(scope, &json).unwrap();
            rv.set(val.into());
        }
        // getifaddrs' raw errno; the JS side throws node's ERR_SYSTEM_ERROR
        // naming uv_interface_addresses, as node does.
        Err(uv_errno) => rv.set(v8::Integer::new(scope, uv_errno).into()),
    }
}

/// `os.networkInterfaces()` on unix: libuv's `uv_interface_addresses`, read
/// the way libuv reads it -- straight from getifaddrs(3), in the order the
/// system lists the addresses.
///
/// - An address is reported when its interface is up AND running and the
///   entry carries an IPv4 or IPv6 address (libuv's `uv__ifaddr_exclude`);
///   the link-layer entries (`AF_PACKET` on Linux, `AF_LINK` on macOS and
///   the BSDs) are
///   not addresses but supply each interface's hardware address, matched by
///   name, the last one winning as in libuv's second pass.
/// - `internal` is the interface's `IFF_LOOPBACK` flag; `scopeid` is the
///   IPv6 address's own `sin6_scope_id`; the CIDR suffix is node's
///   `getCIDR` over the netmask.
/// - The interface name is getifaddrs' own, so an IPv4 alias label such as
///   `eth0:1` is its own key, as in node.
///
/// Never read through `/sys/class/net`: a container may have no sysfs at all
/// (the linux release leg's rootless one has none), and getifaddrs answers
/// from netlink there as everywhere. #474 first read this through
/// `sysinfo::Networks`, which on Linux enumerates interfaces from that
/// directory and so reported `{}` in such a container.
#[cfg(unix)]
fn network_interfaces() -> Result<serde_json::Value, i32> {
    use serde_json::{Map, Value};

    let entries = ifaddrs::read()?;
    let up_and_running = |e: &ifaddrs::Entry| {
        let want = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_uint;
        e.flags & want == want
    };

    // The link-layer entries in list order; for each address the LAST one
    // that names its interface wins, as in libuv's second pass.
    let links: Vec<(&str, [u8; 6])> = entries
        .iter()
        .filter(|e| up_and_running(e))
        .filter_map(|e| match e.addr {
            ifaddrs::Addr::Link(mac) => Some((e.name.as_str(), mac)),
            _ => None,
        })
        .collect();
    // libuv on Linux: an alias interface (`eth0:1`) shares the hardware
    // address of the interface it labels (`eth0`). On macOS the names must
    // match exactly (bsd-ifaddrs.c compares with strcmp).
    let names_interface = |addr_name: &str, link_name: &str| {
        if cfg!(any(target_os = "linux", target_os = "android")) {
            addr_name
                .strip_prefix(link_name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
        } else {
            addr_name == link_name
        }
    };

    let mut result = Map::new();
    for e in entries.iter().filter(|e| up_and_running(e)) {
        let ifaddrs::Addr::Ip(addr, scope_id) = e.addr else {
            continue;
        };
        let mac = links
            .iter()
            .rev()
            .find(|(name, _)| names_interface(&e.name, name))
            .map_or([0; 6], |&(_, mac)| mac);
        let mac = mac
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":");
        let internal = e.flags & libc::IFF_LOOPBACK as libc::c_uint != 0;
        let scopeid = addr.is_ipv6().then_some(scope_id);
        let entry = interface_address(addr, e.netmask, &mac, internal, scopeid);
        match result
            .entry(e.name.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
        {
            Value::Array(list) => list.push(entry),
            _ => unreachable!("every interface entry is an array"),
        }
    }
    Ok(Value::Object(result))
}

/// getifaddrs(3), read into owned values. Every pointer the list holds is
/// dereferenced here and nowhere else; the list is freed before `read`
/// returns.
#[cfg(unix)]
mod ifaddrs {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    /// One node of the list.
    pub(super) struct Entry {
        pub name: String,
        pub flags: libc::c_uint,
        pub addr: Addr,
        /// The netmask's address bytes, read as the address's own family
        /// (libuv copies the mask's sockaddr whatever its `sa_family` says,
        /// and node formats it as the address's family). Zero when absent.
        pub netmask: IpAddr,
    }

    pub(super) enum Addr {
        /// An IPv4 or IPv6 address, with the IPv6 one's `sin6_scope_id`
        /// (0 for IPv4).
        Ip(IpAddr, u32),
        /// A link-layer entry's hardware address: its first six bytes,
        /// zero-filled when shorter (libuv's `phys_addr` is six bytes).
        Link([u8; 6]),
        /// No address, or a family that is neither.
        Other,
    }

    /// The list getifaddrs returned; freed exactly once, on drop.
    struct List(*mut libc::ifaddrs);

    impl Drop for List {
        fn drop(&mut self) {
            // SAFETY: `self.0` is the non-null head getifaddrs returned and
            // nothing else frees it; every reference into the list was
            // turned into owned data before `read` drops this.
            unsafe { libc::freeifaddrs(self.0) }
        }
    }

    /// The system's interface addresses, or getifaddrs' (positive) errno.
    pub(super) fn read() -> Result<Vec<Entry>, i32> {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // glibc builds the list over netlink; an EINTR there (a signal
        // landing mid-recvmsg) is retried, as sysinfo does. libuv does not
        // retry and node then throws: the one place this knowingly differs,
        // since the failure says nothing about the host's interfaces.
        loop {
            // SAFETY: `head` is a valid out-pointer for the list's head.
            if unsafe { libc::getifaddrs(&mut head) } == 0 {
                break;
            }
            let errno = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if errno != libc::EINTR {
                return Err(errno);
            }
        }
        if head.is_null() {
            return Ok(Vec::new());
        }
        let list = List(head);
        let mut out = Vec::new();
        let mut cur: *const libc::ifaddrs = list.0;
        while !cur.is_null() {
            // SAFETY: `cur` is the head or an `ifa_next` of a node of the
            // list getifaddrs returned, which stays allocated, unmutated,
            // until `list` drops at the end of this function.
            let node = unsafe { &*cur };
            let name = if node.ifa_name.is_null() {
                String::new()
            } else {
                // SAFETY: a non-null `ifa_name` is a NUL-terminated string
                // inside the same live list.
                unsafe { std::ffi::CStr::from_ptr(node.ifa_name) }
                    .to_string_lossy()
                    .into_owned()
            };
            // SAFETY: each is null or points at a sockaddr inside the live
            // list: on Linux its storage is as long as its family's struct
            // (glibc and musl allocate full, zeroed sockaddrs); on the BSDs
            // `sa_len` bytes long, possibly shorter than the struct (a
            // trimmed netmask). That is `sockaddr_bytes`' contract.
            let addr = unsafe { sockaddr_bytes(node.ifa_addr) };
            // SAFETY: as above.
            let mask = unsafe { sockaddr_bytes(node.ifa_netmask) };
            let addr = decode(&addr);
            let netmask = match addr {
                Addr::Ip(IpAddr::V6(_), _) => IpAddr::V6(Ipv6Addr::from(ip6_bytes(&mask))),
                _ => IpAddr::V4(Ipv4Addr::from(ip4_bytes(&mask))),
            };
            out.push(Entry {
                name,
                flags: node.ifa_flags,
                addr,
                netmask,
            });
            cur = node.ifa_next;
        }
        drop(list);
        Ok(out)
    }

    /// A copy of the sockaddr at `sa` (empty for null), so every field is
    /// then read by safe, bounds-checked byte parsing.
    ///
    /// # Safety
    ///
    /// `sa` is null, or points at a live sockaddr. On the BSDs (where a
    /// sockaddr carries `sa_len`) at least `sa_len` bytes from `sa` are
    /// readable and initialized, and `sa_len` itself always is; elsewhere at
    /// least as many bytes as the struct of the family it names.
    unsafe fn sockaddr_bytes(sa: *const libc::sockaddr) -> Vec<u8> {
        if sa.is_null() {
            return Vec::new();
        }
        #[cfg(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        // SAFETY: `sa_len` is the first byte of every sockaddr there, valid
        // even for a zero-length one (the caller's contract); a u8 read
        // needs no alignment. Nothing past it is read before it is known.
        let len = usize::from(unsafe { std::ptr::addr_of!((*sa).sa_len).read() });
        #[cfg(not(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )))]
        let len = {
            // SAFETY: `sa_family` lies inside every family's struct, which
            // the caller's contract makes readable; read unaligned, so
            // `sa`'s alignment is not assumed.
            let family = unsafe { std::ptr::addr_of!((*sa).sa_family).read_unaligned() };
            match i32::from(family) {
                libc::AF_INET => std::mem::size_of::<libc::sockaddr_in>(),
                libc::AF_INET6 => std::mem::size_of::<libc::sockaddr_in6>(),
                #[cfg(any(target_os = "linux", target_os = "android"))]
                libc::AF_PACKET => std::mem::size_of::<libc::sockaddr_ll>(),
                _ => std::mem::size_of::<libc::sockaddr>(),
            }
        };
        // SAFETY: `len` bytes from `sa` are in bounds: the family's struct
        // size, or on the BSDs the sockaddr's own `sa_len` (the caller's
        // contract); `u8` has no alignment requirement.
        unsafe { std::slice::from_raw_parts(sa.cast::<u8>(), len) }.to_vec()
    }

    /// `N` bytes of `raw` from `at`, zero-filled past its end: a BSD netmask
    /// may be shorter than its struct, its missing bytes zero.
    fn field<const N: usize>(raw: &[u8], at: usize) -> [u8; N] {
        let mut out = [0u8; N];
        if let Some(rest) = raw.get(at..) {
            let n = rest.len().min(N);
            out[..n].copy_from_slice(&rest[..n]);
        }
        out
    }

    fn ip4_bytes(raw: &[u8]) -> [u8; 4] {
        field(raw, std::mem::offset_of!(libc::sockaddr_in, sin_addr))
    }

    fn ip6_bytes(raw: &[u8]) -> [u8; 16] {
        field(raw, std::mem::offset_of!(libc::sockaddr_in6, sin6_addr))
    }

    fn decode(raw: &[u8]) -> Addr {
        if raw.is_empty() {
            return Addr::Other;
        }
        let family_at = std::mem::offset_of!(libc::sockaddr, sa_family);
        let family = i32::from(libc::sa_family_t::from_ne_bytes(field(raw, family_at)));
        match family {
            libc::AF_INET => Addr::Ip(IpAddr::V4(Ipv4Addr::from(ip4_bytes(raw))), 0),
            libc::AF_INET6 => {
                let scope_at = std::mem::offset_of!(libc::sockaddr_in6, sin6_scope_id);
                let scope = u32::from_ne_bytes(field(raw, scope_at));
                Addr::Ip(IpAddr::V6(Ipv6Addr::from(ip6_bytes(raw))), scope)
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            libc::AF_PACKET => {
                let halen = field::<1>(raw, std::mem::offset_of!(libc::sockaddr_ll, sll_halen))[0];
                let addr: [u8; 8] = field(raw, std::mem::offset_of!(libc::sockaddr_ll, sll_addr));
                let mut mac = [0u8; 6];
                let n = usize::from(halen).min(6);
                mac[..n].copy_from_slice(&addr[..n]);
                Addr::Link(mac)
            }
            // Every platform `sockaddr_bytes` reads by `sa_len`: they share
            // `sockaddr_dl`'s name-then-address layout (the BSDs other than
            // Apple's are not release targets, and are not built or tested).
            #[cfg(any(
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly"
            ))]
            libc::AF_LINK => {
                let nlen = field::<1>(raw, std::mem::offset_of!(libc::sockaddr_dl, sdl_nlen))[0];
                let alen = field::<1>(raw, std::mem::offset_of!(libc::sockaddr_dl, sdl_alen))[0];
                // LLADDR: the hardware address follows the name in sdl_data.
                let at = std::mem::offset_of!(libc::sockaddr_dl, sdl_data) + usize::from(nlen);
                let bytes: [u8; 6] = field(raw, at);
                let mut mac = [0u8; 6];
                let n = usize::from(alen).min(6);
                mac[..n].copy_from_slice(&bytes[..n]);
                Addr::Link(mac)
            }
            _ => Addr::Other,
        }
    }
}

/// `os.networkInterfaces()` on Windows: the host's adapters as `sysinfo`
/// reports them (name, hardware address, and each address with its prefix
/// length), in node's entry shape.
///
/// What still differs from node is recorded in docs/node-divergences.md: the
/// interfaces and each one's addresses are sorted rather than in the system's
/// order, a link-local IPv6 address has no `scopeid` (the zone index is not
/// read), and only the adapters sysinfo lists are reported (it leaves out
/// software adapters), with the loopback interface added from the two
/// loopback addresses this host can actually bind.
#[cfg(windows)]
fn network_interfaces() -> Result<serde_json::Value, i32> {
    use serde_json::{Map, Value};

    let mut interfaces: Vec<(String, Vec<Value>)> = Vec::new();
    let networks = sysinfo::Networks::new_with_refreshed_list();
    for (name, data) in &networks {
        // node lists the addresses of interfaces that are up; one the system
        // reports as down is left out, as is one with no address at all.
        if matches!(
            data.operational_state(),
            sysinfo::InterfaceOperationalState::Down
                | sysinfo::InterfaceOperationalState::NotPresent
                | sysinfo::InterfaceOperationalState::LowerLayerDown
        ) {
            continue;
        }
        let mut nets: Vec<sysinfo::IpNetwork> = data.ip_networks().to_vec();
        if nets.is_empty() {
            continue;
        }
        // IPv6 first, as node lists them on Windows, then by address:
        // sysinfo's own order is a hash set's.
        nets.sort_by_key(|net| (net.addr.is_ipv4(), net.addr));
        let internal = nets.iter().any(|net| net.addr.is_loopback());
        let mac = data.mac_address().to_string();
        let entries = nets
            .iter()
            .map(|net| prefixed_interface_address(net.addr, net.prefix, &mac, internal))
            .collect();
        interfaces.push((name.clone(), entries));
    }

    // sysinfo lists adapters with a hardware address only, which leaves the
    // loopback interface out. Its name and two addresses are fixed by the
    // system; each address is reported only if this host can bind it.
    const LOOPBACK: &str = "Loopback Pseudo-Interface 1";
    const NO_MAC: &str = "00:00:00:00:00:00";
    let mut entries = Vec::new();
    if std::net::UdpSocket::bind("[::1]:0").is_ok() {
        let addr = std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        entries.push(prefixed_interface_address(addr, 128, NO_MAC, true));
    }
    if std::net::UdpSocket::bind("127.0.0.1:0").is_ok() {
        let addr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        entries.push(prefixed_interface_address(addr, 8, NO_MAC, true));
    }
    if !entries.is_empty() && !interfaces.iter().any(|(name, _)| name == LOOPBACK) {
        interfaces.push((LOOPBACK.to_string(), entries));
    }

    interfaces.sort_by(|a, b| a.0.cmp(&b.0));
    let mut result = Map::new();
    for (name, entries) in interfaces {
        result.insert(name, Value::Array(entries));
    }
    Ok(Value::Object(result))
}

/// [`interface_address`] for an address known by its prefix length (what
/// sysinfo reports), with Windows' `scopeid` rule: 0 for every IPv6 scope but
/// link-local, and none at all for a link-local address (fe80::/10), whose
/// zone index is not known here -- 0 would be a wrong one.
#[cfg(windows)]
fn prefixed_interface_address(
    addr: std::net::IpAddr,
    prefix: u8,
    mac: &str,
    internal: bool,
) -> serde_json::Value {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let (netmask, scopeid) = match addr {
        IpAddr::V4(_) => {
            let bits = u32::from(prefix.min(32));
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            (IpAddr::V4(Ipv4Addr::from(mask)), None)
        }
        IpAddr::V6(v6) => {
            let bits = u32::from(prefix.min(128));
            let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
            let link_local = v6.segments()[0] & 0xffc0 == 0xfe80;
            (IpAddr::V6(Ipv6Addr::from(mask)), (!link_local).then_some(0))
        }
    };
    interface_address(addr, netmask, mac, internal, scopeid)
}

/// One address of an interface as node's `os.networkInterfaces()` reports it,
/// keys in node's order: the address, the netmask, the family, the
/// interface's hardware address, `internal`, the CIDR, and (IPv6 only, when
/// known) `scopeid`.
fn interface_address(
    addr: std::net::IpAddr,
    netmask: std::net::IpAddr,
    mac: &str,
    internal: bool,
    scopeid: Option<u32>,
) -> serde_json::Value {
    use serde_json::json;
    let family = if addr.is_ipv4() { "IPv4" } else { "IPv6" };
    let address = uv_ip_name(addr);
    let mut entry = json!({
        "address": address,
        "netmask": uv_ip_name(netmask),
        "family": family,
        "mac": mac,
        "internal": internal,
        "cidr": netmask_ones(netmask).map(|ones| format!("{address}/{ones}")),
    });
    if let (true, Some(scopeid)) = (addr.is_ipv6(), scopeid) {
        entry["scopeid"] = json!(scopeid);
    }
    entry
}

/// An address as node prints it: libuv's `uv_ip4_name` / `uv_ip6_name`. For
/// IPv6 that is libuv's `inet_ntop6` (src/inet.c, BIND's), which differs from
/// Rust's `Display` in one place: besides `::ffff:a.b.c.d` it prints an
/// IPv4-compatible address (`::127.0.0.1`, as `ip link set sit0 up` adds on
/// Linux) in dotted form, where Rust prints `::7f00:1`. An address whose
/// first seven words are zero (`::2`) is NOT one of those: it prints as hex
/// in both.
fn uv_ip_name(addr: std::net::IpAddr) -> String {
    let v6 = match addr {
        std::net::IpAddr::V4(v4) => return v4.to_string(),
        std::net::IpAddr::V6(v6) => v6,
    };
    let words = v6.segments();
    // The longest run of zero words, the first of equal ones, if 2+ long.
    let mut best: Option<(usize, usize)> = None;
    let mut cur: Option<(usize, usize)> = None;
    for (i, &w) in words.iter().enumerate() {
        if w == 0 {
            cur = Some(cur.map_or((i, 1), |(base, len)| (base, len + 1)));
        } else if let Some(run) = cur.take()
            && best.is_none_or(|b| run.1 > b.1)
        {
            best = Some(run);
        }
    }
    if let Some(run) = cur
        && best.is_none_or(|b| run.1 > b.1)
    {
        best = Some(run);
    }
    let best = best.filter(|&(_, len)| len >= 2);

    let mut out = String::new();
    for (i, &w) in words.iter().enumerate() {
        if let Some((base, len)) = best
            && (base..base + len).contains(&i)
        {
            if i == base {
                out.push(':');
            }
            continue;
        }
        if i != 0 {
            out.push(':');
        }
        // libuv's test has a third clause, `len == 7 && words[7] != 1`. It
        // can never hold here: a seven-word run from 0 covers word 6, which
        // the skip above has already passed over. So it is left out.
        let embedded_v4 = i == 6
            && best.is_some_and(|(base, len)| {
                base == 0 && (len == 6 || (len == 5 && words[5] == 0xffff))
            });
        if embedded_v4 {
            let o = v6.octets();
            out.push_str(&std::net::Ipv4Addr::new(o[12], o[13], o[14], o[15]).to_string());
            return out;
        }
        out.push_str(&format!("{w:x}"));
    }
    if best.is_some_and(|(base, len)| base + len == words.len()) {
        out.push(':');
    }
    out
}

/// node's `getCIDR` (lib/internal/util.js, v22.22.2) over a netmask's groups
/// -- octets for IPv4, 16-bit groups for IPv6: the set bits of every group up
/// to and including the first one that is not all ones. `None` (node's
/// `cidr: null`) when that first partial group has a clear bit above a set
/// one, or when a later group is not zero.
///
/// node tests the partial group's binary TEXT for `"01"`, and the text has no
/// leading zeros, so a clear bit above the group's highest set one is not
/// seen: 253 (`11111101`) is null, 254 (`11111110`) counts 7, and so does 127
/// (`1111111`). That is kept as it is: the group must be a run of ones
/// followed only by zeros, wherever in the group the run starts.
fn netmask_ones(netmask: std::net::IpAddr) -> Option<u32> {
    let groups: Vec<(u32, u32)> = match netmask {
        std::net::IpAddr::V4(v4) => v4.octets().iter().map(|&g| (u32::from(g), 0xff)).collect(),
        std::net::IpAddr::V6(v6) => v6
            .segments()
            .iter()
            .map(|&g| (u32::from(g), 0xffff))
            .collect(),
    };
    let mut ones = 0;
    let mut has_zeros = false;
    for (group, full) in groups {
        if has_zeros {
            if group != 0 {
                return None;
            }
        } else {
            ones += group.count_ones();
            if group != full {
                // "01" in the binary text: with the trailing zeros shifted
                // off, anything but a solid run of ones has a clear bit under
                // its top one. Zero has no text to fail.
                if group != 0 {
                    let run = group >> group.trailing_zeros();
                    if run & (run + 1) != 0 {
                        return None;
                    }
                }
                has_zeros = true;
            }
        }
    }
    Some(ones)
}

#[cfg(test)]
mod network_interface_format_tests {
    use super::{netmask_ones, uv_ip_name};

    fn name(s: &str) -> String {
        uv_ip_name(s.parse().unwrap())
    }

    #[test]
    fn ipv6_names_follow_libuv_inet_ntop6() {
        // Same as Rust's Display.
        assert_eq!(name("::1"), "::1");
        assert_eq!(name("::"), "::");
        assert_eq!(name("::2"), "::2");
        assert_eq!(
            name("fe80::5055:55ff:fe9b:9f41"),
            "fe80::5055:55ff:fe9b:9f41"
        );
        assert_eq!(name("ffff:ffff:ffff:ffff::"), "ffff:ffff:ffff:ffff::");
        assert_eq!(name("1:0:0:2:0:0:0:3"), "1:0:0:2::3");
        assert_eq!(name("1:0:0:2:0:0:3:4"), "1::2:0:0:3:4");
        assert_eq!(name("1:0:2:3:4:5:6:7"), "1:0:2:3:4:5:6:7");
        assert_eq!(name("::ffff:192.168.1.2"), "::ffff:192.168.1.2");
        // Where libuv prints dotted IPv4 and Rust does not.
        assert_eq!(name("::127.0.0.1"), "::127.0.0.1");
        assert_eq!(name("::10.0.0.5"), "::10.0.0.5");
        // Not embedded: a nonzero word before the IPv4 tail.
        assert_eq!(name("::1:7f00:1"), "::1:7f00:1");
        assert_eq!(name("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn cidr_ones_follow_node_get_cidr() {
        let ones = |s: &str| netmask_ones(s.parse().unwrap());
        assert_eq!(ones("255.0.0.0"), Some(8));
        assert_eq!(ones("255.255.255.0"), Some(24));
        assert_eq!(ones("0.0.0.0"), Some(0));
        assert_eq!(ones("255.255.255.255"), Some(32));
        assert_eq!(ones("ffff:ffff:ffff:ffff::"), Some(64));
        assert_eq!(ones("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"), Some(128));
        // A partial group counts its set bits, as node's countBinaryOnes does.
        assert_eq!(ones("255.254.0.0"), Some(15));
        assert_eq!(ones("255.255.240.0"), Some(20));
        assert_eq!(ones("ffff:ffff:ffff:fe00::"), Some(55));
        // A partial group with a clear bit above a set one ("01" in its
        // binary text): node's null. This used to count 15.
        assert_eq!(ones("255.253.0.0"), None);
        assert_eq!(ones("255.250.0.0"), None);
        assert_eq!(ones("ffff:ff0f::"), None);
        // node's text has no leading zeros, so a run that starts below the
        // group's top bit still counts.
        assert_eq!(ones("255.127.0.0"), Some(15));
        assert_eq!(ones("ffff:7fff::"), Some(31));
        // A set bit after a group that is not all ones: node's null.
        assert_eq!(ones("255.0.255.0"), None);
        assert_eq!(ones("255.254.1.0"), None);
    }
}

// ============================================================= parent PID

#[cfg(windows)]
fn parent_pid() -> u32 {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct PROCESS_BASIC_INFORMATION {
        ExitStatus: isize,
        PebBaseAddress: *mut u8,
        AffinityMask: usize,
        BasePriority: i32,
        UniqueProcessId: usize,
        InheritedFromUniqueProcessId: usize,
    }

    // ABI: the signatures match the ntdll / kernel32 ABI
    // (NtQueryInformationProcess + GetCurrentProcess); the `#[repr(C)]`
    // PROCESS_BASIC_INFORMATION mirrors the documented layout so
    // InheritedFromUniqueProcessId reads from the right offset.
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            ProcessHandle: isize,
            ProcessInformationClass: u32,
            ProcessInformation: *mut u8,
            ProcessInformationLength: u32,
            ReturnLength: *mut u32,
        ) -> i32;
        fn GetCurrentProcess() -> isize;
    }

    let mut pbi = PROCESS_BASIC_INFORMATION {
        ExitStatus: 0,
        PebBaseAddress: std::ptr::null_mut(),
        AffinityMask: 0,
        BasePriority: 0,
        UniqueProcessId: 0,
        InheritedFromUniqueProcessId: 0,
    };
    let mut ret_len: u32 = 0;
    // SAFETY: class 0 = ProcessBasicInformation, whose out-struct is
    // PROCESS_BASIC_INFORMATION; `pbi` is a live stack instance of exactly that
    // type and the length passed is its own size, so the API writes within
    // bounds. `ret_len` is a live out-u32. GetCurrentProcess yields the
    // pseudo-handle. NTSTATUS ignored -- pbi stays zero-initialized (parent pid
    // 0) on failure.
    unsafe {
        NtQueryInformationProcess(
            GetCurrentProcess(),
            0,
            &mut pbi as *mut _ as *mut u8,
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut ret_len,
        );
    }
    pbi.InheritedFromUniqueProcessId as u32
}

#[cfg(target_os = "linux")]
fn parent_pid() -> u32 {
    use std::fs;
    fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|s| {
            let after_comm = s.rfind(')')?;
            s[after_comm + 2..].split_whitespace().nth(1)?.parse().ok()
        })
        .unwrap_or(0)
}

// ================================ sysinfo-backed os/process natives (macOS +
// other non-linux unix). Windows uses FFI/registry above; linux reads /proc.
// sysinfo's API is platform-identical, so these compile and verify on Windows
// even though they are cfg-gated off there in the shipped build -- except the
// Mach-backed `cpu_info` below, which is Apple-only FFI and first compiles on
// the mac release leg. A fresh System per call is fine -- these ops are
// infrequent and each refreshes only the slice it needs -- except the CPU
// brand and frequency, which os.cpus() polls and which are read once.

#[cfg(not(any(windows, target_os = "linux")))]
fn sysinfo_total_mem() -> u64 {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    sys.total_memory()
}

/// libuv's darwin uv_get_free_memory is the Mach VM statistics' free_count
/// times the page size: free pages only. sysinfo's `available_memory()` on
/// Apple is active + inactive + free pages (sysinfo 0.39 src/unix/apple/
/// system.rs), which counts in-use pages too, so this reads `free_memory()`,
/// which is the same free_count less its speculative pages -- the closest
/// figure sysinfo exposes, at or a little under node's. Not yet diffed against
/// a node on a Mac.
#[cfg(not(any(windows, target_os = "linux")))]
fn sysinfo_free_mem() -> u64 {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    sys.free_memory()
}

/// The CPU brand string and frequency in MHz sysinfo finds, read once: both
/// are constants for the life of the process, and os.cpus() is what load
/// samplers poll, so a fresh System per call -- two Mach calls, about ten
/// sysctls and, on Apple Silicon, two IOKit registry walks -- would be paid on
/// every sample. The frequency is `hw.cpufrequency`, which Apple Silicon does
/// not expose; there sysinfo reads the power manager's top voltage state
/// instead (a real hardware value), where node reports libuv's 2400 MHz
/// placeholder -- see docs/node-divergences.md. The e2e assertion stays
/// relaxed for darwin.
#[cfg(not(any(windows, target_os = "linux")))]
fn sysinfo_cpu_model_and_speed() -> &'static (String, u32) {
    static CPU: std::sync::OnceLock<(String, u32)> = std::sync::OnceLock::new();
    CPU.get_or_init(|| {
        let mut sys = sysinfo::System::new();
        sys.refresh_cpu_all();
        let first = sys.cpus().first();
        (
            first.map(|c| c.brand().to_string()).unwrap_or_default(),
            first.map_or(0, |c| c.frequency() as u32),
        )
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn sysinfo_process_rss() -> usize {
    use sysinfo::{ProcessesToUpdate, get_current_pid};
    let Ok(pid) = get_current_pid() else {
        return 0;
    };
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    sys.process(pid).map(|p| p.memory() as usize).unwrap_or(0)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn sysinfo_parent_pid() -> u32 {
    use sysinfo::{ProcessesToUpdate, get_current_pid};
    let Ok(pid) = get_current_pid() else {
        return 0;
    };
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    sys.process(pid)
        .and_then(|p| p.parent())
        .map(|pp| pp.as_u32())
        .unwrap_or(0)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn total_mem() -> u64 {
    sysinfo_total_mem()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn free_mem() -> u64 {
    sysinfo_free_mem()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn process_rss() -> usize {
    sysinfo_process_rss()
}

/// macOS: `host_processor_info(PROCESSOR_CPU_LOAD_INFO)`, as libuv's darwin
/// `uv_cpu_info` reads it -- a `cpu_ticks[CPU_STATE_MAX]` row per processor,
/// in `sysconf(_SC_CLK_TCK)` ticks (100 Hz), converted by `mach_cpu_times`.
/// The model and speed are the sysinfo readers above. Mach FFI, so unlike the
/// rest of this block it compiles only on Apple targets and is verified on
/// the mac release leg.
#[cfg(target_vendor = "apple")]
#[expect(
    deprecated,
    reason = "libc 0.2 deprecates mach_host_self/mach_task_self in favour of the mach2 crate; both are stable libSystem exports, and mach2 would be a new compilation unit for two symbols"
)]
fn cpu_info() -> Vec<CpuInfo> {
    const _: () = assert!(libc::CPU_STATE_MAX as usize == CPU_STATES);
    let mut cpu_count: libc::natural_t = 0;
    let mut info: libc::processor_info_array_t = std::ptr::null_mut();
    let mut info_count: libc::mach_msg_type_number_t = 0;
    // SAFETY: the three out-params are live locals, mach_host_self() is this
    // task's host port, and PROCESSOR_CPU_LOAD_INFO is the documented flavor
    // whose array the kernel allocates in this task and describes by
    // `info_count` integers; it is released below.
    let kr = unsafe {
        libc::host_processor_info(
            libc::mach_host_self(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut cpu_count,
            &mut info,
            &mut info_count,
        )
    };
    if kr != libc::KERN_SUCCESS || info.is_null() {
        return Vec::new();
    }
    let len = (info_count as usize).min(cpu_count as usize * CPU_STATES);
    // SAFETY: the kernel filled `info_count` integers at `info`, so a view of
    // at most that many is in bounds; they are the struct's unsigned
    // `natural_t` ticks, read as u32. The view is copied here and not used
    // after the deallocation below.
    let ticks: Vec<u32> = unsafe { std::slice::from_raw_parts(info.cast::<u32>(), len) }.to_vec();
    let bytes =
        info_count as libc::vm_size_t * std::mem::size_of::<libc::integer_t>() as libc::vm_size_t;
    // SAFETY: `info` is the array host_processor_info allocated in this task
    // and `bytes` its size (the integer count the call returned, in bytes,
    // which is what vm_deallocate takes); it is released exactly once, after
    // its contents were copied into `ticks`.
    unsafe { libc::vm_deallocate(libc::mach_task_self(), info as libc::vm_address_t, bytes) };
    let (model, speed) = sysinfo_cpu_model_and_speed();
    mach_cpu_times(&ticks, ms_per_clock_tick())
        .into_iter()
        .map(|times| CpuInfo {
            model: model.clone(),
            speed: *speed,
            times,
        })
        .collect()
}

/// macOS: milliseconds per scheduler tick, 1000 / CLK_TCK -- 10 at the
/// 100 Hz every macOS reports -- libuv's multiplier. rustix wraps the
/// sysconf safely.
#[cfg(target_vendor = "apple")]
fn ms_per_clock_tick() -> u64 {
    match rustix::param::clock_ticks_per_second() {
        0 => 10,
        hz => 1000 / hz,
    }
}

/// Other unix (no shipped target reaches this): sysinfo gives the model and
/// speed but no raw per-CPU counters, so the times stay 0, as they were for
/// every platform before #441.
#[cfg(not(any(windows, target_os = "linux", target_vendor = "apple")))]
fn cpu_info() -> Vec<CpuInfo> {
    let (model, speed) = sysinfo_cpu_model_and_speed();
    let count = std::thread::available_parallelism().map_or(1, |n| n.get());
    (0..count)
        .map(|_| CpuInfo {
            model: model.clone(),
            speed: *speed,
            times: CpuTimes::default(),
        })
        .collect()
}

/// `os.loadavg()`: the 1, 5 and 15 minute load averages. libuv cannot
/// compute them on Windows ("Can't be implemented") and reports zeros
/// there, as oam does; on unix sysinfo reads /proc/loadavg (Linux) or
/// getloadavg (macOS), the same sources libuv uses.
fn op_os_loadavg(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let avg = load_average().map(|v| if v.is_finite() { v } else { 0.0 });
    let json = serde_json::to_string(&avg).unwrap_or_else(|_| "[0,0,0]".to_string());
    return_json(scope, &mut rv, &json);
}

#[cfg(windows)]
fn load_average() -> [f64; 3] {
    [0.0; 3]
}

#[cfg(unix)]
fn load_average() -> [f64; 3] {
    let avg = sysinfo::System::load_average();
    [avg.one, avg.five, avg.fifteen]
}

/// `os.uptime()`: seconds since the system booted, as libuv's `uv_uptime`
/// reports them -- not this process's uptime, which is `process.uptime()`
/// (`uptimeMs`, `op_now_ms`) and was what this answered before.
fn op_os_uptime(
    _scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    rv.set_double(system_uptime_secs());
}

/// Windows: `GetTickCount64() / 1000.0` (libuv src/win/util.c), so the value
/// carries the millisecond fraction node reports.
#[cfg(windows)]
fn system_uptime_secs() -> f64 {
    // ABI: the signature matches the kernel32 ABI (GetTickCount64 takes no
    // arguments and returns the 64-bit millisecond tick count).
    unsafe extern "system" {
        fn GetTickCount64() -> u64;
    }
    // SAFETY: GetTickCount64 takes no arguments, touches no caller memory and
    // cannot fail; it reads the kernel's tick counter.
    let ms = unsafe { GetTickCount64() };
    ms as f64 / 1000.0
}

/// Linux: /proc/uptime's first field, with its fraction (libuv src/unix/linux.c
/// reads it first because CLOCK_BOOTTIME is wrong under some containers);
/// sysinfo's whole seconds when /proc is not there.
#[cfg(target_os = "linux")]
fn system_uptime_secs() -> f64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or_else(|| sysinfo::System::uptime() as f64)
}

/// macOS and other unix: now minus the kernel's boot time in whole seconds,
/// the arithmetic libuv's darwin `uv_uptime` does on `KERN_BOOTTIME`, through
/// sysinfo's safe wrapper.
#[cfg(not(any(windows, target_os = "linux")))]
fn system_uptime_secs() -> f64 {
    sysinfo::System::uptime() as f64
}

#[cfg(test)]
mod os_uptime_tests {
    use super::*;

    #[test]
    fn system_uptime_is_positive_and_not_this_process_s() {
        let up = system_uptime_secs();
        assert!(up.is_finite() && up > 0.0, "uptime {up}");
        // The machine booted before this test binary started, by far more
        // than a second; the process clock (`START`) is what the old code
        // answered with.
        let process = START.get_or_init(Instant::now).elapsed().as_secs_f64();
        assert!(up > process + 1.0, "system {up} vs process {process}");
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn parent_pid() -> u32 {
    sysinfo_parent_pid()
}

// ========================================================== process.cpuUsage

fn op_process_cpu_usage(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let (user, system) = cpu_usage_us();
    let json = format!("{{\"user\":{user},\"system\":{system}}}");
    return_json(scope, &mut rv, &json);
}

#[cfg(windows)]
fn cpu_usage_us() -> (u64, u64) {
    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    struct FILETIME {
        lo: u32,
        hi: u32,
    }
    impl FILETIME {
        fn to_us(&self) -> u64 {
            let ticks = (self.hi as u64) << 32 | self.lo as u64;
            ticks / 10
        }
    }

    // ABI: the signatures match the kernel32 ABI (GetCurrentProcess +
    // GetProcessTimes with four FILETIME* out-params); the `#[repr(C)]`
    // FILETIME mirrors the OS 64-bit tick layout.
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            h: isize,
            creation: *mut FILETIME,
            exit: *mut FILETIME,
            kernel: *mut FILETIME,
            user: *mut FILETIME,
        ) -> i32;
    }

    let mut creation = FILETIME { lo: 0, hi: 0 };
    let mut exit = FILETIME { lo: 0, hi: 0 };
    let mut kernel = FILETIME { lo: 0, hi: 0 };
    let mut user = FILETIME { lo: 0, hi: 0 };
    // SAFETY: all four FILETIME out-arguments are live, distinct stack structs
    // valid for their writes; GetCurrentProcess yields the pseudo-handle (no
    // cleanup). The BOOL result is ignored -- the times stay zero on the rare
    // failure.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        );
    }
    (user.to_us(), kernel.to_us())
}

#[cfg(not(windows))]
fn cpu_usage_us() -> (u64, u64) {
    // libc's own `rusage` and `getrusage`: the struct's size and its field
    // widths are the target's (darwin's `tv_usec` is 32 bits wide, linux's
    // 64), where a hand-declared copy only happened to be large enough and
    // read darwin's microseconds together with the padding after them.
    //
    // SAFETY: `rusage` is plain integers, so the all-zero value is a valid
    // one; `usage` is a live stack struct of exactly the type getrusage
    // writes, passed by `&mut`. The result is ignored -- the fields stay zero
    // on the failure RUSAGE_SELF does not have.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    let user = usage.ru_utime.tv_sec as u64 * 1_000_000 + usage.ru_utime.tv_usec as u64;
    let system = usage.ru_stime.tv_sec as u64 * 1_000_000 + usage.ru_stime.tv_usec as u64;
    (user, system)
}

// ========================================================= process.umask

/// processUmask(mask?) -> the mask before the call: with a number, sets the
/// process's file mode creation mask; with nothing, only reads it
/// (`oam_core::process_umask`). The shim has the mask through node's
/// parseFileMode already.
fn op_process_umask(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let value = args.get(0);
    let set = if value.is_number() {
        value.uint32_value(scope)
    } else {
        None
    };
    let was = oam_core::process_umask(set);
    rv.set(v8::Number::new(scope, f64::from(was)).into());
}

// ========================================================== process.kill

/// processKill(pid, signal) -> 0, or the node code of the failure as a string
/// (`"ESRCH"`, `"EPERM"`, `"EINVAL"`, `"ENOSYS"`); the JS `_kill` turns the
/// name into the host's libuv errno. `signal` is the HOST's signal number
/// (`os.constants.signals`, from `os_signals_json`), or 0 for the liveness
/// probe.
///
/// Signal 0 is answered for any pid, as kill(2) answers it: ESRCH for a pid
/// that names no process, EPERM for one this user may not signal. A real
/// signal is delivered only to this process, to a child this runtime spawned
/// (either registry), or -- POSIX only -- to the process group of a child
/// spawned with `detached: true` (which started a new session, `setsid`, so
/// its pid is its process group id and the caller names the group by the
/// negated pid). For any other pid the answer is ESRCH when the pid names
/// nothing and EPERM when it does. That narrowing is deliberate and recorded
/// in docs/node-divergences.md.
fn op_process_kill(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let pid = args.get(0).number_value(scope).unwrap_or(0.0) as i32;
    let signal = args.get(1).number_value(scope).unwrap_or(0.0) as i32;

    // A number that is no signal here is refused as such before anything
    // about the pid is asked, as kill(2) and uv_kill order it.
    let mut failed: Option<&'static str> = signal_refusal(signal);
    // Signalling this process needs no ownership scan (owns_kill_target takes
    // self anyway): skip collecting two Vecs of every child for it.
    let is_self = pid > 0 && pid as u32 == std::process::id();
    if failed.is_none() && signal != 0 && !is_self {
        let own = {
            let children = core_runtime!(scope).children();
            let raw_children = core_runtime!(scope).raw_children();
            let plain: Vec<(u32, bool, bool)> = children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                // An entry kept past its child's exit (for its unread
                // output) no longer owns the pid: the system may have
                // reused it.
                .map(|child| (child.pid, !child.exited, child.detached))
                .collect();
            // A child of the raw-create path (extra-fd stdio, argv0) lives in
            // its own registry and is as much this runtime's child.
            let raw: Vec<(u32, bool, bool)> = raw_children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .map(|child| (child.pid, child.owns_pid(), child.owns_process_group()))
                .collect();
            oam_core::child::owns_kill_target(pid, std::process::id(), &plain, &raw)
        };
        if !own {
            // Not ours to signal. Which refusal it is comes from the probe:
            // a pid that names no process is ESRCH, as it is under node.
            failed = Some(match kill_process(pid, 0) {
                Err("ESRCH") => "ESRCH",
                _ => "EPERM",
            });
        }
    }
    if failed.is_none()
        && let Err(code) = kill_process(pid, signal)
    {
        failed = Some(code);
    }
    match failed {
        None => rv.set(v8::Integer::new(scope, 0).into()),
        Some(code) => {
            if let Some(text) = v8::String::new(scope, code) {
                rv.set(text.into());
            }
        }
    }
}

/// What `process.kill` answers for a signal number this host cannot deliver,
/// whatever the pid: libuv's uv_kill on Windows (outside 0..NSIG is EINVAL,
/// anything but 0, SIGINT, SIGQUIT, SIGKILL and SIGTERM is ENOSYS), and
/// kill(2)'s EINVAL for a number outside the platform's signal range.
fn signal_refusal(signal: i32) -> Option<&'static str> {
    #[cfg(windows)]
    {
        // libuv's NSIG on Windows.
        const NSIG: i32 = 23;
        if !(0..NSIG).contains(&signal) {
            return Some("EINVAL");
        }
        if !matches!(signal, 0 | 2 | 3 | 9 | 15) {
            return Some("ENOSYS");
        }
        None
    }
    #[cfg(not(windows))]
    {
        // Linux numbers its real-time signals up to 64; the BSDs stop at 31.
        let max = if cfg!(target_os = "linux") { 64 } else { 31 };
        if (0..=max).contains(&signal) {
            None
        } else {
            Some("EINVAL")
        }
    }
}

/// `__oam.node.osSignals()`: the host's `os.constants.signals` as an object,
/// in node's key order (see `os_signals_json`).
fn op_os_signals(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    return_json(scope, &mut rv, &os_signals_json());
}

/// The HOST platform's signal numbers as a JSON object, in the order node's
/// `DefineSignalConstants` (src/node_constants.cc) defines them -- the single
/// source behind `os.constants.signals`, the legacy `node:constants` spread of
/// it, and the numbers `process.kill` hands to kill(2).
///
/// Sourced from `libc`, so the compiler resolves each constant for the target
/// being built: SIGUSR1 is 10 on linux and 30 on darwin, SIGBUS 7 and 10, and
/// one transcribed table sent the wrong signal on the other platform. The key
/// set is node's per platform: `SIGSTKFLT`, `SIGPOLL` and `SIGPWR` are
/// linux-only, `SIGINFO` is the BSDs', and `SIGIOT` / `SIGPOLL` are the older
/// names of `SIGABRT` / `SIGIO` (same numbers). The linux set is the 33 names
/// docs/node-divergences.md entry 14 records for node v22 there; the macOS
/// set follows the same `#ifdef` list and has not been diffed against a node
/// on a Mac.
#[cfg(unix)]
fn os_signals_json() -> String {
    let mut table: Vec<(&'static str, i64)> = vec![
        ("SIGHUP", libc::SIGHUP as i64),
        ("SIGINT", libc::SIGINT as i64),
        ("SIGQUIT", libc::SIGQUIT as i64),
        ("SIGILL", libc::SIGILL as i64),
        ("SIGTRAP", libc::SIGTRAP as i64),
        ("SIGABRT", libc::SIGABRT as i64),
        ("SIGIOT", libc::SIGABRT as i64),
        ("SIGBUS", libc::SIGBUS as i64),
        ("SIGFPE", libc::SIGFPE as i64),
        ("SIGKILL", libc::SIGKILL as i64),
        ("SIGUSR1", libc::SIGUSR1 as i64),
        ("SIGSEGV", libc::SIGSEGV as i64),
        ("SIGUSR2", libc::SIGUSR2 as i64),
        ("SIGPIPE", libc::SIGPIPE as i64),
        ("SIGALRM", libc::SIGALRM as i64),
        ("SIGTERM", libc::SIGTERM as i64),
        ("SIGCHLD", libc::SIGCHLD as i64),
    ];
    // The same target gate oam_core::child_unix::signal_number uses for the
    // two constants libc defines per architecture.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    table.push(("SIGSTKFLT", libc::SIGSTKFLT as i64));
    table.extend_from_slice(&[
        ("SIGCONT", libc::SIGCONT as i64),
        ("SIGSTOP", libc::SIGSTOP as i64),
        ("SIGTSTP", libc::SIGTSTP as i64),
        ("SIGTTIN", libc::SIGTTIN as i64),
        ("SIGTTOU", libc::SIGTTOU as i64),
        ("SIGURG", libc::SIGURG as i64),
        ("SIGXCPU", libc::SIGXCPU as i64),
        ("SIGXFSZ", libc::SIGXFSZ as i64),
        ("SIGVTALRM", libc::SIGVTALRM as i64),
        ("SIGPROF", libc::SIGPROF as i64),
        ("SIGWINCH", libc::SIGWINCH as i64),
        ("SIGIO", libc::SIGIO as i64),
    ]);
    #[cfg(target_os = "linux")]
    table.push(("SIGPOLL", libc::SIGIO as i64));
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    table.push(("SIGPWR", libc::SIGPWR as i64));
    #[cfg(target_os = "macos")]
    table.push(("SIGINFO", libc::SIGINFO as i64));
    table.push(("SIGSYS", libc::SIGSYS as i64));
    errno_object(&table)
}

/// Windows: the eleven names node publishes there, with the CRT's numbers
/// (`SIGABRT` is 22, not POSIX's 6) plus libuv's own `SIGHUP` / `SIGQUIT` /
/// `SIGKILL` / `SIGWINCH`. Transcribed from `os.constants.signals` of node
/// v22.22.2 on Windows; `libc` is not a dependency here, and the set is fixed.
#[cfg(windows)]
fn os_signals_json() -> String {
    const SIGNALS: &[(&str, i64)] = &[
        ("SIGHUP", 1),
        ("SIGINT", 2),
        ("SIGQUIT", 3),
        ("SIGILL", 4),
        ("SIGABRT", 22),
        ("SIGFPE", 8),
        ("SIGKILL", 9),
        ("SIGSEGV", 11),
        ("SIGTERM", 15),
        ("SIGBREAK", 21),
        ("SIGWINCH", 28),
    ];
    errno_object(SIGNALS)
}

/// The Windows half of `process.kill`, the failure as its node code --
/// libuv's uv_kill (src/win/process.c), step for step.
///
/// The process is opened as libuv opens it (PROCESS_TERMINATE |
/// PROCESS_QUERY_INFORMATION | SYNCHRONIZE), so a process this user may see
/// but not signal is EPERM, as under node. And a process that has EXITED is
/// ESRCH, though its pid still names it: a handle someone holds -- this
/// runtime's own, for a child whose exit it has not collected yet -- keeps
/// an exited process's object, and its pid, alive, and OpenProcess succeeds
/// on it. libuv asks the handle: signalled means gone.
#[cfg(windows)]
fn kill_process(pid: i32, signal: i32) -> Result<(), &'static str> {
    // ABI: the signatures match the kernel32 ABI (OpenProcess,
    // TerminateProcess, WaitForSingleObject, CloseHandle); none take pointer
    // arguments, so each call's only obligation is handle validity,
    // discharged at the call sites below.
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn TerminateProcess(handle: isize, exit_code: u32) -> i32;
        fn WaitForSingleObject(handle: isize, milliseconds: u32) -> u32;
        fn CloseHandle(handle: isize) -> i32;
    }
    // libuv's uv_kill (src/win/process.c) refuses a number it cannot deliver
    // first (EINVAL / ENOSYS); signal_refusal is the one copy of that rule.
    // 0 probes; SIGINT, SIGQUIT, SIGKILL and SIGTERM terminate.
    if let Some(code) = signal_refusal(signal) {
        return Err(code);
    }
    // libuv reads pid 0 as this process.
    if pid == 0 && signal == 0 {
        return Ok(());
    }
    // PROCESS_TERMINATE | PROCESS_QUERY_INFORMATION | SYNCHRONIZE.
    const ACCESS: u32 = 0x0001 | 0x0400 | 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    // SAFETY: OpenProcess takes only by-value integers (the access mask
    // above, no inherit, the target pid); no memory is touched. The returned
    // handle is null-checked before use and closed below.
    let handle = unsafe { OpenProcess(ACCESS, 0, pid as u32) };
    if handle == 0 {
        // ERROR_INVALID_PARAMETER (87) is libuv's ESRCH -- the pid names no
        // process -- and a refusal (ERROR_ACCESS_DENIED) is EPERM. Read at
        // once, before anything else can replace the thread's last error.
        return Err(match std::io::Error::last_os_error().raw_os_error() {
            Some(87) => "ESRCH",
            _ => "EPERM",
        });
    }
    // SAFETY: `handle` is the non-null handle OpenProcess returned above,
    // not yet closed, and opened with SYNCHRONIZE (which the zero-timeout
    // wait needs) and PROCESS_TERMINATE. Each call takes it plus by-value
    // integers and touches no caller memory; it is closed exactly once, last.
    unsafe {
        let exited = |handle| WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
        let outcome = if signal == 0 {
            if exited(handle) { Err("ESRCH") } else { Ok(()) }
        } else if TerminateProcess(handle, 1) != 0 {
            Ok(())
        } else if exited(handle) {
            // TerminateProcess refuses a process that has already exited.
            Err("ESRCH")
        } else {
            Err("EPERM")
        };
        CloseHandle(handle);
        outcome
    }
}

/// kill(2), the failure as its node code: ESRCH for a pid that names no
/// process, EINVAL for a number that is no signal on this platform, EPERM
/// otherwise (the one other errno kill(2) documents).
#[cfg(not(windows))]
fn kill_process(pid: i32, signal: i32) -> Result<(), &'static str> {
    // ABI: the declaration matches kill(2)'s ABI (two by-value ints, int
    // return). No memory is referenced.
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: kill takes two by-value integers and touches no caller memory; it
    // is unsafe only as an FFI call. Failure is surfaced via errno, read
    // immediately below.
    let ret = unsafe { kill(pid, signal) };
    if ret != 0 {
        return Err(match std::io::Error::last_os_error().raw_os_error() {
            Some(errno) if errno == libc::ESRCH => "ESRCH",
            Some(errno) if errno == libc::EINVAL => "EINVAL",
            _ => "EPERM",
        });
    }
    Ok(())
}

/// The HOST platform's POSIX errno numbers as JSON, in two groups:
/// `{"errno":{"ENOENT":2,...},"uvOnly":{"EHOSTDOWN":112,...}}`.
///
/// Sourced from `libc`, so the COMPILER resolves each constant for the target
/// being built -- linux, darwin and windows-msvc all disagree (EAGAIN is 11 on
/// linux, 35 on darwin, 11 on the Windows CRT; EADDRINUSE is 98 / 48 / 100),
/// and a transcribed table silently ships one platform's numbers to the other
/// two. A name that does not exist on a target is a COMPILE error here rather
/// than a wrong number at runtime, which is the whole point of building it
/// this way.
///
/// Two consumers in js/node_compat.js, and they want DIFFERENT key sets --
/// which is why this ships two groups rather than one flat table:
///
/// * `os.constants.errno` publishes `errno` verbatim (positive values). That
///   key set is OBSERVABLE and node's is exact -- 79 names on POSIX -- so one
///   extra name is a conformance failure, not a harmless superset.
/// * The libuv error table negates BOTH groups: libuv defines `UV_E<X>` as
///   `-E<X>` wherever the platform has `E<X>`, including for codes node never
///   publishes as a constant (EHOSTDOWN, ESHUTDOWN, ...). Those live in
///   `uvOnly`; without a real host number they would fall back to libuv's
///   fixed value and decode to the wrong name.
///
/// Not sourced here: the ~58 `WSA*` winsock codes node additionally publishes
/// in `os.constants.errno` on Windows. libc is a `cfg(unix)` dependency and
/// does not carry them as errno constants either way, so they live in the
/// transcribed `#[cfg(windows)]` arm below rather than being invented here.
#[cfg(unix)]
fn posix_errno_json() -> String {
    macro_rules! errno_entries {
        ($($name:ident),* $(,)?) => {
            &[$((stringify!($name), libc::$name as i64)),*][..]
        };
    }

    // Group 1 -- EXACTLY the set node publishes as os.constants.errno on this
    // platform. A name only libuv needs belongs in group 2 below, not here:
    // conformance/cases/87-os-errno-constants-platform.mjs diffs this key set
    // against the real node on the same host, byte for byte.
    let mut errno: Vec<(&'static str, i64)> = errno_entries![
        E2BIG,
        EACCES,
        EADDRINUSE,
        EADDRNOTAVAIL,
        EAFNOSUPPORT,
        EAGAIN,
        EALREADY,
        EBADF,
        EBADMSG,
        EBUSY,
        ECANCELED,
        ECHILD,
        ECONNABORTED,
        ECONNREFUSED,
        ECONNRESET,
        EDEADLK,
        EDESTADDRREQ,
        EDOM,
        EEXIST,
        EFAULT,
        EFBIG,
        EHOSTUNREACH,
        EIDRM,
        EILSEQ,
        EINPROGRESS,
        EINTR,
        EINVAL,
        EIO,
        EISCONN,
        EISDIR,
        ELOOP,
        EMFILE,
        EMLINK,
        EMSGSIZE,
        ENAMETOOLONG,
        ENETDOWN,
        ENETRESET,
        ENETUNREACH,
        ENFILE,
        ENOBUFS,
        ENODATA,
        ENODEV,
        ENOENT,
        ENOEXEC,
        ENOLCK,
        ENOLINK,
        ENOMEM,
        ENOMSG,
        ENOPROTOOPT,
        ENOSPC,
        ENOSR,
        ENOSTR,
        ENOSYS,
        ENOTCONN,
        ENOTDIR,
        ENOTEMPTY,
        ENOTSOCK,
        ENOTSUP,
        ENOTTY,
        ENXIO,
        EOPNOTSUPP,
        EOVERFLOW,
        EPERM,
        EPIPE,
        EPROTO,
        EPROTONOSUPPORT,
        EPROTOTYPE,
        ERANGE,
        EROFS,
        ESPIPE,
        ESRCH,
        ETIME,
        ETIMEDOUT,
        ETXTBSY,
        EWOULDBLOCK,
        EXDEV
    ]
    .to_vec();

    // Present on both unix families, absent from the Windows CRT -- and node
    // publishes all three, which is what completes the POSIX 79.
    errno.extend_from_slice(errno_entries![EDQUOT, EMULTIHOP, ESTALE]);

    // Group 2 -- names node does NOT publish as a constant, that the libuv
    // table still needs the host's real number for (js/node_compat.js
    // uvErrnoTable). Also unix-only: the Windows CRT has none of them.
    let mut uv_only: Vec<(&'static str, i64)> =
        errno_entries![EHOSTDOWN, ESHUTDOWN, ESOCKTNOSUPPORT].to_vec();
    #[cfg(target_os = "linux")]
    uv_only.extend_from_slice(errno_entries![ENONET, EREMOTEIO, EUNATCH]);
    #[cfg(target_os = "macos")]
    uv_only.extend_from_slice(errno_entries![EFTYPE]);

    errno.sort_unstable();
    uv_only.sort_unstable();
    format!(
        "{{\"errno\":{},\"uvOnly\":{}}}",
        errno_object(&errno),
        errno_object(&uv_only)
    )
}

/// The Windows arm of the table above. `libc` is deliberately a `cfg(unix)`
/// dependency in this crate (and in oam_core) so the Windows binary never
/// pulls it, so there is no compiler-resolved source here -- these are the
/// fixed MSVC CRT `errno.h` values plus the Winsock `WSA*` codes, which is
/// exactly the set node publishes on win32.
///
/// Transcribed, unlike the unix arm -- but checkable: Windows is the one host
/// where the full table can be diffed against a real node in CI, and
/// conformance/cases pins every key=value pair against it. The same
/// justification as UV_FALLBACK_ERRNO in js/node_compat.js, which is likewise
/// a set of fixed constants libuv itself hardcodes for this platform.
#[cfg(windows)]
fn posix_errno_json() -> String {
    const ERRNO: &[(&str, i64)] = &[
        ("E2BIG", 7),
        ("EACCES", 13),
        ("EADDRINUSE", 100),
        ("EADDRNOTAVAIL", 101),
        ("EAFNOSUPPORT", 102),
        ("EAGAIN", 11),
        ("EALREADY", 103),
        ("EBADF", 9),
        ("EBADMSG", 104),
        ("EBUSY", 16),
        ("ECANCELED", 105),
        ("ECHILD", 10),
        ("ECONNABORTED", 106),
        ("ECONNREFUSED", 107),
        ("ECONNRESET", 108),
        ("EDEADLK", 36),
        ("EDESTADDRREQ", 109),
        ("EDOM", 33),
        ("EEXIST", 17),
        ("EFAULT", 14),
        ("EFBIG", 27),
        ("EHOSTUNREACH", 110),
        ("EIDRM", 111),
        ("EILSEQ", 42),
        ("EINPROGRESS", 112),
        ("EINTR", 4),
        ("EINVAL", 22),
        ("EIO", 5),
        ("EISCONN", 113),
        ("EISDIR", 21),
        ("ELOOP", 114),
        ("EMFILE", 24),
        ("EMLINK", 31),
        ("EMSGSIZE", 115),
        ("ENAMETOOLONG", 38),
        ("ENETDOWN", 116),
        ("ENETRESET", 117),
        ("ENETUNREACH", 118),
        ("ENFILE", 23),
        ("ENOBUFS", 119),
        ("ENODATA", 120),
        ("ENODEV", 19),
        ("ENOENT", 2),
        ("ENOEXEC", 8),
        ("ENOLCK", 39),
        ("ENOLINK", 121),
        ("ENOMEM", 12),
        ("ENOMSG", 122),
        ("ENOPROTOOPT", 123),
        ("ENOSPC", 28),
        ("ENOSR", 124),
        ("ENOSTR", 125),
        ("ENOSYS", 40),
        ("ENOTCONN", 126),
        ("ENOTDIR", 20),
        ("ENOTEMPTY", 41),
        ("ENOTSOCK", 128),
        ("ENOTSUP", 129),
        ("ENOTTY", 25),
        ("ENXIO", 6),
        ("EOPNOTSUPP", 130),
        ("EOVERFLOW", 132),
        ("EPERM", 1),
        ("EPIPE", 32),
        ("EPROTO", 134),
        ("EPROTONOSUPPORT", 135),
        ("EPROTOTYPE", 136),
        ("ERANGE", 34),
        ("EROFS", 30),
        ("ESPIPE", 29),
        ("ESRCH", 3),
        ("ETIME", 137),
        ("ETIMEDOUT", 138),
        ("ETXTBSY", 139),
        ("EWOULDBLOCK", 140),
        ("EXDEV", 18),
        ("WSAEINTR", 10004),
        ("WSAEBADF", 10009),
        ("WSAEACCES", 10013),
        ("WSAEFAULT", 10014),
        ("WSAEINVAL", 10022),
        ("WSAEMFILE", 10024),
        ("WSAEWOULDBLOCK", 10035),
        ("WSAEINPROGRESS", 10036),
        ("WSAEALREADY", 10037),
        ("WSAENOTSOCK", 10038),
        ("WSAEDESTADDRREQ", 10039),
        ("WSAEMSGSIZE", 10040),
        ("WSAEPROTOTYPE", 10041),
        ("WSAENOPROTOOPT", 10042),
        ("WSAEPROTONOSUPPORT", 10043),
        ("WSAESOCKTNOSUPPORT", 10044),
        ("WSAEOPNOTSUPP", 10045),
        ("WSAEPFNOSUPPORT", 10046),
        ("WSAEAFNOSUPPORT", 10047),
        ("WSAEADDRINUSE", 10048),
        ("WSAEADDRNOTAVAIL", 10049),
        ("WSAENETDOWN", 10050),
        ("WSAENETUNREACH", 10051),
        ("WSAENETRESET", 10052),
        ("WSAECONNABORTED", 10053),
        ("WSAECONNRESET", 10054),
        ("WSAENOBUFS", 10055),
        ("WSAEISCONN", 10056),
        ("WSAENOTCONN", 10057),
        ("WSAESHUTDOWN", 10058),
        ("WSAETOOMANYREFS", 10059),
        ("WSAETIMEDOUT", 10060),
        ("WSAECONNREFUSED", 10061),
        ("WSAELOOP", 10062),
        ("WSAENAMETOOLONG", 10063),
        ("WSAEHOSTDOWN", 10064),
        ("WSAEHOSTUNREACH", 10065),
        ("WSAENOTEMPTY", 10066),
        ("WSAEPROCLIM", 10067),
        ("WSAEUSERS", 10068),
        ("WSAEDQUOT", 10069),
        ("WSAESTALE", 10070),
        ("WSAEREMOTE", 10071),
        ("WSASYSNOTREADY", 10091),
        ("WSAVERNOTSUPPORTED", 10092),
        ("WSANOTINITIALISED", 10093),
        ("WSAEDISCON", 10101),
        ("WSAENOMORE", 10102),
        ("WSAECANCELLED", 10103),
        ("WSAEINVALIDPROCTABLE", 10104),
        ("WSAEINVALIDPROVIDER", 10105),
        ("WSAEPROVIDERFAILEDINIT", 10106),
        ("WSASYSCALLFAILURE", 10107),
        ("WSASERVICE_NOT_FOUND", 10108),
        ("WSATYPE_NOT_FOUND", 10109),
        ("WSA_E_NO_MORE", 10110),
        ("WSA_E_CANCELLED", 10111),
        ("WSAEREFUSED", 10112),
    ];
    // Same two-group shape as the unix arm, with an EMPTY `uvOnly`: every one
    // of libuv's error macros is `_WIN32` here, so it takes the fixed fallback
    // number for every code and never borrows a CRT errno. The published
    // `errno` group is unchanged -- exactly the set node has on win32.
    format!("{{\"errno\":{},\"uvOnly\":{{}}}}", errno_object(ERRNO))
}

/// `[("ENOENT", 2), ...]` as a JSON object literal. The keys are ASCII errno
/// identifiers and the values are integers, so nothing here needs escaping.
fn errno_object(entries: &[(&str, i64)]) -> String {
    let mut json = String::from("{");
    for (i, (name, value)) in entries.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!("\"{name}\":{value}"));
    }
    json.push('}');
    json
}

#[cfg(test)]
mod permission_audit {
    // ---------------------------------------------------- permission-gate audit
    //
    // A SOURCE-LEVEL gate on the permission model. Every op that reaches the
    // filesystem, spawns a process, or starts a child isolate must either perform
    // a permission check or be listed below with the reason it does not need one.
    //
    // Why this exists rather than trusting review: the checks were added by hand
    // and drifted badly -- 38 of 47 fs ops had none, and `child_process` had none
    // at all, so `--permission` could be escaped with a single `execSync`. Nothing
    // failed when an op was added without a check, which is precisely the shape of
    // bug that ships. This test fails the moment a new op appears without one.
    #[test]
    fn every_sensitive_op_checks_permissions_or_is_explicitly_exempt() {
        // fd-based ops are exempt BY CAPABILITY: the descriptor can only have come
        // from `open`, which is checked, so re-checking a path here would be
        // checking a path the caller no longer names. Node draws the line in the
        // same place. Anything added to this list needs a reason of that quality.
        const EXEMPT: &[(&str, &str)] = &[
            (
                "op_fs_open_flag_bits",
                "a table of constants: touches no file",
            ),
            ("op_fs_read_chunk", "fd from a checked open()"),
            ("op_fs_write_chunk", "fd from a checked open()"),
            ("op_fs_close", "fd from a checked open()"),
            ("op_fs_read_sync", "fd from a checked open()"),
            ("op_fs_write_sync", "fd from a checked open()"),
            ("op_fs_close_sync", "fd from a checked open()"),
            ("op_fs_fstat", "fd from a checked open()"),
            ("op_fs_fstat_sync", "fd from a checked open()"),
            ("op_fs_fsync", "fd from a checked open()"),
            ("op_fs_fsync_sync", "fd from a checked open()"),
            ("op_fs_fdatasync", "fd from a checked open()"),
            ("op_fs_fdatasync_sync", "fd from a checked open()"),
            ("op_fs_ftruncate", "fd from a checked open()"),
            ("op_fs_ftruncate_sync", "fd from a checked open()"),
            ("op_fs_fchmod", "fd from a checked open()"),
            ("op_fs_fchmod_sync", "fd from a checked open()"),
            ("op_fs_fchown", "fd from a checked open()"),
            ("op_fs_fchown_sync", "fd from a checked open()"),
            ("op_fs_futimes", "fd from a checked open()"),
            ("op_fs_futimes_sync", "fd from a checked open()"),
            (
                "op_fs_os_path_of",
                "computes a path string from the cwd; opens nothing",
            ),
            (
                "op_fs_shown_path_of",
                "computes a path string from the cwd; opens nothing",
            ),
            (
                "op_fs_watch_next",
                "reads events of a watcher whose path was checked at fsWatchStart",
            ),
            (
                "op_fs_watch_close",
                "stops a watcher whose path was checked at fsWatchStart",
            ),
            (
                "op_fs_watch_set_ref",
                "flips loop-liveness of a watcher checked at fsWatchStart; touches no file",
            ),
            (
                "op_spawn_kill",
                "signals a child already permitted at spawn",
            ),
            (
                "op_spawn_read_stdout",
                "reads a pipe of an already-spawned child",
            ),
            (
                "op_spawn_read_stderr",
                "reads a pipe of an already-spawned child",
            ),
            ("op_spawn_write", "writes stdin of an already-spawned child"),
            (
                "op_spawn_close_stdin",
                "closes a pipe of an already-spawned child",
            ),
            ("op_spawn_wait", "awaits a child already permitted at spawn"),
            (
                "op_spawn_set_ref",
                "flips loop-liveness of a child already permitted at spawn; touches no file",
            ),
            (
                "op_spawn_forget",
                "drops the ref bookkeeping of a child already permitted at spawn; touches no file",
            ),
            (
                "op_spawn_extra_read",
                "reads a pipe of an already-spawned child",
            ),
            (
                "op_spawn_extra_write",
                "writes a pipe of an already-spawned child",
            ),
            (
                "op_spawn_extra_close_fd",
                "closes a pipe of an already-spawned child",
            ),
            (
                "op_spawn_extra_wait",
                "awaits a child already permitted at spawn",
            ),
            (
                "op_spawn_extra_kill",
                "signals a child already permitted at spawn",
            ),
            (
                "op_cluster_worker_wait",
                "awaits a child already permitted at fork",
            ),
            (
                "op_cluster_worker_kill",
                "signals a child already permitted at fork",
            ),
            (
                "op_cluster_is_worker",
                "reads an env flag set by the forked parent",
            ),
            (
                "op_fork_ipc_port",
                "reads the channel port the forking parent put in the environment; opens nothing",
            ),
            (
                "op_fork_ipc_queue",
                "holds a message for the channel the forking parent opened; names no address",
            ),
            (
                "op_fork_ipc_queue_clear",
                "drops the messages held for the forking parent's channel",
            ),
            (
                "op_worker_post_message",
                "posts to a worker already permitted at workerNew / forkSpawn",
            ),
            (
                "op_worker_recv_message",
                "receives from a worker already permitted at workerNew / forkSpawn",
            ),
            (
                "op_worker_terminate",
                "stops a worker that was already permitted at workerNew / forkSpawn",
            ),
            ("op_worker_thread_id", "reads this isolate's own thread id"),
            (
                "op_worker_is_main_thread",
                "reads whether this isolate is a worker thread; starts nothing",
            ),
            ("op_worker_get_data", "reads this worker's own workerData"),
        ];

        // The name of the top-level `fn` item a line opens, if it opens one:
        // `fn name(`, with or without a visibility (`pub(crate) fn name<'s>(`).
        // Only column 0 counts, so a nested or indented fn -- this test's own
        // helpers included -- is part of the item around it.
        fn top_level_fn_name(line: &str) -> Option<&str> {
            let rest = ["pub(crate) ", "pub(super) ", "pub "]
                .iter()
                .find_map(|visibility| line.strip_prefix(*visibility))
                .unwrap_or(line);
            let rest = rest.strip_prefix("fn ")?;
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            let name = &rest[..end];
            if name.is_empty() {
                return None;
            }
            Some(name)
        }

        let mut offenders = Vec::new();
        // The EXEMPT entries the audit actually excused an op by. One that is
        // never consulted names an op that is gone, renamed, or outside the
        // audited families (the net ops are not audited here), and would
        // otherwise sit in the list reading as coverage.
        let mut consulted: Vec<&'static str> = Vec::new();
        let check = |name: Option<&str>,
                     body: &str,
                     offenders: &mut Vec<String>,
                     consulted: &mut Vec<&'static str>| {
            let Some(name) = name else { return };
            let sensitive = name.starts_with("op_fs_")
                || name.starts_with("op_spawn_")
                || name.starts_with("op_cluster_")
                || name.starts_with("op_process_exec")
                // The ops that start a child isolate, and everything named
                // beside them.
                || name.starts_with("op_worker_")
                || name.starts_with("op_fork_");
            if !sensitive {
                return;
            }
            if let Some((exempt, _)) = EXEMPT.iter().find(|(n, _)| *n == name) {
                consulted.push(*exempt);
                return;
            }
            // No op is excused by its shape. There used to be an escape here
            // for stand-in ops that only threw "... only implemented on
            // Windows"; those are gone (both shipped families have the real
            // spawnExtra ops), and an escape keyed on message text was one
            // more way to skip an op that does reach an operation.
            //
            // Deliberately a list of CHECK spellings rather than an allowlist
            // of operation surfaces (`std::fs`, `oam_core::`, ...). The
            // allowlist version silently skipped `op_fs_exists_sync`, which
            // reaches the filesystem through `std::path::Path::exists`, and
            // `op_fs_open_sync` -- both were checked at the time, so the gate
            // looked green while covering neither. An allowlist of API
            // surfaces can never be complete.
            let checked = body.contains("fs_path_arg(")
            || body.contains("fs_path_of(")
            // readdir's path: checked like `fs_path_of`'s (`fs_path_checked`).
            || body.contains("scandir_path_arg(")
                || body.contains("open_path_of(")
            || body.contains("check_fs_as_given(")
            || body.contains("check_child_perm")
            || body.contains("check_worker_perm")
            // Direct form: `get_permissions(scope).check_child(..)`.
            || body.contains(".check_read(")
            || body.contains(".check_write(")
            || body.contains(".check_child(")
            || body.contains(".check_worker(");
            if !checked {
                offenders.push(name.to_string());
            }
        };

        // One chunk per top-level fn: from its `fn` line to the `}` that closes
        // it at column 0 (rustfmt's layout, which CI enforces), less its `//`
        // comment lines. A spelling on any one branch still counts for the
        // whole op: this is a source-level gate and cannot see branches. The
        // body used to run on to the next line starting with `fn `, so a
        // `pub(crate) fn`
        // helper below an op -- and that helper's permission check -- counted
        // as part of the op above it. ops.rs is audited too: forkSpawn, which
        // starts a child isolate, lives there.
        for source in [include_str!("node_ops.rs"), include_str!("ops.rs")] {
            let mut current: Option<&str> = None;
            let mut body = String::new();
            for line in source.lines() {
                if let Some(name) = top_level_fn_name(line) {
                    check(current, &body, &mut offenders, &mut consulted);
                    current = Some(name);
                    body.clear();
                    body.push_str(line);
                    body.push('\n');
                    // An empty body is closed on its own line: `fn f() {}`.
                    if line.trim_end().ends_with("{}") {
                        check(current.take(), &body, &mut offenders, &mut consulted);
                        body.clear();
                    }
                    continue;
                }
                if current.is_some() {
                    // A comment line is not code: one that names a check
                    // (`// see fs_path_of(`) must not read as the check.
                    if !line.trim_start().starts_with("//") {
                        body.push_str(line);
                        body.push('\n');
                    }
                    if line == "}" {
                        check(current.take(), &body, &mut offenders, &mut consulted);
                        body.clear();
                    }
                }
            }
            check(current, &body, &mut offenders, &mut consulted);
        }

        let never_consulted: Vec<&str> = EXEMPT
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| !consulted.contains(name))
            .collect();
        assert!(
            never_consulted.is_empty(),
            "these EXEMPT entries excuse nothing -- no audited top-level op has \
             the name (removed, renamed, or not in a family this test audits):\n  {}\n\n\
             Delete the entry, or extend the audit to the op's family.",
            never_consulted.join("\n  ")
        );

        // The parser itself: a visibility or a generic list must not hide an
        // op from the audit, and an indented fn is not a top-level item.
        assert_eq!(top_level_fn_name("fn op_fs_open("), Some("op_fs_open"));
        assert_eq!(
            top_level_fn_name("pub(crate) fn op_fs_stat<'s>("),
            Some("op_fs_stat")
        );
        assert_eq!(top_level_fn_name("pub fn op_x() {}"), Some("op_x"));
        assert_eq!(top_level_fn_name("    fn nested() {"), None);
        assert_eq!(top_level_fn_name("// fn in_a_comment("), None);

        assert!(
            offenders.is_empty(),
            "these ops touch the filesystem or spawn without a permission check:\n  {}\n\n\
         Add the appropriate check_*_perm call, or -- if the op is safe by \
         capability (it only handles an fd or child already gated at creation) \
         -- add it to EXEMPT in this test with the reason.",
            offenders.join("\n  ")
        );
    }
}
