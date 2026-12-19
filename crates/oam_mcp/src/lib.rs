//! oam_mcp: the runtime's introspection, served to coding agents over MCP.
//!
//! This is the agent half of the wedge: every tool result is ODIF — the
//! same stable codes and spans the CLI emits — so an agent can run
//! check -> fix -> run without scraping prose.
//!
//! v1 transport: stdio (newline-delimited JSON-RPC 2.0), the shape local
//! agents (Claude Code, Cursor) consume dev tools in. The stateless
//! Streamable HTTP transport (MCP 2026-07-28) is not built yet (the `oam_http`
//! crate it was planned to arrive with was never created).
//! Dispatch is a pure function (message in, response out) so the protocol
//! logic unit-tests without processes or pipes.

// AI-POLICY gate 5: this crate carries no `unsafe`. `forbid` (not `deny`) so it
// can never be silently reintroduced under an inner `#[allow(unsafe_code)]`.
#![forbid(unsafe_code)]

use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;

/// Newest protocol revision we speak, and the answer to any `initialize`
/// that asks for a version we do not support (or for none).
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

/// Every revision `initialize` will agree to, newest first. The server
/// itself is stateless and tools-only, so these revisions describe the same
/// wire behaviour here but for one thing: 2025-03-26 has JSON-RPC batches (a
/// line that is an array of messages), which the revisions on either side of
/// it do not. Because the server keeps no record of the version it agreed
/// to, a batch is answered whichever revision was negotiated.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The version `initialize` answers with: the requested one when we support
/// it, otherwise the latest. We negotiate rather than echo -- the lifecycle
/// spec says a server that does not support the requested version "MUST
/// respond with another protocol version it supports", and the client then
/// decides whether it can speak that.
fn negotiate(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| SUPPORTED_PROTOCOL_VERSIONS.iter().find(|v| **v == r))
        .copied()
        .unwrap_or(LATEST_PROTOCOL_VERSION)
}

/// Serve MCP over stdio until stdin closes. Responses are written as one
/// JSON line each; notifications produce no response. Lines are read as
/// bytes and lossy-decoded: one non-UTF-8 line from a buggy client gets the
/// graceful -32700, not server death (BufRead::lines would Err and exit).
///
/// Messages are answered one at a time, in the order they arrive. Stdin is
/// read on a thread of its own so that two messages are seen while a tool
/// call is still running (an `oam_run` can take its whole budget): a
/// `notifications/cancelled` naming the running request ends it, and a
/// `ping` is answered at once instead of after it.
pub fn serve_stdio() -> std::io::Result<()> {
    let flight = std::sync::Arc::new(std::sync::Mutex::new(Flight::default()));
    // Bounded: a client that writes faster than tool calls finish is held
    // at the pipe rather than buffered without limit.
    let (lines_tx, lines_rx) = std::sync::mpsc::sync_channel::<std::io::Result<String>>(1024);
    let reader_flight = std::sync::Arc::clone(&flight);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut stdin = stdin.lock();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match stdin.read_until(b'\n', &mut buf) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) => {
                    let _ = lines_tx.send(Err(e));
                    return;
                }
            }
            let line = String::from_utf8_lossy(&buf).trim().to_string();
            if line.is_empty() {
                continue;
            }
            let intercepted = {
                let mut flight = reader_flight.lock().unwrap_or_else(|e| e.into_inner());
                intercept(&line, &mut flight)
            };
            match intercepted {
                Intercept::Forward => {
                    // Counted before it is sent, so a `ping` read next sees
                    // work ahead of it even before the loop has taken it up.
                    reader_flight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .queued += 1;
                    if lines_tx.send(Ok(line)).is_err() {
                        return;
                    }
                }
                Intercept::Consumed => {}
                Intercept::Answer(response) => {
                    let _ = write_response(&response);
                }
            }
        }
    });

    // Ends when the reader does: end of input, or a read error it passed on.
    while let Ok(line) = lines_rx.recv() {
        let line = line?;
        let message: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                {
                    let mut flight = flight.lock().unwrap_or_else(|e| e.into_inner());
                    flight.queued = flight.queued.saturating_sub(1);
                }
                write_response(&parse_error())?;
                continue;
            }
        };
        let id = message.as_object().and_then(|m| m.get("id")).cloned();
        {
            let mut flight = flight.lock().unwrap_or_else(|e| e.into_inner());
            // Taken up: no longer queued, and (below, under the same lock)
            // either skipped or the message being served.
            flight.queued = flight.queued.saturating_sub(1);
            // Cancelled before it was reached: not run, and not answered
            // (the sender of a cancellation expects no response).
            if let Some(id) = &id
                && let Some(at) = flight.pending.iter().position(|p| p == id)
            {
                flight.pending.remove(at);
                continue;
            }
            flight.busy = true;
            flight.serving = id;
            flight.cancelled = false;
        }
        let cancelled = || flight.lock().unwrap_or_else(|e| e.into_inner()).cancelled;
        let response = handle_value(&message, &cancelled);
        let was_cancelled = {
            let mut flight = flight.lock().unwrap_or_else(|e| e.into_inner());
            flight.busy = false;
            flight.serving = None;
            std::mem::take(&mut flight.cancelled)
        };
        if !was_cancelled && let Some(response) = response {
            write_response(&response)?;
        }
    }
    Ok(())
}

/// One response line, written and flushed under the stdout lock: the reader
/// thread answers a `ping` while the dispatch loop may be writing too.
fn write_response(response: &Value) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{response}")?;
    stdout.flush()
}

/// How many cancellations of requests not yet reached are remembered. One
/// that names a request already answered is never matched, so the list is
/// bounded and the oldest entry gives way.
const MAX_PENDING_CANCELS: usize = 64;

/// What the stdin reader and the dispatch loop share about the message
/// being served.
#[derive(Default)]
struct Flight {
    /// A message is being handled.
    busy: bool,
    /// Lines the reader has forwarded that the dispatch loop has not taken
    /// up yet.
    queued: usize,
    /// Its id, when it is a single request (a batch has none of its own).
    serving: Option<Value>,
    /// A `notifications/cancelled` named `serving` while it ran.
    cancelled: bool,
    /// Ids cancelled before the loop reached them.
    pending: Vec<Value>,
}

/// What the reader does with a line before the dispatch loop sees it.
#[derive(Debug, PartialEq)]
enum Intercept {
    /// Nothing: the dispatch loop handles it, in its turn.
    Forward,
    /// Acted on here; there is nothing to answer.
    Consumed,
    /// Answered here, with this.
    Answer(Value),
}

/// The two messages that cannot wait for the one being served: a
/// cancellation (recorded for the dispatch loop, which ends the running
/// call or skips a queued one) and a `ping` that arrives mid-call. Every
/// other line is forwarded untouched, without being parsed here.
fn intercept(line: &str, flight: &mut Flight) -> Intercept {
    if !line.contains("notifications/cancelled") && !line.contains("\"ping\"") {
        return Intercept::Forward;
    }
    let Ok(Value::Object(message)) = serde_json::from_str::<Value>(line) else {
        return Intercept::Forward;
    };
    match message.get("method").and_then(Value::as_str) {
        Some("notifications/cancelled") if !message.contains_key("id") => {
            if let Some(id) = message.get("params").and_then(|p| p.get("requestId")) {
                if flight.serving.as_ref() == Some(id) {
                    flight.cancelled = true;
                } else {
                    if flight.pending.len() >= MAX_PENDING_CANCELS {
                        flight.pending.remove(0);
                    }
                    flight.pending.push(id.clone());
                }
            }
            Intercept::Consumed
        }
        Some("ping") if flight.busy || flight.queued > 0 => match message.get("id") {
            Some(id) => Intercept::Answer(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
            None => Intercept::Forward,
        },
        _ => Intercept::Forward,
    }
}

fn parse_error() -> Value {
    error_response(Value::Null, -32700, "parse error: not valid JSON")
}

/// One line in, at most one response line out (None when nothing in it asks
/// for an answer: a notification, or a batch of them).
pub fn handle_line(line: &str) -> Option<String> {
    let message: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return Some(parse_error().to_string()),
    };
    handle_value(&message, &|| false).map(|r| r.to_string())
}

/// A parsed line: one message, or a JSON-RPC batch of them. A batch is
/// answered with the array of its members' responses, in order, and with
/// nothing when no member asked for one; an empty batch is itself an invalid
/// request. `cancelled` is asked by a long tool call whether to stop.
fn handle_value(message: &Value, cancelled: &dyn Fn() -> bool) -> Option<Value> {
    match message {
        Value::Array(batch) if batch.is_empty() => Some(error_response(
            Value::Null,
            -32600,
            "invalid request: empty batch",
        )),
        Value::Array(batch) => {
            let responses: Vec<Value> = batch
                .iter()
                .filter_map(|member| handle_message(member, cancelled))
                .collect();
            if responses.is_empty() {
                None
            } else {
                Some(Value::Array(responses))
            }
        }
        single => handle_message(single, cancelled),
    }
}

fn handle_message(message: &Value, cancelled: &dyn Fn() -> bool) -> Option<Value> {
    // Anything but an object is not a message at all. It has no id to stay
    // silent about, so it is answered -- a client waiting on it would wait
    // for ever otherwise.
    if !message.is_object() {
        return Some(error_response(
            Value::Null,
            -32600,
            "invalid request: a message must be a JSON object",
        ));
    }
    let id = message.get("id").cloned();
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = message.get("params").cloned().unwrap_or(json!({}));

    // Notifications (no id) get processing but never a response.
    let is_notification = id.is_none();
    if is_notification {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    let result = match method {
        "initialize" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            json!({
                "protocolVersion": negotiate(requested),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "oam", "version": env!("CARGO_PKG_VERSION") },
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tool_definitions() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            // An Err here is a request the tool could not take (an unknown
            // tool, a missing argument): -32602. A tool that ran and failed
            // answers Ok with isError: true instead, as MCP reports tool
            // execution failures, so an agent does not rewrite arguments
            // that were fine.
            match call_tool(name, &arguments, cancelled) {
                Ok(result) => result,
                Err(message) => {
                    return Some(error_response(id, -32602, &message));
                }
            }
        }
        // Everything else, `server/discover` included, is a plain -32601
        // with the id echoed: the legacy signal a dual-era client's discover
        // probe falls back to `initialize` on.
        _ => {
            return Some(error_response(
                id,
                -32601,
                &format!("method not found: {method}"),
            ));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "oam_check",
            "description": "Type-check a TypeScript file or project with tsgo (TypeScript 7 native). Uses the per-project daemon for instant repeat checks; falls back to a one-shot check if the daemon is unavailable. Returns ODIF diagnostics: stable codes (OAM-TS*), file:line:col spans, severities. Empty diagnostics = clean.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "A .ts file or directory; nearest tsconfig.json upward wins. Defaults to cwd." }
                }
            }
        },
        {
            "name": "oam_run",
            "description": "Run a JavaScript/TypeScript file with the oam runtime. Returns exit code, stdout, and ODIF diagnostics (parse/resolve/runtime errors) as structured data. Kills the script and reports timedOut=true if it exceeds the time budget (long-lived servers/intervals will always hit it); only the script's own process is killed, so processes it started (a dev server, a watcher) keep running. stdout and stderr are each kept up to 1 MiB; past that the rest is dropped and stdoutTruncated / stderrTruncated is true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file": { "type": "string", "description": "Path to the .js/.mjs/.ts/.mts entry file." },
                    "timeoutMs": { "type": "number", "description": "Time budget in milliseconds (default 30000, max 600000)." }
                },
                "required": ["file"]
            }
        },
        {
            "name": "oam_project_info",
            "description": "Runtime and project facts: oam version, cwd, nearest tsconfig.json, whether tsgo (type checker) is available.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "oam_explain",
            "description": "Explain an ODIF diagnostic code (e.g. OAM-MOD0002, OAM-TS2322): what it means and what usually fixes it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "The ODIF code to explain." }
                },
                "required": ["code"]
            }
        }
    ])
}

fn call_tool(name: &str, arguments: &Value, cancelled: &dyn Fn() -> bool) -> Result<Value, String> {
    match name {
        "oam_check" => {
            let path = arguments.get("path").and_then(Value::as_str).unwrap_or(".");
            let check_result = match oam_ts::daemon::check_via_daemon(&PathBuf::from(path)) {
                Ok(diagnostics) => Ok(diagnostics),
                Err(_) => oam_ts::check(&PathBuf::from(path)),
            };
            match check_result {
                Ok(diagnostics) => {
                    let lines: Vec<Value> = diagnostics
                        .iter()
                        .map(|d| serde_json::to_value(d).expect("ODIF serializes"))
                        .collect();
                    Ok(tool_text(
                        &json!({ "diagnostics": lines, "errorCount": diagnostics.iter().filter(|d| matches!(d.severity, oam_diagnostics::Severity::Error)).count() })
                            .to_string(),
                        false,
                    ))
                }
                Err(failure) => Ok(tool_text(&failure.to_jsonl(), true)),
            }
        }
        "oam_run" => {
            let file = arguments
                .get("file")
                .and_then(Value::as_str)
                .ok_or("oam_run requires 'file'")?;
            let timeout_ms = arguments
                .get("timeoutMs")
                .and_then(Value::as_f64)
                .unwrap_or(30_000.0)
                .clamp(100.0, 600_000.0) as u64;
            Ok(run_subprocess(file, timeout_ms, cancelled)
                .unwrap_or_else(|failure| tool_text(&failure, true)))
        }
        "oam_project_info" => {
            let cwd = match std::env::current_dir() {
                Ok(cwd) => cwd,
                Err(e) => return Ok(tool_text(&format!("cwd: {e}"), true)),
            };
            let tsconfig = oam_ts::find_tsconfig(&cwd);
            // available() is a --version probe (milliseconds); the old
            // check()-on-a-fake-file probe could run a FULL project
            // typecheck, and misreported missing tsgo as available.
            let tsgo_version = oam_ts::available().ok();
            let payload = json!({
                "version": env!("CARGO_PKG_VERSION"),
                "cwd": cwd.to_string_lossy(),
                "tsconfig": tsconfig.map(|p| p.to_string_lossy().into_owned()),
                "tsgoAvailable": tsgo_version.is_some(),
                "tsgoVersion": tsgo_version,
            });
            Ok(tool_text(&payload.to_string(), false))
        }
        "oam_explain" => {
            let code = arguments
                .get("code")
                .and_then(Value::as_str)
                .ok_or("oam_explain requires 'code'")?;
            Ok(tool_text(&explain_code(code), false))
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

/// How long, past the budget (or past a kill at the budget), the tool waits
/// for the output pipes to close before it answers with what arrived.
const PIPE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// How much of each of the script's output streams `oam_run` keeps. The
/// answer is one JSON line held in memory on both ends, and a script stuck
/// in a print loop writes without limit for its whole budget.
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

/// One output stream as captured: the first [`MAX_CAPTURE_BYTES`] of it, and
/// how many bytes came after.
#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    dropped: u64,
}

impl Captured {
    fn push(&mut self, chunk: &[u8]) {
        let room = MAX_CAPTURE_BYTES.saturating_sub(self.bytes.len());
        let kept = chunk.len().min(room);
        self.bytes.extend_from_slice(&chunk[..kept]);
        self.dropped += (chunk.len() - kept) as u64;
    }

    /// The text, and whether any of the stream was dropped. A dropped tail
    /// is said in the text too, on a line of its own, so a reader of the
    /// output alone is not left thinking it saw all of it.
    fn into_text(self) -> (String, bool) {
        let mut text = String::from_utf8_lossy(&self.bytes).into_owned();
        let truncated = self.dropped > 0;
        if truncated {
            text.push_str(&format!(
                "\n[oam_run: output truncated: the first {MAX_CAPTURE_BYTES} bytes are kept, \
                 {} more were dropped]\n",
                self.dropped
            ));
        }
        (text, truncated)
    }
}

/// Drain `pipe` on a thread into a buffer the caller can take at any time,
/// sending on `closed` at end of file. The caller never has to wait for the
/// end of file: a process the script started can hold the pipe open long
/// after the script is gone. Once taken, the buffer is `None` and whatever
/// such a process writes later is read and dropped -- read, so its writes do
/// not block or fail on a full or closed pipe; dropped, so a long-lived
/// server holds nothing for an answer already sent. Before that, the buffer
/// keeps no more than [`MAX_CAPTURE_BYTES`]; the rest is read, counted and
/// dropped the same way.
fn drain_pipe<R: std::io::Read + Send + 'static>(
    mut pipe: R,
    closed: std::sync::mpsc::Sender<()>,
) -> std::sync::Arc<std::sync::Mutex<Option<Captured>>> {
    let buffer = std::sync::Arc::new(std::sync::Mutex::new(Some(Captured::default())));
    let sink = std::sync::Arc::clone(&buffer);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(kept) = sink.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                        kept.push(&chunk[..n]);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = closed.send(());
    });
    buffer
}

/// How often a running `oam_run` call looks for its script's exit and for a
/// cancellation.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(15);

/// Wait for `pipes` drained pipes to report their end of file on `closed`
/// (one message each, see [`drain_pipe`]), until `until` at the latest.
/// Returns whether `cancelled` turned true first; it is asked at least every
/// [`CANCEL_POLL`], so a cancellation is not held for as long as some process
/// keeps a pipe open.
fn wait_for_pipes(
    closed: &std::sync::mpsc::Receiver<()>,
    pipes: usize,
    until: std::time::Instant,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    let mut open = pipes;
    while open > 0 {
        if cancelled() {
            return true;
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        match closed.recv_timeout(left.min(CANCEL_POLL)) {
            Ok(()) => open -= 1,
            // A poll interval went by with time still on the clock.
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !left.is_zero() => {}
            // Out of time, or no drainer is left to report.
            Err(_) => break,
        }
    }
    false
}

/// Run `oam run --json <absolute file>` with a kill-on-deadline budget. The
/// file is made absolute so that a '-'-prefixed name can never read as a flag
/// (file '--help' used to return a success-shaped payload); a `--` terminator
/// would not do it, because `oam run` forwards what follows one to the script
/// as its arguments. Pipes are drained on threads so a chatty child can't
/// deadlock the wait loop.
///
/// `cancelled` is polled for the whole call, every [`CANCEL_POLL`]: while the
/// script runs (it is then killed) and while its pipes are waited for after
/// it has exited. When it turns true the call returns at once, with a payload
/// nobody is waiting for (the caller of a cancelled request sends no
/// response).
///
/// The budget bounds the whole call, not just the script: the answer comes
/// by the deadline plus [`PIPE_GRACE`] even when something other than the
/// script still holds its stdout or stderr -- a child the script started
/// with inherited stdio, say, which outlives a kill of the script. Waiting
/// for those pipes to close held the answer until that process exited.
///
/// Only the `oam run` process is killed, at the deadline or on cancellation;
/// processes the script started are not. A type-check daemon the run may start
/// is detached to outlive it by design, and the tool description tells the
/// agent that anything else the script started keeps running too.
///
/// An `Err` is a failure to run at all (no current exe, a failed spawn or
/// wait); the caller answers it as a tool result with isError: true.
fn run_subprocess(
    file: &str,
    timeout_ms: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, String> {
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    // Windows: clear inherit on OUR std handles (the agent's pipes) so they
    // can't leak through the run child into its detached type-check daemon
    // and hold the agent's pipe chain open (see oam_ts::daemon docs). stdin
    // is null: the agent's JSON-RPC stream is not the script's to read.
    oam_ts::daemon::unshare_std_handles();
    // Absolutize so a dash-prefixed filename ('--help') can never read as a
    // flag — `--` is taken by script-args forwarding since the argv work.
    let file = std::path::absolute(file).unwrap_or_else(|_| std::path::PathBuf::from(file));
    let mut child = std::process::Command::new(exe)
        .arg("run")
        .arg("--json")
        .arg(file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn oam run: {e}"))?;

    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    let stdout_buf = drain_pipe(
        child.stdout.take().expect("piped stdout"),
        closed_tx.clone(),
    );
    let stderr_buf = drain_pipe(child.stderr.take().expect("piped stderr"), closed_tx);

    // The answer to a cancelled call. It lets go of what was captured; the
    // drainers read on and drop until the pipes close.
    let cancelled_answer = || {
        for buffer in [&stdout_buf, &stderr_buf] {
            *buffer.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        tool_text(&json!({ "cancelled": true }).to_string(), true)
    };

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let status = loop {
        let polled = match child.try_wait() {
            Ok(polled) => polled,
            Err(e) => {
                // Not left running unreaped behind an error answer.
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait: {e}"));
            }
        };
        match polled {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                timed_out = true;
                break None;
            }
            None if cancelled() => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(cancelled_answer());
            }
            None => std::thread::sleep(CANCEL_POLL),
        }
    };

    // Both pipes normally close with the script. When they do not, wait
    // until the budget plus PIPE_GRACE (the script finished early) or
    // PIPE_GRACE past the kill (the budget ran out), then answer with what
    // arrived; the drainer threads end whenever the pipe's last holder exits.
    // A cancellation ends this wait as it ends the one above: the script is
    // gone, but whatever holds its pipes can keep the call here for the rest
    // of the budget.
    let wait_until = deadline.max(Instant::now()) + PIPE_GRACE;
    if wait_for_pipes(&closed_rx, 2, wait_until, cancelled) {
        return Ok(cancelled_answer());
    }
    let take = |buffer: &std::sync::Mutex<Option<Captured>>| {
        buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_default()
            .into_text()
    };
    let (stdout, stdout_truncated) = take(&stdout_buf);
    let (stderr, stderr_truncated) = take(&stderr_buf);
    let mut diagnostics: Vec<Value> = Vec::new();
    let mut stderr_raw: Vec<&str> = Vec::new();
    for line in stderr.lines() {
        match odif_line(line) {
            Some(diagnostic) => diagnostics.push(diagnostic),
            // Non-ODIF stderr (e.g. a panic, or what the script itself
            // wrote) must not vanish: agents need SOMETHING to explain a
            // non-zero exit with zero diagnostics.
            None if !line.trim().is_empty() => stderr_raw.push(line),
            None => {}
        }
    }
    let payload = json!({
        "exitCode": status.and_then(|s| s.code()),
        "timedOut": timed_out,
        "timeoutMs": timeout_ms,
        "stdout": stdout,
        "stdoutTruncated": stdout_truncated,
        "diagnostics": diagnostics,
        "stderrRaw": stderr_raw,
        "stderrTruncated": stderr_truncated,
    });
    Ok(tool_text(&payload.to_string(), timed_out))
}

/// A stderr line of `oam run --json` that is an ODIF diagnostic, as the JSON
/// it arrived as. The script's own stderr shares the stream, and whatever it
/// writes there that happens to be JSON -- `console.error(42)`, a logged
/// object -- is the script's output, not a diagnostic: only a line that reads
/// as the whole envelope counts.
fn odif_line(line: &str) -> Option<Value> {
    serde_json::from_str::<oam_diagnostics::Diagnostic>(line).ok()?;
    serde_json::from_str(line).ok()
}

fn tool_text(text: &str, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

/// The offline twin of https://oamjs.org/docs/errors: explanations for
/// ODIF codes that need no network. Every code oam itself emits (not the
/// OAM-TS pass-throughs of tsgo's own numbers) must have an entry here;
/// `every_emitted_code_has_an_explanation` enforces it over the Rust crates,
/// xtask and the JS layer under js/.
const KNOWN_CODES: &[(&str, &str)] = &[
    (
        "OAM-PARSE0001",
        "TypeScript/JavaScript parse error from the oxc parser. The source is syntactically invalid at the span; fix the syntax before anything else will work.",
    ),
    (
        "OAM-PARSE0002",
        "TypeScript transform error: the source parsed but could not be lowered to JavaScript (e.g. unsupported syntax combination).",
    ),
    (
        "OAM-MOD0001",
        "A relative import did not resolve to any file. The message lists every candidate path tried; create the file or fix the specifier.",
    ),
    (
        "OAM-MOD0002",
        "A bare package specifier did not resolve. Usually the package is not in any node_modules directory above the importing file: install it (`oam install` installs from an existing package-lock.json; `npm install` creates one). The same code covers a malformed package specifier and a package.json `imports` (#subpath) entry with no owning package.json, an invalid target, or a target file that does not exist; the message says which.",
    ),
    (
        "OAM-MOD0005",
        "Retired (no longer emitted): CommonJS entries execute through CJS interop since M2. If an old toolchain surfaced this code, upgrade oam and re-run.",
    ),
    (
        "OAM-MOD0006",
        "A builtin module specifier oam cannot provide. The message says which case applies: a Node builtin oam does not implement yet (docs/node-divergences.md lists what is missing), a `node:` name that is not a Node builtin at all, or an `oam:` module that does not exist (the message lists the available ones). A package of the same name in node_modules does not shadow a builtin, so installing one will not help.",
    ),
    (
        "OAM-MOD0007",
        "The package's exports map does not export this subpath (Node's ERR_PACKAGE_PATH_NOT_EXPORTED). Check the package's documented entry points.",
    ),
    (
        "OAM-MOD0008",
        "Warning: tsconfig.json `extends` names a package (e.g. @tsconfig/node20), which oam does not resolve yet. The declaring file's own compilerOptions still apply; only what it would have inherited (paths, jsx settings) is unavailable. Inline those options or extend a relative path.",
    ),
    (
        "OAM-MOD0009",
        "Warning: a tsconfig.json could not be used -- it is not valid JSONC, cannot be read, or its extends chain is deeper than 8 levels (a cycle). Its compilerOptions (paths, jsx settings) are ignored until it parses; `oam check` reports the exact syntax error. The same code also reports a compilerOptions.paths key or substitution with more than one '*' (TypeScript's TS5061/TS5062): there the tsconfig is still used, but that key never matches and only the first '*' of such a substitution is replaced.",
    ),
    (
        "OAM-MOD0003",
        "This module type is not executable: a .json file used as the ENTRY (import it from a script — JSON imports work, with or without `with { type: 'json' }`), an unsupported import-attribute type, or an unknown extension. .cts runs through CJS interop with TS strip; .cjs runs through CJS interop; .tsx/.jsx run through the JSX automatic runtime (v0.8.1+).",
    ),
    (
        "OAM-MOD0004",
        "Invalid module specifier shape: '.', '..', or backslashes. Use './name' or '../name' with forward slashes.",
    ),
    (
        "OAM-TEST0000",
        "oam test machine summary (counts per run). severity=info means all green; severity=error means at least one failure.",
    ),
    (
        "OAM-TEST0001",
        "A test failed. The message carries 'FAIL <full test name>: <assertion message>'; the span points at the test file. Run `oam test -t '<name>'` to re-run just that test.",
    ),
    (
        "OAM-TEST0003",
        "The test run itself crashed outside any test (a beforeAll threw at module scope, the runner deadlocked, or results failed to serialize). Fix the file-level error before reading individual results.",
    ),
    (
        "OAM-RT0001",
        "A runtime error with no more specific code. Most often an uncaught exception on a path that does not produce the Node-format report (that one is OAM-RT0005); also the engine's own failures and hard limits, such as module evaluation not returning a promise or a source or path too long to become a V8 string. Read the message: it may describe oam's state rather than a throw in your code.",
    ),
    (
        "OAM-RT0002",
        "The runtime could not read a file or start a subsystem (I/O error). Check the path and permissions in the message.",
    ),
    (
        "OAM-RT0003",
        "Top-level await never settled and no timers or pending IO remain: the awaited promise can never resolve (deadlock). Find the promise that is never resolved/rejected.",
    ),
    (
        "OAM-RT0004",
        "Two unrelated conditions share this code, so read the message. An unhandled promise rejection (Node's ERR_UNHANDLED_REJECTION): attach .catch() or await it in a try/catch. Or 'could not start inspector on <address>': the --inspect port is usually already bound; free it or pick another port.",
    ),
    (
        "OAM-RT0005",
        "Uncaught runtime exception, reported in Node's format: source frame, stack, then the error's own properties. The stack's first frame is the throw site.",
    ),
    // Not zero-padded, and not an ODIF diagnostic: the engine writes it as a
    // plain `error[OAM-RT-OOM]: ...` line from V8's near-heap-limit path,
    // where no diagnostic can be built any more. It is a code a reader meets
    // all the same, so it is explained; `explain_knows_the_banner_only_codes`
    // holds the entry, since the scan of zero-padded literals cannot see it.
    (
        "OAM-RT-OOM",
        "The JavaScript heap reached its cap and the process exited with code 134. Printed as a plain `error[OAM-RT-OOM]` line on stderr, not as an ODIF diagnostic (so it is not in a --json stream); the line names the cap in megabytes and where it came from (and, for a cap asked below 16 MB, that it was raised to oam's 16 MB minimum). Raise it with OAM_MAX_HEAP_MB (megabytes) or --max-old-space-size, or find what holds the memory: by default the cap is 8192 MB, or on Linux 75% of the container (cgroup) memory limit when that figure is at least 128 MB and under 8192 MB. The 8192 MB default is a deliberate divergence from node's 4096 MB, chosen for the memory-hungry build and code-generation workloads. The cap is per isolate, so a process running N workers can reach N times it: set OAM_MAX_HEAP_MB to a per-isolate figure when running many at once.",
    ),
    (
        "OAM-TS0000",
        "tsgo (the TypeScript 7 native compiler) is not installed or not on PATH. Install: npm i -g @typescript/native-preview, or set OAM_TSGO.",
    ),
    (
        "OAM-TS0003",
        "oam check found no tsconfig.json walking up from the target. Point it at a .ts file directly or add a tsconfig.json.",
    ),
    (
        "OAM-TS0004",
        "tsgo exited abnormally without producing diagnostics — its raw output is in the message. Usually a tsgo crash or bad flags, not a problem in your code.",
    ),
    (
        "OAM-TS0002",
        "oam could not launch tsgo, or launched something that is not tsgo: the message says what `--version` printed and what was expected (major version 7 or above, from @typescript/native-preview). A `tsc` on PATH under the name oam resolved is the usual cause. The same code covers a check that could not be set up at all (a bad check target path).",
    ),
    (
        "OAM-TS0005",
        "Warning: the concurrent type check did not finish before the program exited, so this run has no type results. By design `oam run` never blocks on the checker. The message says which case applies: a project with a tsconfig.json is warming its daemon and will be instant next run; a single file has no daemon (or the one-shot check was cancelled), so run `oam check <file>` for results. OAM_CHECK_WAIT_MS lengthens the wait.",
    ),
    (
        "OAM-TS0006",
        "tsgo ran past its timeout and its process tree was killed. The message carries the timeout and the command; set OAM_TSGO_TIMEOUT_MS higher for a genuinely large project.",
    ),
    (
        "OAM-TS0007",
        "The tsgo run was cancelled before it finished: the work it was doing is no longer wanted, typically because the run that asked for it ended. Not a problem in your code.",
    ),
    (
        "OAM-PKG0000",
        "Info: the summary of a successful `oam install --json` -- how many packages were installed and how long it took. Emitted even when nothing failed.",
    ),
    (
        "OAM-PKG0001",
        "The lockfile could not be read or parsed. If package-lock.json is missing, run `oam install` once to generate it (or `npm install`, which writes the same lockfileVersion 3). A file that is present but unreadable is a permissions or truncation problem: `oam install` rewrites it once the name problem is fixed.",
    ),
    (
        "OAM-PKG0002",
        "Unsupported lockfileVersion. oam reads lockfileVersion 3 only. npm 9 and later write it by default; npm 7 and 8 write version 2 unless asked, so on those run `npm install --lockfile-version 3`.",
    ),
    (
        "OAM-PKG0003",
        "The installer could not build its async runtime or its HTTP client. A local environment failure, not a problem with your dependency tree; the message carries the underlying error.",
    ),
    (
        "OAM-PKG0004",
        "One package failed to install: 'failed to install <key>: <cause>', where the cause is the download, the SRI integrity check, or extraction. The key is the package's lockfile path, so a dependency duplicated at two versions is unambiguous. Also refused under this code, without a download: a lockfile key that is not a node_modules path inside the project, a `resolved` value that is not an http(s) URL, and a required package that does not support this platform. With severity warning it is a package-level note that does not fail the install: an optional package that could not be installed, a download the lockfile gave no integrity hash for, tarball symlinks that were not created, or workspace links oam does not create.",
    ),
    (
        "OAM-PKG0005",
        "Warning: bin shims could not be created (the node_modules/.bin directory could not be made, a package directory could not be canonicalized, one shim could not be written, or a package's `bin` entry names nothing usable). The packages are installed, but the commands they provide are not on node_modules/.bin. Does not fail the install.",
    ),
    (
        "OAM-PKG0006",
        "Reserved for the frozen-lockfile contract. `oam install` is the `npm ci` equivalent: it installs exactly what the lockfile says. Without `--frozen-lockfile` it also RESOLVES AND WRITES the lockfile when it is missing or its root entry no longer matches package.json (npm's non-CI behaviour); WITH the flag a missing lockfile is OAM-PKG0019 and a stale one is OAM-PKG0020 and nothing is written.",
    ),
    (
        "OAM-PKG0007",
        "Warning: a package's lifecycle scripts were skipped. The message names the package, its version and the scripts; skipping dependency code is the default, not a failure. Allow one package persistently with `oam trust add <package>`, or for one invocation only with `oam install --allow-scripts=<package>`. The trust list is read from `OAM_TRUST_FILE` (an absolute path) in place of the default files when that is set. The same code covers the blanket skip when OAM_IGNORE_SCRIPTS is set, a package whose own name does not match the name and registry path the lockfile gives it (its scripts are skipped whatever the trust list holds), and a trust file that does not parse (it is treated as empty). With `--strict-scripts` or `OAM_STRICT_SCRIPTS=1` every case is an error instead of a warning and fails the install.",
    ),
    (
        "OAM-PKG0008",
        "Warning: `oam install --precompile` could not pre-transpile some files in a package. The message names the package and the first few failures. Nothing is broken: those files transpile on first use, as they would without --precompile.",
    ),
    (
        "OAM-PKG0009",
        "A lifecycle script you trusted ran and failed. The message names the package and the phase. The install is partial: the package is on disk but its build step did not complete.",
    ),
    (
        "OAM-PKG0010",
        "`oam remove` could not read package.json. The message carries the underlying error. Nothing was changed.",
    ),
    (
        "OAM-PKG0011",
        "`oam remove` or `oam update` could not read or parse package-lock.json. oam writes lockfileVersion 3 only; run `oam install` to generate one, or `npm install` on npm 9 or later for the same version. Nothing was changed.",
    ),
    (
        "OAM-PKG0012",
        "`oam remove` refused: the project holds a shape the removal transform does not model -- a workspace, a `file:` link dependency, a lockfile entry that is not a node_modules path, or a lockfile with no root entry. Also raised by `oam add` and `oam update` (and a resolving `oam install`) when package.json declares `workspaces`, which the resolver does not model. The message names the shape. Nothing was changed, because a workspace member and an orphan are indistinguishable to the reachability walk, and guessing would delete a member.",
    ),
    (
        "OAM-PKG0013",
        "Warning: `oam remove` or `oam update` was asked for a name that is not a dependency of the project. Nothing was removed or updated and nothing was written; npm reports the same and exits 0. A name that is only a transitive dependency also lands here -- removing it means dropping the edge from whichever package depends on it, and updating it means re-resolving the edge from whichever package depends on it, neither of which oam does by name yet.",
    ),
    (
        "OAM-PKG0014",
        "`oam add` was given an argument that names no package -- a bare URL, a path, or a spec with no name. Name the package it should be installed as, or use a spec that carries one. Nothing was changed.",
    ),
    (
        "OAM-PKG0015",
        "`oam add` was given a dependency spec oam cannot resolve yet: a git repository, a remote tarball, a `file:` path, an `npm:` alias, a `workspace:` spec, or a name that is not a valid package name. `oam add`, `oam update`, and a resolving `oam install` raise it for a top-level dependency too. The message names the kind. Registry versions, ranges and tags work. Nothing was changed.",
    ),
    (
        "OAM-PKG0016",
        "`oam add` could not build its HTTP client, could not start its async runtime, or was given a registry URL that is not an absolute http(s) URL. A relative registry URL would silently resolve against nothing, so it is refused rather than attempted. Nothing was changed.",
    ),
    (
        "OAM-PKG0017",
        "`oam add` found no version of a package that satisfies the requested range. The registry was read successfully, so the range is the problem: check that the version exists, or widen the range. Nothing was changed.",
    ),
    (
        "OAM-PKG0018",
        "`oam add` failed while resolving or placing the dependency tree -- a package was resolved but not placed, or the graph could not be expressed as a hoisted tree. The message names the package. Nothing was changed.",
    ),
    (
        "OAM-PKG0019",
        "A lockfile is required but missing: `oam install --frozen-lockfile` was given without one, or a non-frozen `oam install` reached the installer without having created it. Run `oam install` without `--frozen-lockfile` once to create the lockfile, then commit it.",
    ),
    (
        "OAM-PKG0020",
        "`oam install --frozen-lockfile` was given but the lockfile no longer matches package.json -- a dependency was added, removed, or its range changed. The message names the difference. This is the CI contract: a frozen install must fail rather than rewrite the lockfile. Run `oam install` without the flag, then commit the updated lockfile.",
    ),
    (
        "OAM-PKG0021",
        "`oam update` could not read package-lock.json. An update re-resolves from the lockfile it holds, so it has nothing to keep without one. Run `oam install` once to create a lockfile, then `oam update`. Nothing was changed.",
    ),
    (
        "OAM-PKG0022",
        "`oam update --version` (or `--version=<tag>`) was given. `oam update` updates the project's dependencies inside the ranges package.json declares and never edits package.json or moves the binary; the flag that updates the oam binary belongs to `oam self-update`, which `oam update` used to alias. Re-run it as `oam self-update --version <tag>`. Nothing was changed.",
    ),
    (
        "OAM-PKG0023",
        "Warning: the project's `.npmrc` sets a key oam does not honour -- a proxy, a client certificate, `strict-ssl`, or a username/password pair. The request goes out without it, so a registry that requires one of those answers 401/403 rather than being reached. Also raised when a user `.npmrc` sets `registry` or `@scope:registry` to a value that is not a usable registry URL: that entry is skipped (the request falls back to the default registry) and the warning names it. The honoured keys are `registry`, `@scope:registry`, `//host/:_authToken` and `//host/:_auth`.",
    ),
    (
        "OAM-PKG0024",
        "Warning: a transitive dependency's specifier is one oam cannot resolve yet -- a git repository, a remote tarball, a `file:` path, a workspace, or an `npm:` alias. The message names the package that asked for it and the spec. The dependency was left out of the lockfile; nothing else was skipped.",
    ),
    (
        "OAM-PKG0025",
        "The project's `.npmrc` has a value oam refuses: a `registry=` or `@scope:registry=` that is not an absolute http(s) URL, or a credential key (`_authToken` / `_auth`) with no `//host/` scope. Nothing was changed and no request was sent, because falling back to the public registry on a typo would send the request, and no credential, to the wrong host. A bad `registry=` in the USER `~/.npmrc` is only a warning (OAM-PKG0023).",
    ),
    (
        "OAM-NATIVE0001",
        "Thrown as an Error's `code` at require() time, not an ODIF diagnostic: native .node addons are disabled by default, because a Node-built addon can deadlock the OS loader inside oam. Set OAM_ENABLE_NATIVE_ADDONS=1 to opt in to oam's N-API support (alpha). Catchable, so `try { require(native) } catch { /* JS fallback */ }` keeps working.",
    ),
    (
        "OAM-NATIVE0002",
        "Thrown as an Error's `code` at require() time, not an ODIF diagnostic: this oam build has no N-API support at all (compiled without the `napi` cargo feature), so no environment variable can help. Rebuild with the default features.",
    ),
];

fn explain_code(code: &str) -> String {
    if let Some((_, explanation)) = KNOWN_CODES.iter().find(|(k, _)| *k == code) {
        return format!("{code}: {explanation}");
    }
    // Zero-padded OAM-TS codes are oam's OWN (OAM-TS0004 is "tsgo exited
    // abnormally", OAM-TS0005 the concurrent-check warning), not tsgo
    // pass-throughs. Without this guard the fallback below answered them as
    // TypeScript diagnostics and told the reader to search the TypeScript docs
    // for "TS0005", which does not exist -- confidently wrong, in a tool the
    // new errors page now points readers at. A miss on one of those falls
    // through to the family text, which at least says it does not know.
    if let Some(ts) = oam_diagnostics::typescript_passthrough(code) {
        return format!(
            "{code}: TypeScript diagnostic TS{ts}, passed through from tsgo with oam spans. \
             Search 'TS{ts}' in the TypeScript docs; the message text is the authoritative description."
        );
    }
    format!(
        "{code}: unknown code. Known families: OAM-PARSE* (parse/transform), OAM-MOD* (module resolution), OAM-RT* (runtime), OAM-TS* (type checking), OAM-TEST* (test runner), OAM-PKG* (installer), OAM-NATIVE* (native addon load errors). See https://oamjs.org/docs/errors for the full list."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, params: Value) -> String {
        json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string()
    }

    fn initialize_answer(params: Value) -> Value {
        let response = handle_line(&request("initialize", params)).expect("response");
        serde_json::from_str(&response).unwrap()
    }

    #[test]
    fn initialize_answers_a_supported_requested_version() {
        let v = initialize_answer(json!({"protocolVersion": "2025-06-18"}));
        assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(v["result"]["serverInfo"]["name"], "oam");
        assert!(v["result"]["capabilities"]["tools"].is_object());
        for version in SUPPORTED_PROTOCOL_VERSIONS {
            let v = initialize_answer(json!({ "protocolVersion": version }));
            assert_eq!(v["result"]["protocolVersion"], *version);
        }
    }

    #[test]
    fn initialize_counters_an_unsupported_version_with_latest() {
        for version in ["2026-07-28", "2099-01-01", "1999-01-01", "", "latest"] {
            let v = initialize_answer(json!({ "protocolVersion": version }));
            assert_eq!(
                v["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION,
                "asked for {version:?}"
            );
            assert!(v.get("error").is_none(), "asked for {version:?}: {v}");
        }
        // A non-string version is not a version we support either.
        let v = initialize_answer(json!({ "protocolVersion": 20251125 }));
        assert_eq!(v["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn initialize_without_version_gets_latest() {
        let v = initialize_answer(json!({}));
        assert_eq!(v["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION);
        let line = json!({ "jsonrpc": "2.0", "id": 7, "method": "initialize" }).to_string();
        let v: Value = serde_json::from_str(&handle_line(&line).expect("response")).unwrap();
        assert_eq!(v["id"], 7);
        assert_eq!(v["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn latest_is_the_newest_supported_version() {
        assert_eq!(SUPPORTED_PROTOCOL_VERSIONS[0], LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn server_discover_is_a_non_modern_error() {
        // A dual-era client probes with server/discover and falls back to
        // initialize on a legacy error; -32601 with the id echoed is that
        // signal. Pin it so it cannot drift into a modern code (-32020..-32022).
        let line = json!({
            "jsonrpc": "2.0",
            "id": "probe-1",
            "method": "server/discover",
            "params": {},
        })
        .to_string();
        let v: Value = serde_json::from_str(&handle_line(&line).expect("response")).unwrap();
        assert_eq!(v["id"], "probe-1");
        assert_eq!(v["error"]["code"], -32601);
        assert!(v.get("result").is_none());
    }

    #[test]
    fn tools_list_has_four_tools_with_schemas() {
        let response = handle_line(&request("tools/list", json!({}))).expect("response");
        let v: Value = serde_json::from_str(&response).unwrap();
        let tools = v["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        for tool in tools {
            assert!(tool["inputSchema"]["type"] == "object");
            assert!(tool["description"].as_str().unwrap().len() > 20);
        }
    }

    #[test]
    fn notifications_get_no_response() {
        let line = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
        assert!(handle_line(&line).is_none());
    }

    #[test]
    fn unknown_method_is_32601() {
        let response = handle_line(&request("bogus/method", json!({}))).expect("response");
        let v: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(v["error"]["code"], -32601);
    }

    #[test]
    fn malformed_json_is_32700() {
        let response = handle_line("{not json").expect("response");
        let v: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(v["error"]["code"], -32700);
    }

    fn answer(line: &str) -> Value {
        serde_json::from_str(&handle_line(line).expect("response")).unwrap()
    }

    #[test]
    fn a_batch_is_answered_with_its_members_responses_in_order() {
        let batch = json!([
            { "jsonrpc": "2.0", "id": 1, "method": "ping" },
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "id": "two", "method": "bogus/method" },
            7,
        ]);
        let v = answer(&batch.to_string());
        let responses = v.as_array().expect("a batch answers with an array");
        // The notification has no response; the scalar member is answered.
        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["id"], 1);
        assert!(responses[0]["result"].is_object());
        assert_eq!(responses[1]["id"], "two");
        assert_eq!(responses[1]["error"]["code"], -32601);
        assert_eq!(responses[2]["id"], Value::Null);
        assert_eq!(responses[2]["error"]["code"], -32600);
    }

    #[test]
    fn a_batch_of_notifications_gets_no_response_and_an_empty_one_is_invalid() {
        let line = json!([
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 9 } },
        ])
        .to_string();
        assert!(handle_line(&line).is_none());
        let v = answer("[]");
        assert_eq!(v["error"]["code"], -32600);
        assert_eq!(v["id"], Value::Null);
    }

    #[test]
    fn a_message_that_is_not_an_object_is_an_invalid_request() {
        for line in ["42", "true", "null", "\"ping\""] {
            let v = answer(line);
            assert_eq!(v["error"]["code"], -32600, "{line}");
            assert_eq!(v["id"], Value::Null, "{line}");
        }
    }

    #[test]
    fn the_reader_acts_on_a_cancellation_and_on_a_ping_during_a_call() {
        let cancel = |id: Value| {
            json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": { "requestId": id } })
            .to_string()
        };
        let ping = json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }).to_string();
        let mut flight = Flight::default();

        // Idle: a ping waits its turn like anything else, and a cancellation
        // is remembered for a request the loop has not reached.
        assert_eq!(intercept(&ping, &mut flight), Intercept::Forward);
        assert_eq!(
            intercept(&cancel(json!(3)), &mut flight),
            Intercept::Consumed
        );
        assert_eq!(flight.pending, vec![json!(3)]);
        assert!(!flight.cancelled);

        // A call is running: its cancellation is flagged, another id's is
        // remembered, and a ping is answered at once.
        flight.busy = true;
        flight.serving = Some(json!("run-1"));
        assert_eq!(
            intercept(&cancel(json!("run-1")), &mut flight),
            Intercept::Consumed
        );
        assert!(flight.cancelled);
        assert_eq!(flight.pending, vec![json!(3)]);
        match intercept(&ping, &mut flight) {
            Intercept::Answer(v) => {
                assert_eq!(v["id"], 5);
                assert!(v["result"].is_object());
            }
            other => panic!("{other:?}"),
        }

        // So is a ping read while an earlier message is still waiting for
        // the loop: it must not queue up behind a call that has not started.
        let mut waiting = Flight {
            queued: 1,
            ..Flight::default()
        };
        assert!(matches!(
            intercept(&ping, &mut waiting),
            Intercept::Answer(_)
        ));

        // Everything else goes to the dispatch loop, a tool call that only
        // mentions one of the two names included.
        let call = request(
            "tools/call",
            json!({ "name": "oam_explain", "arguments": { "code": "\"ping\"" } }),
        );
        assert_eq!(intercept(&call, &mut flight), Intercept::Forward);
        assert_eq!(
            intercept("{not json \"ping\"", &mut flight),
            Intercept::Forward
        );

        // The remembered list is bounded, oldest out first.
        for id in 0..(MAX_PENDING_CANCELS as u64 + 5) {
            intercept(&cancel(json!(1000 + id)), &mut flight);
        }
        assert_eq!(flight.pending.len(), MAX_PENDING_CANCELS);
        assert!(!flight.pending.contains(&json!(3)));
    }

    #[test]
    fn captured_output_is_capped_and_says_so() {
        let mut small = Captured::default();
        small.push(b"hello\n");
        assert_eq!(small.into_text(), ("hello\n".to_string(), false));

        let mut big = Captured::default();
        let chunk = [b'x'; 8192];
        let chunks = MAX_CAPTURE_BYTES / chunk.len() + 3;
        for _ in 0..chunks {
            big.push(&chunk);
        }
        assert_eq!(big.bytes.len(), MAX_CAPTURE_BYTES);
        let dropped = (chunks * chunk.len() - MAX_CAPTURE_BYTES) as u64;
        assert_eq!(big.dropped, dropped);
        let (text, truncated) = big.into_text();
        assert!(truncated);
        assert!(text.starts_with("xxxx"));
        assert!(
            text.ends_with(&format!("{dropped} more were dropped]\n")),
            "{}",
            &text[text.len() - 120..]
        );
    }

    #[test]
    fn only_an_odif_envelope_on_stderr_is_a_diagnostic() {
        let real = oam_diagnostics::Diagnostic::new(
            "OAM-MOD0001",
            oam_diagnostics::Severity::Error,
            oam_diagnostics::Origin::Resolve,
            "no such file",
        )
        .to_jsonl();
        let parsed = odif_line(&real).expect("an ODIF line");
        assert_eq!(parsed["code"], "OAM-MOD0001");
        assert_eq!(parsed["origin"], "resolve");
        // What a script can write to stderr that is JSON all the same.
        for line in [
            "42",
            "true",
            "null",
            "\"text\"",
            "[1,2]",
            "{}",
            r#"{"level":"error","msg":"boom"}"#,
            r#"{"code":"OAM-MOD0001","message":"looks like one"}"#,
            "not json at all",
            "",
        ] {
            assert!(odif_line(line).is_none(), "{line:?}");
        }
    }

    /// The codes oam prints outside ODIF, which the scan of zero-padded
    /// literals in `every_emitted_code_has_an_explanation` does not look
    /// for. The engine source is read so the entry cannot outlive the code.
    #[test]
    fn explain_knows_the_banner_only_codes() {
        let engine = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("oam_engine/src/lib.rs");
        let source = std::fs::read_to_string(&engine).unwrap();
        assert!(source.contains("error[OAM-RT-OOM]"), "{engine:?}");
        let text = explain_code("OAM-RT-OOM");
        assert!(!text.contains("unknown code"), "{text}");
        assert!(text.contains("OAM_MAX_HEAP_MB"), "{text}");
        // The default it states is the engine's: the fraction of a container
        // limit, and the band outside which the limit is not used at all.
        for (constant, said) in [
            ("const CGROUP_HEAP_FRACTION: u64 = 75;", "75% of"),
            (
                "const CGROUP_HEAP_FLOOR_MB: usize = 128;",
                "at least 128 MB",
            ),
            ("const DEFAULT_HEAP_MB: usize = 8192;", "under 8192 MB"),
            (
                "(CGROUP_HEAP_FLOOR_MB..DEFAULT_HEAP_MB).contains(&mb)",
                "the cap is 8192 MB, or on Linux",
            ),
        ] {
            assert!(source.contains(constant), "{engine:?} lost {constant:?}");
            assert!(text.contains(said), "{said:?} is not in: {text}");
        }
    }

    #[test]
    fn a_cancellation_ends_the_wait_for_pipes_that_something_still_holds() {
        use std::time::{Duration, Instant};
        let far = Duration::from_secs(60);

        // Both pipes closed: no wait, whatever the deadline.
        let (ended, closed) = std::sync::mpsc::channel();
        ended.send(()).unwrap();
        ended.send(()).unwrap();
        let started = Instant::now();
        assert!(!wait_for_pipes(&closed, 2, started + far, &|| false));
        assert!(started.elapsed() < far / 2);

        // One closed, one held open (`ended` is its drainer's sender, still
        // alive), no cancellation: the wait runs to its deadline.
        ended.send(()).unwrap();
        let started = Instant::now();
        let short = Duration::from_millis(60);
        assert!(!wait_for_pipes(&closed, 2, started + short, &|| false));
        assert!(started.elapsed() >= short);

        // Held open with the deadline far off: a cancellation ends the wait.
        let asked = std::cell::Cell::new(0u32);
        let cancelled = || {
            asked.set(asked.get() + 1);
            asked.get() > 3
        };
        let started = Instant::now();
        assert!(wait_for_pipes(&closed, 2, started + far, &cancelled));
        assert!(started.elapsed() < far / 2, "{:?}", started.elapsed());
        drop(ended);
    }

    #[test]
    fn explain_knows_odif_codes_and_ts_passthrough() {
        assert!(explain_code("OAM-MOD0002").contains("node_modules"));
        assert!(explain_code("OAM-TS2322").contains("TS2322"));
        assert!(explain_code("OAM-NOPE").contains("unknown code"));
        assert!(!explain_code("OAM-NOPE").contains("reserved"));
        let pkg0023 = explain_code("OAM-PKG0023");
        assert!(pkg0023.contains("registry"), "{pkg0023}");
        assert!(pkg0023.contains("not a usable registry URL"), "{pkg0023}");
        let pkg0024 = explain_code("OAM-PKG0024");
        assert!(pkg0024.contains("transitive"), "{pkg0024}");
        assert!(pkg0024.contains("left out of the lockfile"), "{pkg0024}");
        let pkg0025 = explain_code("OAM-PKG0025");
        assert!(pkg0025.contains(".npmrc"), "{pkg0025}");
        assert!(pkg0025.contains("no request was sent"), "{pkg0025}");
        let pkg0015 = explain_code("OAM-PKG0015");
        assert!(pkg0015.contains("`npm:` alias"), "{pkg0015}");
        for code in [
            "OAM-TS0002",
            "OAM-TS0005",
            "OAM-TS0006",
            "OAM-TS0007",
            "OAM-PKG0000",
            "OAM-PKG0009",
            "OAM-NATIVE0001",
        ] {
            assert!(
                !explain_code(code).contains("unknown code"),
                "{code}: {}",
                explain_code(code)
            );
        }
    }

    /// Whether `code` (`OAM-` + uppercase family + four digits) is one oam
    /// itself raises and so needs a KNOWN_CODES entry. Not counted: OAM-TS
    /// codes that do not start with 0, which are tsgo pass-throughs
    /// (OAM-TS2322), and the OAM-TEST9xxx fixture codes.
    fn is_own_code(code: &str) -> bool {
        let Some(tail) = code.strip_prefix("OAM-") else {
            return false;
        };
        let letters = tail.trim_end_matches(|c: char| c.is_ascii_digit());
        let digits = &tail[letters.len()..];
        if letters.is_empty()
            || !letters.chars().all(|c| c.is_ascii_uppercase())
            || digits.len() != 4
        {
            return false;
        }
        !(letters == "TS" && !digits.starts_with('0'))
            && !(letters == "TEST" && digits.starts_with('9'))
    }

    #[test]
    fn own_code_filter_counts_every_family_number() {
        assert!(is_own_code("OAM-PKG0004"));
        assert!(is_own_code("OAM-TS0006"));
        // The first code of a family numbered 1000 or up still needs an entry.
        assert!(is_own_code("OAM-RT1000"));
        assert!(!is_own_code("OAM-TS2322"));
        assert!(!is_own_code("OAM-TEST9001"));
        assert!(!is_own_code("OAM-PKG00041"));
        assert!(!is_own_code("OAM-pkg0004"));
    }

    /// Every code oam itself raises (see [`is_own_code`]) has its own entry
    /// in KNOWN_CODES, so an emitter cannot ship a code that `oam_explain`
    /// answers with "unknown code". Scanned: every `"OAM-..."` string literal
    /// in the Rust under crates/*/src, crates/*/build.rs and xtask/src, and
    /// every `OAM-...` token, in any quoting or comment, in the runtime's JS
    /// layer under js/.
    #[test]
    fn every_emitted_code_has_an_explanation() {
        fn walk(dir: &std::path::Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, ext, out);
                } else if path.extension().is_some_and(|e| e == ext) {
                    out.push(path);
                }
            }
        }
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap();
        let repo = crates.parent().unwrap();
        let mut rust = Vec::new();
        for krate in std::fs::read_dir(crates).unwrap().flatten() {
            if krate.file_name() == "oam_mcp" {
                continue;
            }
            let src = krate.path().join("src");
            if src.is_dir() {
                walk(&src, "rs", &mut rust);
            }
            let build = krate.path().join("build.rs");
            if build.is_file() {
                rust.push(build);
            }
        }
        let xtask = repo.join("xtask").join("src");
        if xtask.is_dir() {
            walk(&xtask, "rs", &mut rust);
        }
        assert!(!rust.is_empty(), "no sources found under {crates:?}");
        let mut js = Vec::new();
        walk(&repo.join("js"), "js", &mut js);
        assert!(!js.is_empty(), "no JS sources found under {repo:?}/js");

        let mut emitted = std::collections::BTreeSet::new();
        for file in &rust {
            let text = std::fs::read_to_string(file).unwrap();
            for (i, _) in text.match_indices("\"OAM-") {
                let rest = &text[i + 1..];
                let Some(end) = rest.find('"') else { continue };
                let code = &rest[..end];
                if is_own_code(code) {
                    emitted.insert(code.to_string());
                }
            }
        }
        let mut from_js = std::collections::BTreeSet::new();
        for file in &js {
            let text = std::fs::read_to_string(file).unwrap();
            for (i, _) in text.match_indices("OAM-") {
                let rest = &text[i..];
                let end = rest["OAM-".len()..]
                    .find(|c: char| !c.is_ascii_alphanumeric())
                    .map_or(rest.len(), |n| n + "OAM-".len());
                let code = &rest[..end];
                if is_own_code(code) {
                    from_js.insert(code.to_string());
                }
            }
        }
        assert!(
            emitted.contains("OAM-PKG0004"),
            "scanner found: {emitted:?}"
        );
        // js/mcp.js names OAM-RT0004: proof the JS scan reads the JS layer.
        assert!(
            from_js.contains("OAM-RT0004"),
            "JS scanner found: {from_js:?}"
        );
        emitted.extend(from_js);
        let missing: Vec<_> = emitted
            .iter()
            .filter(|c| !KNOWN_CODES.iter().any(|(k, _)| k == c))
            .collect();
        assert!(
            missing.is_empty(),
            "codes with no oam_explain entry: {missing:?}"
        );
    }

    #[test]
    fn explain_tool_roundtrips_through_dispatch() {
        let response = handle_line(&request(
            "tools/call",
            json!({"name": "oam_explain", "arguments": {"code": "OAM-RT0004"}}),
        ))
        .expect("response");
        let v: Value = serde_json::from_str(&response).unwrap();
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("ERR_UNHANDLED_REJECTION"));
        assert_eq!(v["result"]["isError"], false);
    }
}
