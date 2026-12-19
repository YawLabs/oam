//! Integration tests for the child-process op surface in `oam_core::child`
//! and the raw backends behind it. Three groups:
//!
//! - the async registry ops (`spawn_child`, `child_read_stdout`,
//!   `child_wait`, `child_kill`): the stdout busy-flag that serializes
//!   concurrent reads, the liveness guards that keep a kill-after-exit from
//!   masking the real exit code (or signaling a recycled pid), and output
//!   written before the exit still being readable after the wait;
//! - the raw registry (`child_unix` on unix, `child_extra` on Windows): kill
//!   before, during and after the wait, a close that cancels a blocked read,
//!   and reads after the reap;
//! - `spawn_sync`: input fed to a child that answers while it reads, the
//!   timeout, `maxBuffer` and `killSignal` paths, stdin closed when it ends
//!   the child, and the Windows argv0 forms.
//!
//! Most tests are per-platform. Every spawn goes through the functions under
//! test, with programs the platform itself ships (`sh` and the coreutils it
//! runs, `cat` on unix; `cmd`, `ping`, `findstr`, `more` on Windows), never
//! an external dependency like `node`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use oam_core::OpOutcome;
use oam_core::child::{
    ChildProcess, ChildRegistry, child_read_stdout, child_wait, spawn_child, stdio_pipe_all,
};

#[cfg(unix)]
use oam_core::child::child_kill;
#[cfg(unix)]
use oam_core::child_unix::{
    RawChildRegistry, StdioFd, raw_close_fd, raw_kill, raw_read, raw_wait, raw_write, spawn_extra,
};
// The Windows raw backend exposes the same surface through the shared alias.
#[cfg(windows)]
use oam_core::child_extra::{
    RawChildRegistry, StdioFd, raw_close_fd, raw_kill, raw_read, raw_wait, spawn_extra,
};

/// Spawn a child through `spawn_child` that BLOCKS draining stdin, and only
/// after stdin EOF writes `marker` to stdout and exits. Gating the output on
/// stdin is what makes T2 deterministic: until the test closes stdin, the
/// first read is parked holding the pipe with no data in flight. A child
/// that writes at spawn time (the previous shape) races the poller -- on a
/// fast-spawning host the first read takes, fills, and re-inserts the pipe
/// within microseconds, so `wait_until_stdout_taken` never observes the
/// taken state and times out (seen on the Linux builder; Windows only passed
/// because cmd.exe starts slowly). cfg-gated on the shell, not the whole
/// test: `cmd /c more` on Windows, `sh -c 'cat; printf'` on unix.
fn spawn_echoer(marker: &str) -> (tokio::process::Child, u32) {
    #[cfg(windows)]
    let (command, args) = (
        "cmd".to_string(),
        vec!["/c".to_string(), format!("more > nul & echo {marker}")],
    );
    #[cfg(not(windows))]
    let (command, args) = (
        "sh".to_string(),
        vec![
            "-c".to_string(),
            format!("cat >/dev/null; printf '%s' '{marker}'"),
        ],
    );
    spawn_child(
        command,
        args,
        None,
        None,
        false,
        stdio_pipe_all(),
        false,
        false,
        None,
        false,
    )
    .expect("spawn echoer")
}

/// Insert a spawned child into a fresh registry and return (registry, handle).
fn register(child: tokio::process::Child, pid: u32) -> (ChildRegistry, u64) {
    let reg: ChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let handle = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle, ChildProcess::new(child, pid));
    (reg, handle)
}

/// Poll the registry until the child's stdout pipe has been taken out by an
/// in-flight read (`stdout.is_none()`), i.e. the busy path is genuinely
/// engaged. Bounded so a regression fails fast instead of hanging.
fn wait_until_stdout_taken(reg: &ChildRegistry, handle: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let taken = {
            let guard = reg.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(&handle)
                .map(|cp| cp.stdout.is_none())
                .unwrap_or(false)
        };
        if taken {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "first read never took the stdout pipe out of the registry"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// T2: two concurrent `child_read_stdout` calls on one handle must serialize
/// over the busy flag -- the second waits for the in-flight read and then
/// sees either data or a real EOF, never a spurious early `Done` that loses
/// bytes while data is still in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_stdout_reads_serialize() {
    let marker = "oam_t2_marker";
    let (child, pid) = spawn_echoer(marker);
    let (reg, handle) = register(child, pid);

    // The echoer writes nothing until its stdin reaches EOF, so parking
    // stdin on a channel holds ALL stdout activity (data and EOF) until the
    // test decides. Dropping it releases the child: marker, then exit ->
    // EOF -> the second read resolves.
    let stdin = {
        let mut guard = reg.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get_mut(&handle)
            .and_then(|cp| cp.stdin.take())
            .expect("echoer spawned with piped stdin")
    };
    let (stdin_tx, stdin_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = stdin_rx.await;
        drop(stdin);
    });

    // First read on a task; wait until it has actually taken the pipe out of
    // the registry (busy=true) before firing the second, so the second is
    // guaranteed to hit the busy branch rather than winning the take itself.
    let reg1 = reg.clone();
    let first = tokio::spawn(async move { child_read_stdout(reg1, handle).await });
    wait_until_stdout_taken(&reg, handle);

    let reg2 = reg.clone();
    let second = tokio::spawn(async move { child_read_stdout(reg2, handle).await });

    // The first read is parked awaiting data (stdout open, and the child
    // writes nothing until stdin closes). Yield so any misbehaving second
    // read gets every chance to resolve early against the busy loop.
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(
        !second.is_finished(),
        "second read resolved while the first held the pipe and no data was available"
    );

    // Release the child: closing stdin (via the parked task) unblocks its
    // stdin drain, so it writes the marker and exits. The first read resolves
    // with the marker bytes; the second then takes the pipe and sees EOF.
    let _ = stdin_tx.send(());

    // Bounded like the sibling kill tests: a child that misbehaves after the
    // release (never writes, never EOFs) must fail the test, not hang it --
    // the 5s poller above only bounds the pre-release phase.
    let first_out = tokio::time::timeout(std::time::Duration::from_secs(10), first)
        .await
        .expect("first read must resolve once stdin closes")
        .expect("first read task panicked");
    let second_out = tokio::time::timeout(std::time::Duration::from_secs(10), second)
        .await
        .expect("second read must resolve once stdin closes")
        .expect("second read task panicked");

    // Collect bytes in arrival order: Bytes before Done.
    let mut collected: Vec<u8> = Vec::new();
    let mut saw_done = false;
    let mut bytes_after_done = false;
    for outcome in [first_out, second_out] {
        match outcome {
            OpOutcome::Bytes(b) => {
                if saw_done {
                    bytes_after_done = true;
                }
                collected.extend_from_slice(&b);
            }
            OpOutcome::Done => saw_done = true,
            other => panic!("unexpected read outcome: {other:?}"),
        }
    }

    let text = String::from_utf8_lossy(&collected);
    assert!(
        text.contains(marker),
        "full child output not accounted for across the two reads: {text:?}"
    );
    assert!(
        !bytes_after_done,
        "a read returned Bytes after another had already reported Done (EOF)"
    );
    assert!(saw_done, "neither read observed EOF after the child exited");

    // Reap the child so the test leaves no zombie/orphan behind (bounded for
    // the same reason as the reads above).
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), child_wait(reg, handle))
        .await
        .expect("child must be reapable after EOF");
}

/// T3 (unix): a kill recorded for a child that has already exited must not
/// overwrite the real exit report: `child_wait` reports
/// `{code:0, signal:null}` whether its select resolves on the exit or on the
/// kill.
///
/// The kill is recorded BEFORE `child_wait` is first polled, so its permit is
/// waiting when the wait starts and the kill arm -- `deliver_kill` and its
/// try_wait guard (child.rs) -- is reachable; a kill issued after a parked
/// `child_wait` has resolved on the exit finds no registry entry and reaches
/// nothing. Both arms are ready at that first poll and `select!` picks
/// between them at random, so the scenario runs several times: every run must
/// give the same report whichever arm it took. What the guard itself prevents
/// (a signal sent to a pid that is no longer the child's) is not observable
/// from here: an exited child nobody has waited for is a zombie, and the
/// kernel discards a signal sent to one.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kill_recorded_after_the_exit_reports_the_real_exit() {
    for round in 0..16 {
        // Exits immediately with code 0.
        let (child, pid) = spawn_child(
            "sh".to_string(),
            vec!["-c".to_string(), "exit 0".to_string()],
            None,
            None,
            false,
            stdio_pipe_all(),
            false,
            false,
            None,
            false,
        )
        .expect("spawn immediate-exit child");
        let (reg, handle) = register(child, pid);

        // The child is the only holder of its stdout's write end, so EOF
        // there is the observable that it is exiting: no sleep stands in for
        // it. It writes nothing, so every outcome before Done is a failure.
        let eof = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            child_read_stdout(reg.clone(), handle),
        )
        .await
        .expect("an exiting child closes its stdout");
        assert!(
            matches!(eof, OpOutcome::Done),
            "round {round}: expected EOF from a child that writes nothing, got {eof:?}"
        );

        // Record the kill first, then start the wait: the permit is there at
        // the wait's first poll.
        child_kill(&reg, handle, Some("SIGTERM".to_string()));
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(10), child_wait(reg, handle))
                .await
                .expect("an exited child is reaped at once");
        let OpOutcome::Json(json) = outcome else {
            panic!("round {round}: expected Json exit report, got {outcome:?}");
        };
        let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
        assert_eq!(
            report,
            serde_json::json!({ "code": 0, "signal": null }),
            "round {round}: a kill after the exit must still report the real exit, not a signal"
        );
    }
}

/// T4 (unix): a kill that lands after the child already exited must not
/// disturb the real exit report. The child is a zombie here (nobody has
/// waited yet), and kill(2) accepts a zombie pid while discarding the signal
/// -- so the invariant under test is raw_wait's reporting: the real
/// ExitStatus, not the requested kill, is the source of truth.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_kill_after_exit_reports_real_exit() {
    // stdout is a pipe only so the test can see the exit: the child is the
    // one holder of its write end and writes nothing.
    let raw = spawn_extra(
        "sh",
        &["-c".to_string(), "exit 0".to_string()],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra immediate-exit child");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    // Nobody has waited yet, so the child is unreaped and raw_kill WILL issue
    // the kill(2). Wait for the exit first -- EOF on its stdout, not a sleep
    // that a loaded host outlasts: the kernel then discards the signal, and
    // the report below must still be the real exit, not a phantom signal
    // death.
    assert!(
        read_to_eof(&reg, id, 1).await.is_empty(),
        "the child writes nothing before it exits"
    );
    raw_kill(&reg, id, Some("SIGTERM".to_string()));

    let outcome = raw_wait(reg, id).await;
    let OpOutcome::Json(json) = outcome else {
        panic!("expected Json exit report, got {outcome:?}");
    };
    let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
    assert_eq!(
        report,
        serde_json::json!({ "code": 0, "signal": null }),
        "an already-exited raw child must report its real exit, not the kill signal"
    );
}

/// T5 (unix): a kill issued while `raw_wait` is already in flight must be
/// delivered. This is the shape every real caller has: the JS side starts the
/// wait op the moment the child spawns, so raw_wait has take()n the `Child`
/// handle long before any kill() can arrive. Liveness must therefore come
/// from the registry's `reaped` flag, not from handle presence -- gating on
/// the handle made every live extra-fd kill a silent no-op (conformance case
/// 68's sigterm leg: the child outlived an 8s window untouched).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_kill_during_wait_delivers_signal() {
    let raw = spawn_extra(
        "sh",
        &["-c".to_string(), "sleep 30".to_string()],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::Ignore, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra sleeper child");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    // Start the wait FIRST and give it time to take() the Child, putting the
    // registry in the state every live kill actually sees.
    let wait = tokio::spawn(raw_wait(reg.clone(), id));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    raw_kill(&reg, id, Some("SIGTERM".to_string()));

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("kill must unblock raw_wait (a no-op kill leaves the sleeper running 30s)")
        .expect("wait task join");
    let OpOutcome::Json(json) = outcome else {
        panic!("expected Json exit report, got {outcome:?}");
    };
    let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
    assert_eq!(
        report,
        serde_json::json!({ "code": null, "signal": "SIGTERM" }),
        "a kill during an in-flight wait must terminate the child and report the signal"
    );
}

/// Windows raw backend: a read blocked in ReadFile on a pipe the child never
/// writes to is ended by a close of that end (a stream's `destroy()`), as
/// EOF, instead of holding a pool thread for the child's whole life.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_close_fd_cancels_a_blocked_read_win() {
    // cmd's stdout is the pipe; ping writes to NUL, so nothing ever arrives.
    let raw = spawn_extra(
        "cmd",
        &["/c".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra quiet sleeper");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    let read = tokio::spawn(raw_read(reg.clone(), id, 1));
    // Long enough for the read to be parked in ReadFile on the pool. A close
    // that lands earlier is covered as well: the read then sees `closing`.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !read.is_finished(),
        "nothing was written, so the read must still be blocked"
    );
    raw_close_fd(&reg, id, 1);

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), read)
        .await
        .expect("the close must cancel the blocked read (ping would hold it 30 s)")
        .expect("read task join");
    assert!(
        matches!(outcome, OpOutcome::Done),
        "a cancelled read is EOF, got {outcome:?}"
    );

    raw_kill(&reg, id, Some("SIGTERM".to_string()));
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), raw_wait(reg, id)).await;
}

/// Windows raw backend: what a child wrote before it exited is still read
/// after its exit has been collected. raw_wait used to drop the whole entry,
/// read ends included, so a read issued after it reported EOF with the
/// child's output still sitting in the pipe.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_read_after_wait_still_drains_the_pipe_win() {
    let raw = spawn_extra(
        "cmd",
        &["/c".to_string(), "echo drained".to_string()],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra echo");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    let exit = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        raw_wait(reg.clone(), id),
    )
    .await
    .expect("cmd /c echo exits");
    assert!(
        matches!(exit, OpOutcome::Json(_)),
        "exit report, got {exit:?}"
    );

    let mut got = Vec::new();
    loop {
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            raw_read(reg.clone(), id, 1),
        )
        .await
        .expect("the read reaches EOF: the child is gone")
        {
            OpOutcome::Bytes(b) => got.extend_from_slice(&b),
            OpOutcome::Done => break,
            other => panic!("unexpected read outcome {other:?}"),
        }
    }
    assert_eq!(String::from_utf8_lossy(&got), "drained\r\n");
    assert!(
        reg.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "the entry goes with its last read end"
    );
}

/// T6 (windows): T5's shape on the Windows raw backend. child_win avoids the
/// Unix bug by construction -- raw_wait only COPIES the process handle, so
/// raw_kill still sees it during an in-flight wait -- but nothing executed
/// that claim: conformance case 68 prints constants on win32 and T4/T5 are
/// cfg(unix). This is the browser force-kill path on the primary dev platform.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_kill_during_wait_delivers_signal_win() {
    // `ping -n 30` is the stdin-independent Windows sleeper: `timeout /t`
    // dies on redirected stdin and `pause` exits instantly on an EOF stdin.
    let raw = spawn_extra(
        "ping",
        &["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::Ignore, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra ping sleeper");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    let wait = tokio::spawn(raw_wait(reg.clone(), id));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    raw_kill(&reg, id, Some("SIGTERM".to_string()));

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("kill must unblock raw_wait (a no-op kill leaves ping running 30s)")
        .expect("wait task join");
    let OpOutcome::Json(json) = outcome else {
        panic!("expected Json exit report, got {outcome:?}");
    };
    let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
    assert_eq!(
        report,
        serde_json::json!({ "code": null, "signal": "SIGTERM" }),
        "a kill during an in-flight wait must terminate the child and report the signal"
    );
}

/// T7 (unix): a kill that lands BEFORE raw_wait's first poll -- the Child
/// handle still present, the child alive. T4 covers handle-present + already
/// exited and T5 covers handle-taken + alive; this is the remaining state,
/// where reintroducing any handle-presence probing would regress unseen (the
/// pre-wait window exists whenever a kill races the wait op's first poll).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_kill_before_wait_delivers_signal() {
    let raw = spawn_extra(
        "sh",
        &["-c".to_string(), "sleep 30".to_string()],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::Ignore, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra sleeper child");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    // Kill first -- no wait in flight, so the entry still holds the Child.
    raw_kill(&reg, id, Some("SIGTERM".to_string()));

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), raw_wait(reg, id))
        .await
        .expect("wait must observe the pre-wait kill, not the 30s sleep");
    let OpOutcome::Json(json) = outcome else {
        panic!("expected Json exit report, got {outcome:?}");
    };
    let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
    assert_eq!(
        report,
        serde_json::json!({ "code": null, "signal": "SIGTERM" }),
        "a pre-wait kill must be delivered and reported from the real ExitStatus"
    );
}

/// T8 (unix): a child that TRAPS the kill signal and exits 0 reports
/// {code:0, signal:null} -- WIFSIGNALED is the source of truth, never the
/// requested kill. Conformance case 68 pins this end-to-end, but only under
/// the node-oracle harness; this keeps the phantom-signal regression visible
/// in the plain `cargo test` loop.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_kill_trapped_signal_reports_clean_exit() {
    // `sleep 30 & wait` (not a foreground sleep): sh runs traps only between
    // foreground commands, while the `wait` builtin is interrupted by the
    // signal immediately. The `printf` after the trap is the test's cue that
    // the trap is installed; the sleeper's stdout goes to /dev/null so only
    // sh holds the pipe.
    let raw = spawn_extra(
        "sh",
        &[
            "-c".to_string(),
            "trap 'exit 0' USR1; printf ready; sleep 30 >/dev/null & wait $!".to_string(),
        ],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra trapping child");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    let wait = tokio::spawn(raw_wait(reg.clone(), id));
    // A signal landing before sh installed the trap would kill it (USR1
    // default-terminates), so wait for the child's own word that it has: the
    // first bytes of `ready`, written after the `trap` builtin ran.
    let cue = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        raw_read(reg.clone(), id, 1),
    )
    .await
    .expect("the child reports that its trap is installed");
    assert!(
        matches!(&cue, OpOutcome::Bytes(b) if b.as_slice().starts_with(b"r")),
        "expected the child's ready cue, got {cue:?}"
    );
    raw_kill(&reg, id, Some("SIGUSR1".to_string()));

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("trap handler must run and exit the child")
        .expect("wait task join");
    let OpOutcome::Json(json) = outcome else {
        panic!("expected Json exit report, got {outcome:?}");
    };
    let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
    assert_eq!(
        report,
        serde_json::json!({ "code": 0, "signal": null }),
        "a trapped-and-survived kill must not be misreported as a signal death"
    );
}

/// Read fd `fd` of child `id` to EOF, each read bounded so a regression hangs
/// the test only for the bound.
#[cfg(unix)]
async fn read_to_eof(reg: &RawChildRegistry, id: u64, fd: u32) -> Vec<u8> {
    let mut got = Vec::new();
    loop {
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            raw_read(reg.clone(), id, fd),
        )
        .await
        .expect("the read reaches EOF: the child is gone")
        {
            OpOutcome::Bytes(b) => got.extend_from_slice(&b),
            OpOutcome::Done => return got,
            other => panic!("unexpected read outcome {other:?}"),
        }
    }
}

/// Unix raw backend (#456): what a child wrote before it exited is still read
/// after its exit has been collected. raw_wait dropped the whole entry, read
/// ends included, so a read issued after it reported EOF with the child's
/// output still in the pipe. This order (wait, then read) is the losing one
/// every time, not only under load.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_read_after_wait_still_drains_the_pipe() {
    let raw = spawn_extra(
        "sh",
        &["-c".to_string(), "printf drained".to_string()],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra printf");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    let exit = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        raw_wait(reg.clone(), id),
    )
    .await
    .expect("printf exits");
    assert!(
        matches!(exit, OpOutcome::Json(_)),
        "exit report, got {exit:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&read_to_eof(&reg, id, 1).await),
        "drained"
    );
    assert!(
        reg.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "the entry goes with its last read end"
    );
}

/// Case 63's shape (#456): the child writes, waits on stdin, writes again and
/// exits. The parent's first read is done (its end back in the registry) when
/// the child is reaped, which is the window the issue saw under load; the
/// tail must still be read. Ordered by the child's own stdin, so it does not
/// depend on timing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tail_written_after_the_first_read_survives_the_reap() {
    let raw = spawn_extra(
        "sh",
        &[
            "-c".to_string(),
            "printf A; cat >/dev/null; printf B".to_string(),
        ],
        None,
        None,
        &[StdioFd::ChildRead, StdioFd::ChildWrite, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra two-part writer");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);

    let first = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        raw_read(reg.clone(), id, 1),
    )
    .await
    .expect("the child writes A at once");
    assert!(
        matches!(&first, OpOutcome::Bytes(b) if b.as_slice() == b"A"),
        "first read, got {first:?}"
    );
    // A stdin write is fine before the close; the child discards it.
    assert!(matches!(
        raw_write(reg.clone(), id, 0, b"in".to_vec()).await,
        OpOutcome::Done
    ));
    raw_close_fd(&reg, id, 0);
    let exit = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        raw_wait(reg.clone(), id),
    )
    .await
    .expect("the child exits once stdin closes");
    assert!(
        matches!(exit, OpOutcome::Json(_)),
        "exit report, got {exit:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&read_to_eof(&reg, id, 1).await),
        "B"
    );
    assert!(reg.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
}

/// A read end the caller closes after the reap (a destroyed stream) takes the
/// entry with it, so a reaped child whose output nobody reads does not stay in
/// the registry.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_last_read_end_after_the_reap_drops_the_entry() {
    let raw = spawn_extra(
        "sh",
        &["-c".to_string(), "printf unread".to_string()],
        None,
        None,
        &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::ChildWrite],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra printf");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let id = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, raw);
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        raw_wait(reg.clone(), id),
    )
    .await
    .expect("printf exits");
    assert!(
        !reg.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "two read ends are still open"
    );
    raw_close_fd(&reg, id, 1);
    assert!(!reg.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    raw_close_fd(&reg, id, 2);
    assert!(
        reg.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "the entry goes with its last end"
    );
}

/// `spawn_sync` with every slot piped and nothing else set.
fn run_sync(
    command: &str,
    args: &[&str],
    input: Option<&[u8]>,
    timeout_ms: u64,
    max_buffer: usize,
) -> oam_core::child::SpawnSyncResult {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    oam_core::child::spawn_sync(
        command,
        &args,
        None,
        None,
        input,
        false,
        timeout_ms,
        max_buffer,
        None,
        stdio_pipe_all(),
        false,
        false,
        None,
        false,
    )
}

/// The error code on a sync result, if any.
fn sync_error(result: &oam_core::child::SpawnSyncResult) -> Option<&str> {
    result.error.as_ref().map(|e| e.code.as_str())
}

/// A sync child a signal ended reports the signal by name and a null status,
/// as node does -- not `{status: null, signal: null}`.
#[cfg(unix)]
#[test]
fn spawn_sync_reports_the_signal_that_ended_the_child() {
    let result = run_sync("sh", &["-c", "kill -KILL $$"], None, 0, 1 << 20);
    assert_eq!(sync_error(&result), None);
    assert_eq!(result.status, None);
    assert_eq!(result.signal.as_deref(), Some("SIGKILL"));
}

/// `input` larger than the pipe buffers reaches a child that writes while it
/// reads. The input used to be written in full before anything drained the
/// child's output, so both sides blocked for good.
#[test]
fn spawn_sync_feeds_input_to_a_child_that_answers_while_it_reads() {
    let line = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd\r\n";
    let input: Vec<u8> = line.iter().copied().cycle().take(1 << 20).collect();
    #[cfg(unix)]
    let (command, args): (&str, Vec<&str>) = ("cat", vec![]);
    // findstr with a pattern every line matches is Windows' line echo.
    #[cfg(windows)]
    let (command, args): (&str, Vec<&str>) = ("findstr", vec!["^"]);
    let result = run_sync(command, &args, Some(&input), 0, 16 << 20);
    assert_eq!(sync_error(&result), None);
    assert_eq!(result.status, Some(0));
    #[cfg(unix)]
    assert!(result.stdout == input, "cat returns its input unchanged");
    #[cfg(windows)]
    assert!(!result.stdout.is_empty(), "the echo came back");
}

/// A timeout ends the wait even when another process still holds the child's
/// output pipe. The drains used to be joined after the kill, so the call
/// returned only when that process exited too.
#[test]
fn spawn_sync_timeout_does_not_wait_for_a_grandchild_holding_the_pipe() {
    #[cfg(unix)]
    let (command, args) = ("sh", ["-c", "sleep 8; echo late"]);
    // ping's stdout goes to NUL, but it inherits cmd's stderr pipe.
    #[cfg(windows)]
    let (command, args) = ("cmd", ["/c", "ping -n 8 127.0.0.1 >nul"]);
    let started = std::time::Instant::now();
    let result = run_sync(command, &args, None, 300, 1 << 20);
    let took = started.elapsed();
    assert_eq!(sync_error(&result), Some("ETIMEDOUT"));
    assert_eq!(result.status, None);
    assert_eq!(result.signal.as_deref(), Some("SIGTERM"));
    assert!(
        took < std::time::Duration::from_secs(5),
        "the timeout must not wait out the grandchild (took {took:?})"
    );
}

/// Output past `max_buffer` ends the child and reports ENOBUFS while it is
/// still running. The limit used to be compared only after the child exited,
/// so a child that never stops writing was never stopped. The timeout only
/// bounds a regression; the limit is crossed at once.
#[test]
fn spawn_sync_ends_a_child_that_overflows_max_buffer() {
    #[cfg(unix)]
    let (command, args) = ("sh", ["-c", "while :; do echo yyyyyyyyyyyyyyyy; done"]);
    #[cfg(windows)]
    let (command, args) = ("ping", ["-t", "127.0.0.1"]);
    let result = run_sync(command, &args, None, 60_000, 16);
    assert_eq!(sync_error(&result), Some("ENOBUFS"));
    assert_eq!(result.status, None);
    assert_eq!(result.signal.as_deref(), Some("SIGTERM"));
    assert!(result.stdout.len() <= 16, "the kept output is capped");
}

/// `sh -c script` through `spawn_sync` with a `killSignal`, as
/// `(error code, status, signal, stdout)`. The call runs on its own thread so
/// that a child this crate fails to end fails the test instead of hanging the
/// whole run.
#[cfg(unix)]
fn sync_sh_ended(
    script: &'static str,
    timeout_ms: u64,
    max_buffer: usize,
    kill_signal: Option<&'static str>,
) -> (Option<String>, Option<i64>, Option<String>, Vec<u8>) {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = oam_core::child::spawn_sync(
            "sh",
            &["-c".to_string(), script.to_string()],
            None,
            None,
            None,
            false,
            timeout_ms,
            max_buffer,
            kill_signal,
            stdio_pipe_all(),
            false,
            false,
            None,
            false,
        );
        let _ = done.send((
            result.error.map(|e| e.code),
            result.status,
            result.signal,
            result.stdout,
        ));
    });
    result
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("spawn_sync never returned for `{script}`"))
}

/// A child that survives the kill signal and keeps writing is not waited on
/// for ever: the read ends close once the signal has been sent, as node's do,
/// so the writer meets a closed pipe. Its output used to stay unread behind
/// open read ends, and the child blocked in write(2) with `spawn_sync`
/// blocked on the child.
///
/// Every expectation is node v22.23.2's for the same call (Linux, three runs,
/// all alike). The shell ignores SIGTERM and so does the `yes` it runs (an
/// ignored signal is inherited); `yes` dies of SIGPIPE and the shell goes on
/// to its `exit 3`. In the loop the shell is the writer itself and SIGPIPE is
/// what ends it.
///
/// Every case needs the trap in place before the signal arrives: a SIGTERM
/// that beats it kills the shell outright (signal SIGTERM). The overflow case
/// is ordered by construction -- nothing is written until the trap is set, so
/// the limit cannot be crossed before it. The timeout cases cannot be ordered
/// that way: the timer runs from the spawn, whatever the child is doing. Their
/// timeout is therefore `SH_TRAP_MARGIN_MS`, far past the few milliseconds sh
/// takes to reach its first command, rather than the 200 ms they used, which
/// a loaded box could outrun. At that length the loops still write far less
/// than the 64 MiB `max_buffer` (a few MB/s of `echo y`), so the timeout is
/// what ends them.
#[cfg(unix)]
#[test]
fn spawn_sync_closes_its_pipes_on_a_child_that_ignores_the_kill() {
    let (error, status, signal, stdout) =
        sync_sh_ended("trap \"\" TERM; yes; exit 3", 0, 1024, None);
    assert_eq!(error.as_deref(), Some("ENOBUFS"));
    assert_eq!((status, signal.as_deref()), (Some(3), None));
    assert!(stdout.len() <= 1024, "the kept output is capped");

    let (error, status, signal, _) = sync_sh_ended(
        "trap \"\" TERM; while :; do echo y; done",
        SH_TRAP_MARGIN_MS,
        64 << 20,
        None,
    );
    assert_eq!(error.as_deref(), Some("ETIMEDOUT"));
    assert_eq!((status, signal.as_deref()), (None, Some("SIGPIPE")));

    // A writer the shell waits on, on stderr: the subshell inherits the
    // ignored SIGTERM, dies of SIGPIPE, and the shell goes on to its exit.
    let (error, status, signal, _) = sync_sh_ended(
        "trap \"\" TERM; (while :; do echo y; done) 1>&2; exit 3",
        SH_TRAP_MARGIN_MS,
        64 << 20,
        None,
    );
    assert_eq!(error.as_deref(), Some("ETIMEDOUT"));
    assert_eq!((status, signal.as_deref()), (Some(3), None));
}

/// The timeout `spawn_sync`'s trap tests give a shell whose first command
/// installs a trap. The timer runs from the spawn, so nothing orders the trap
/// before the signal; this margin makes a signal that beats it (and kills the
/// shell outright, reporting SIGTERM) need a sh startup hundreds of times its
/// usual few milliseconds. The cost is the margin's wall time per case.
#[cfg(unix)]
const SH_TRAP_MARGIN_MS: u64 = 2_000;

/// What a trapping child reports, again as node v22.23.2 measures it. A
/// handler that only exits reports its code. One that prints first writes
/// into a pipe node has already closed: it dies of SIGPIPE, and nothing it
/// printed is in the result. (The shell runs the trap when the foreground
/// `sleep` returns, seconds after the timeout closed the pipes, so the
/// print-or-close order is not a race.)
///
/// Both are timeout cases, so the trap is ordered before the signal only by
/// the margin (`SH_TRAP_MARGIN_MS`); the sleep outlasts the margin by two
/// seconds, as it outlasted the old 200 ms timeout by 800 ms.
#[cfg(unix)]
#[test]
fn spawn_sync_reports_how_a_trapping_child_went() {
    let (error, status, signal, _) = sync_sh_ended(
        "trap \"exit 7\" TERM; while :; do sleep 0.05; done",
        SH_TRAP_MARGIN_MS,
        1 << 20,
        None,
    );
    assert_eq!(error.as_deref(), Some("ETIMEDOUT"));
    assert_eq!((status, signal.as_deref()), (Some(7), None));

    let (error, status, signal, stdout) = sync_sh_ended(
        "trap \"echo trapped; exit 7\" TERM; sleep 4",
        SH_TRAP_MARGIN_MS,
        1 << 20,
        None,
    );
    assert_eq!(error.as_deref(), Some("ETIMEDOUT"));
    assert_eq!((status, signal.as_deref()), (None, Some("SIGPIPE")));
    assert!(stdout.is_empty(), "the handler's output is not read");
}

/// `killSignal` is what a `maxBuffer` overflow sends too, not only a timeout:
/// a child with the default disposition dies of it, one that traps it exits
/// by its own code (after `yes` has met the closed pipe). Node v22.23.2's
/// results for the same calls.
#[cfg(unix)]
#[test]
fn spawn_sync_overflow_sends_the_kill_signal_asked_for() {
    let (error, status, signal, _) = sync_sh_ended("yes; exit 3", 0, 1024, Some("SIGUSR1"));
    assert_eq!(error.as_deref(), Some("ENOBUFS"));
    assert_eq!((status, signal.as_deref()), (None, Some("SIGUSR1")));

    let (error, status, signal, _) = sync_sh_ended(
        "trap \"exit 9\" USR1; yes; exit 3",
        0,
        1024,
        Some("SIGUSR1"),
    );
    assert_eq!(error.as_deref(), Some("ENOBUFS"));
    assert_eq!((status, signal.as_deref()), (Some(9), None));
}

/// Smoke test: what the child wrote before the timeout is in the result, as
/// node's sync spawn has it (node reads as the bytes arrive), and the child is
/// ended by the timeout (`exec`, so the signal reaches the sleeper itself).
///
/// This does NOT pin the fix for bytes that reach the pipe in the same drain
/// wake-up as the cancel: the drain reads the marker milliseconds after it is
/// written, a second before the cancel, so it passed on the code that dropped
/// such bytes too. A child cannot be made to land bytes deterministically
/// between the drain's last read and the cancel -- its writes race the drain
/// thread, and a TERM handler's output races the read-end release (and node
/// itself drops that output: `spawn_sync_reports_how_a_trapping_child_went`).
/// The deterministic tests are the unit tests in `child.rs`
/// (`sync_drain_cancel_tests`): `bytes_already_in_the_pipe_when_the_cancel_is_seen_are_kept`
/// for the final pass, and `the_stop_waits_for_the_final_pass_before_the_sink_is_taken`
/// for the wait before the result is taken.
#[cfg(unix)]
#[test]
fn spawn_sync_timeout_result_keeps_earlier_output_smoke() {
    let (error, status, signal, stdout) =
        sync_sh_ended("printf marker; exec sleep 30", 1000, 1 << 20, None);
    assert_eq!(error.as_deref(), Some("ETIMEDOUT"));
    assert_eq!((status, signal.as_deref()), (None, Some("SIGTERM")));
    assert!(
        String::from_utf8_lossy(&stdout).contains("marker"),
        "the marker written before the timeout is kept: {:?}",
        String::from_utf8_lossy(&stdout)
    );
}

/// A child that exited by itself while a grandchild still holds its stdout
/// and stderr: the result reports the child's own exit, keeps what it wrote,
/// and comes back without waiting for the grandchild (the drains are
/// cancelled past the grace, and their final passes are waited for -- bounded
/// -- before the result is taken). The grandchild outlives the call by far,
/// so a return that waited on it would be seen. The 2 s timeout is only there
/// to give the shell ample time to exit by itself first; the marker is read
/// long before the cancel, so this covers the path, not the same-wake-up
/// case (see the smoke test above).
#[cfg(unix)]
#[test]
fn spawn_sync_returns_the_exit_of_a_child_whose_grandchild_holds_its_pipes() {
    let started = std::time::Instant::now();
    let (error, status, signal, stdout) =
        sync_sh_ended("printf marker; sleep 20 & exit 0", 2000, 1 << 20, None);
    let took = started.elapsed();
    assert_eq!(error.as_deref(), Some("ETIMEDOUT"));
    assert_eq!((status, signal.as_deref()), (Some(0), None));
    assert!(
        String::from_utf8_lossy(&stdout).contains("marker"),
        "the child's output is kept: {:?}",
        String::from_utf8_lossy(&stdout)
    );
    assert!(
        took < std::time::Duration::from_secs(10),
        "spawn_sync waited {took:?}, as if for the grandchild"
    );
}

/// Ending the child closes its stdin too, as node's `Kill` closes all three
/// pipes: the input not yet written is dropped and the child reads EOF after
/// what was already in the pipe. The writer used to keep feeding a survivor
/// for as long as it lived. The child ignores SIGTERM and reads nothing until
/// well after it is ended, then counts its whole stdin into a file (its
/// stdout is closed by then): far less than the input arrives.
///
/// The end comes from a `maxBuffer` overflow the child itself causes, AFTER
/// its `trap '' TERM` has run, so the SIGTERM can never arrive before the
/// trap is in place. (A timeout raced the shell's startup: under load sh died
/// of the SIGTERM before it ran the trap, and that read as a stdin bug.) The
/// overflow and the timeout end the child through the same path.
#[cfg(unix)]
#[test]
fn spawn_sync_closes_stdin_when_it_ends_the_child() {
    let count_file =
        std::env::temp_dir().join(format!("oam-sync-stdin-count-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&count_file);
    let path = count_file.to_string_lossy().into_owned();
    let input = vec![b'x'; 4 << 20];
    let result = run_sync(
        "sh",
        &[
            "-c",
            "trap '' TERM; head -c 4096 /dev/zero; sleep 1; wc -c > \"$1\"",
            "sh",
            path.as_str(),
        ],
        Some(&input),
        0,
        1024,
    );
    let counted = std::fs::read_to_string(&count_file);
    let _ = std::fs::remove_file(&count_file);
    assert_eq!(sync_error(&result), Some("ENOBUFS"));
    assert_eq!((result.status, result.signal.as_deref()), (Some(0), None));
    let counted: usize = counted
        .expect("the child wrote its count")
        .trim()
        .parse()
        .expect("a byte count");
    assert!(
        counted < input.len(),
        "the child read all {counted} bytes: its stdin stayed open past the kill"
    );
}

/// The Windows argv0 path of spawnSync closes the child's stdin: after the
/// input when there is one, at once when there is none. It used to keep the
/// write end open for the whole wait, so a child reading stdin to EOF never
/// finished. The timeout only bounds a regression.
#[cfg(windows)]
#[test]
fn spawn_sync_argv0_closes_stdin_after_the_input() {
    let comspec =
        std::env::var("ComSpec").unwrap_or_else(|_| "C:\\Windows\\System32\\cmd.exe".to_string());
    let stdio = [StdioFd::ChildRead, StdioFd::ChildWrite, StdioFd::ChildWrite];
    for input in [Some(&b"fed\r\n"[..]), None] {
        let result = oam_core::child_extra::spawn_sync_argv0(
            &comspec,
            &["/c".to_string(), "more".to_string()],
            None,
            None,
            input,
            &stdio,
            false,
            false,
            Some("renamed"),
            20_000,
            1 << 20,
        );
        assert_eq!(
            sync_error(&result),
            None,
            "`more` reads stdin to EOF and exits (input: {})",
            input.is_some()
        );
        if input.is_some() {
            assert!(
                String::from_utf8_lossy(&result.stdout).contains("fed"),
                "the input reached the child"
            );
        }
    }
}

/// `shell: true` together with an argv0 on Windows: the shell rewrite
/// (`shell_command`) goes through the raw-create path with its command line
/// taken verbatim, so cmd.exe reads the `"<command>"` token as written and
/// runs a builtin. The argv0 path used to ignore `shell` and tried to create
/// a process named after the command string.
#[cfg(windows)]
#[test]
fn spawn_sync_argv0_runs_a_shell_command_verbatim() {
    let (program, args) = oam_core::child::shell_command("echo", &["via shell".to_string()]);
    let stdio = [StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::ChildWrite];
    let result = oam_core::child_extra::spawn_sync_argv0_with(
        &program,
        &args,
        None,
        None,
        None,
        &stdio,
        false,
        false,
        Some("renamed"),
        20_000,
        1 << 20,
        None,
        true,
    );
    assert_eq!(sync_error(&result), None);
    assert_eq!(result.status, Some(0));
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        "via shell",
        "cmd.exe ran the builtin with the argument as written"
    );
}

/// A Windows exit code at or above 0x80000000 is reported as the unsigned
/// DWORD, as libuv hands it to node: `cmd /c exit -1` is 4294967295
/// (`spawnSync('cmd', ['/c', 'exit -1']).status` on node v26.13.1), not -1.
/// Every path that reads an exit code is covered: `spawn_sync`, the argv0
/// `spawn_sync` (`drain_sync`), `child_wait` and the raw backend's
/// `raw_wait`.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_windows_exit_code_past_i32_max_is_the_unsigned_dword() {
    const DWORD: i64 = 4_294_967_295;
    let exit = || vec!["/c".to_string(), "exit -1".to_string()];

    let result = run_sync("cmd", &["/c", "exit -1"], None, 20_000, 1 << 20);
    assert_eq!(sync_error(&result), None);
    assert_eq!(result.status, Some(DWORD), "spawn_sync");

    let comspec =
        std::env::var("ComSpec").unwrap_or_else(|_| "C:\\Windows\\System32\\cmd.exe".to_string());
    let result = oam_core::child_extra::spawn_sync_argv0(
        &comspec,
        &exit(),
        None,
        None,
        None,
        &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::ChildWrite],
        false,
        false,
        Some("renamed"),
        20_000,
        1 << 20,
    );
    assert_eq!(sync_error(&result), None);
    assert_eq!(result.status, Some(DWORD), "spawn_sync with argv0");

    let (child, pid) = spawn_child(
        "cmd".to_string(),
        exit(),
        None,
        None,
        false,
        stdio_pipe_all(),
        false,
        false,
        None,
        false,
    )
    .expect("spawn exit -1 child");
    let (reg, handle) = register(child, pid);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), child_wait(reg, handle))
        .await
        .expect("the child exits at once");
    let OpOutcome::Json(json) = outcome else {
        panic!("child_wait: expected Json exit report, got {outcome:?}");
    };
    let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
    assert_eq!(
        report,
        serde_json::json!({ "code": DWORD, "signal": null }),
        "child_wait"
    );

    let raw = spawn_extra(
        "cmd",
        &exit(),
        None,
        None,
        &[StdioFd::Ignore, StdioFd::Ignore, StdioFd::Ignore],
        false,
        false,
        None::<&str>,
    )
    .expect("spawn_extra exit -1 child");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    reg.lock().unwrap_or_else(|e| e.into_inner()).insert(1, raw);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), raw_wait(reg, 1))
        .await
        .expect("the raw child exits at once");
    let OpOutcome::Json(json) = outcome else {
        panic!("raw_wait: expected Json exit report, got {outcome:?}");
    };
    let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
    assert_eq!(
        report,
        serde_json::json!({ "code": DWORD, "signal": null }),
        "raw_wait"
    );
}

/// What a child wrote before it exited is still read after `child_wait` has
/// collected the exit: the registry entry stays until both read streams have
/// reached their end. `child_wait` used to drop it, so a read issued after
/// the exit reported EOF with the output still in the pipe. This order (wait,
/// then read) is the losing one every time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_written_before_the_exit_is_read_after_the_wait() {
    #[cfg(unix)]
    let (command, args) = ("sh", ["-c", "printf drained"]);
    #[cfg(windows)]
    let (command, args) = ("cmd", ["/c", "echo drained"]);
    let (child, pid) = spawn_child(
        command.to_string(),
        args.iter().map(|a| a.to_string()).collect(),
        None,
        None,
        false,
        stdio_pipe_all(),
        false,
        false,
        None,
        false,
    )
    .expect("spawn one-line writer");
    let (reg, handle) = register(child, pid);

    let exit = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        child_wait(reg.clone(), handle),
    )
    .await
    .expect("the writer exits");
    assert!(
        matches!(exit, OpOutcome::Json(_)),
        "exit report, got {exit:?}"
    );
    assert!(
        !reg.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "the entry stays for its unread streams"
    );

    let mut got = Vec::new();
    loop {
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            child_read_stdout(reg.clone(), handle),
        )
        .await
        .expect("the read reaches EOF: the child is gone")
        {
            OpOutcome::Bytes(b) => got.extend_from_slice(&b),
            OpOutcome::Done => break,
            other => panic!("unexpected read outcome {other:?}"),
        }
    }
    assert!(
        String::from_utf8_lossy(&got).contains("drained"),
        "the output survives the exit, got {got:?}"
    );
    let stderr_end = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        oam_core::child::child_read_stderr(reg.clone(), handle),
    )
    .await
    .expect("stderr reaches EOF: the child is gone");
    assert!(
        matches!(stderr_end, OpOutcome::Done),
        "nothing was written to stderr, got {stderr_end:?}"
    );
    assert!(
        reg.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "the entry goes with its last stream"
    );
}

/// Spawn `sh -c <script>` through `spawn_child`, start its wait, and return
/// once the child has printed its `ready` cue.
#[cfg(unix)]
async fn spawn_ready_sh(script: &str) -> (ChildRegistry, u64, tokio::task::JoinHandle<OpOutcome>) {
    let (child, pid) = spawn_child(
        "sh".to_string(),
        vec!["-c".to_string(), script.to_string()],
        None,
        None,
        false,
        stdio_pipe_all(),
        false,
        false,
        None,
        false,
    )
    .expect("spawn sh");
    let (reg, handle) = register(child, pid);
    // The wait first, as the JS side starts it: every kill below reaches a
    // wait that is already parked.
    let wait = tokio::spawn(child_wait(reg.clone(), handle));
    let cue = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        child_read_stdout(reg.clone(), handle),
    )
    .await
    .expect("the child prints its cue");
    assert!(
        matches!(&cue, OpOutcome::Bytes(b) if b.as_slice().starts_with(b"r")),
        "expected the child's ready cue, got {cue:?}"
    );
    (reg, handle, wait)
}

/// The exit report a finished `child_wait` task carries.
#[cfg(unix)]
async fn exit_report_of(wait: tokio::task::JoinHandle<OpOutcome>) -> serde_json::Value {
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("the child exits")
        .expect("wait task join");
    let OpOutcome::Json(json) = outcome else {
        panic!("expected Json exit report, got {outcome:?}");
    };
    serde_json::from_str(&json).expect("exit report is json")
}

/// Every kill is delivered, not only the first: a child that ignores SIGTERM
/// is still ended by the SIGKILL that follows. `child_wait` used to listen for
/// one kill and then only for the exit, so the second was never sent.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_kill_is_delivered_after_the_first_was_survived() {
    // `read` blocks on the stdin pipe the registry holds open; no grandchild.
    let (reg, handle, wait) = spawn_ready_sh("trap '' TERM; printf ready; read x").await;
    child_kill(&reg, handle, Some("SIGTERM".to_string()));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!wait.is_finished(), "the child ignores SIGTERM");
    child_kill(&reg, handle, Some("SIGKILL".to_string()));
    assert_eq!(
        exit_report_of(wait).await,
        serde_json::json!({ "code": null, "signal": "SIGKILL" }),
        "the second kill must reach the child"
    );
}

/// A signal is delivered as itself: SIGWINCH, which a process ignores by
/// default, leaves the child running. A name outside a ten-entry table used
/// to be sent as SIGTERM, which ended it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_ignored_by_default_does_not_end_the_child() {
    let (reg, handle, wait) = spawn_ready_sh("printf ready; read x; exit 0").await;
    child_kill(&reg, handle, Some("SIGWINCH".to_string()));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!wait.is_finished(), "SIGWINCH does not end a process");
    // EOF on stdin lets the child finish by itself.
    oam_core::child::child_close_stdin(&reg, handle);
    assert_eq!(
        exit_report_of(wait).await,
        serde_json::json!({ "code": 0, "signal": null }),
        "the child exits by itself, not by a signal"
    );
}

/// node's `windowsVerbatimArguments: true` on a non-shell Windows spawn: the
/// command line is written as libuv's `UV_PROCESS_WINDOWS_VERBATIM_ARGUMENTS`
/// writes it -- the program, then every argument joined by single spaces, no
/// MSVCRT quoting (`make_program_args` copies each token verbatim). Measured
/// against node v26.15.1: `spawnSync(process.execPath, [..., "x y", "z"],
/// { windowsVerbatimArguments: true })` gives `["x","y","z"]`, the default
/// gives `["x y","z"]`.
///
/// cmd.exe stands in for node here because it does not consume its argv the
/// way the CRT does -- it reads the raw command line itself, so `echo` prints
/// the quotes back: the default quoting is visible as `"a b" c`, the verbatim
/// command line as `a b c`. The cross-spawn shape (`cmd.exe` as the program,
/// `['/d','/s','/c','"echo hi"']` verbatim, no shell) is the one an MCP SDK's
/// spawn needs to reach cmd.exe's own `/s` quote stripping, and only works
/// verbatim: quoted, cmd.exe sees `\"echo hi\"`.
#[cfg(windows)]
fn verbatim_sync(args: &[&str], verbatim: bool) -> oam_core::child::SpawnSyncResult {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    oam_core::child::spawn_sync(
        "cmd.exe",
        &args,
        None,
        None,
        None,
        false,
        20_000,
        1 << 20,
        None,
        stdio_pipe_all(),
        false,
        false,
        None,
        verbatim,
    )
}

#[cfg(windows)]
#[test]
fn windows_verbatim_arguments_reaches_the_command_line_unquoted() {
    // Control: the default command line is MSVCRT-quoted, visible through
    // cmd.exe's own echo.
    let default = verbatim_sync(&["/c", "echo", "a b", "c"], false);
    assert_eq!(sync_error(&default), None);
    assert_eq!(String::from_utf8_lossy(&default.stdout).trim(), "\"a b\" c");

    let verbatim = verbatim_sync(&["/c", "echo", "a b", "c"], true);
    assert_eq!(sync_error(&verbatim), None);
    assert_eq!(verbatim.status, Some(0));
    assert_eq!(
        String::from_utf8_lossy(&verbatim.stdout).trim(),
        "a b c",
        "windows_verbatim_arguments: tokens joined by spaces, nothing quoted"
    );

    // An embedded quote reaches cmd.exe raw rather than as `\"` (node gives
    // `x"y z` verbatim, `"x\"y" z` by default).
    let quoted = verbatim_sync(&["/c", "echo", "x\"y", "z"], true);
    assert_eq!(sync_error(&quoted), None);
    assert_eq!(String::from_utf8_lossy(&quoted.stdout).trim(), "x\"y z");

    // The cross-spawn shape: cmd.exe as the program, its `/c` argument
    // carrying the outer quotes cmd's `/s` strips. Only the verbatim line
    // reaches cmd.exe as `"echo hi"`.
    let cross = ["/d", "/s", "/c", "\"echo hi\""];
    let default_cross = verbatim_sync(&cross, false);
    assert_ne!(
        String::from_utf8_lossy(&default_cross.stdout).trim(),
        "hi",
        "control: the quoted line does not hand cmd.exe a bare echo hi"
    );
    let verbatim_cross = verbatim_sync(&cross, true);
    assert_eq!(
        sync_error(&verbatim_cross),
        None,
        "cross-spawn shape verbatim"
    );
    assert_eq!(verbatim_cross.status, Some(0));
    assert_eq!(String::from_utf8_lossy(&verbatim_cross.stdout).trim(), "hi");
}

/// The same option through `spawn_child` (async) and the raw CreateProcessW
/// path (`spawn_extra_verbatim`, which is also the argv0 path's backend):
/// `cmd.exe /c echo "a b" c` prints its quotes back unless the command line
/// is verbatim.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_verbatim_arguments_on_the_async_and_raw_paths() {
    let args = || {
        vec![
            "/c".to_string(),
            "echo".to_string(),
            "a b".to_string(),
            "c".to_string(),
        ]
    };
    let (child, _pid) = spawn_child(
        "cmd.exe".to_string(),
        args(),
        None,
        None,
        false,
        stdio_pipe_all(),
        false,
        false,
        None,
        true,
    )
    .expect("spawn_child verbatim");
    let output = tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output())
        .await
        .expect("wait")
        .expect("wait_with_output");
    assert!(output.status.success(), "spawn_child verbatim exit");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "a b c",
        "spawn_child windows_verbatim_arguments"
    );

    let raw = oam_core::child_extra::spawn_extra_verbatim(
        "cmd.exe",
        &args(),
        None,
        None,
        &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::ChildWrite],
        false,
        false,
        None,
    )
    .expect("spawn_extra_verbatim");
    let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
    let handle = 1u64;
    reg.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle, raw);
    let mut got = Vec::new();
    loop {
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            raw_read(reg.clone(), handle, 1),
        )
        .await
        .expect("raw_read")
        {
            OpOutcome::Bytes(b) => got.extend_from_slice(&b),
            OpOutcome::Done => break,
            other => panic!("unexpected raw_read outcome {other:?}"),
        }
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        raw_wait(reg.clone(), handle),
    )
    .await
    .expect("raw_wait");
    assert_eq!(
        String::from_utf8_lossy(&got).trim(),
        "a b c",
        "spawn_extra_verbatim windows_verbatim_arguments"
    );
}

/// Windows twin of the kill-after-exit test above: a kill recorded for a
/// child that has already exited terminates nothing, so the report is the
/// real exit code, not `{code: null, signal}`.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kill_recorded_after_the_exit_reports_the_real_exit_win() {
    for round in 0..8 {
        let (child, pid) = spawn_child(
            "cmd".to_string(),
            vec!["/c".to_string(), "exit 3".to_string()],
            None,
            None,
            false,
            stdio_pipe_all(),
            false,
            false,
            None,
            false,
        )
        .expect("spawn immediate-exit child");
        let (reg, handle) = register(child, pid);

        // EOF on stdout says the child is exiting; its handles close a
        // moment before the process object is signalled, hence the pause.
        let eof = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            child_read_stdout(reg.clone(), handle),
        )
        .await
        .expect("an exiting child closes its stdout");
        assert!(
            matches!(eof, OpOutcome::Done),
            "round {round}: expected EOF from a child that writes nothing, got {eof:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        // The kill first, then the wait: the permit is there at its first
        // poll, so the kill arm is reachable.
        oam_core::child::child_kill(&reg, handle, Some("SIGTERM".to_string()));
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(10), child_wait(reg, handle))
                .await
                .expect("an exited child is collected at once");
        let OpOutcome::Json(json) = outcome else {
            panic!("round {round}: expected Json exit report, got {outcome:?}");
        };
        let report: serde_json::Value = serde_json::from_str(&json).expect("exit report is json");
        assert_eq!(
            report,
            serde_json::json!({ "code": 3, "signal": null }),
            "round {round}: a kill after the exit must still report the real exit"
        );
    }
}

/// The environment variable that turns this test binary into the `spawn_sync`
/// probe child of `detached_children_start_a_new_session_on_every_spawn_path`:
/// set, `probe_child_prints_its_ids` prints the ids and every other test is
/// not selected (`--exact`). Never argv: the guard is the environment, as in
/// `child.rs`'s `spawn_window_tests`.
#[cfg(unix)]
const CHILD_IDS_PROBE_VAR: &str = "OAM_TEST_CHILD_IDS_PROBE";
#[cfg(unix)]
const CHILD_IDS_PROBE_TEST: &str = "probe_child_prints_its_ids";
#[cfg(unix)]
const CHILD_IDS_PROBE_LINE: &str = "OAM-CHILD-IDS ";

/// The child side of the `spawn_sync` leg below. `spawn_sync` blocks until its
/// child has exited, so a parent-side getpgid/getsid on its pid would read a
/// reaped pid; instead the child reports its own ids, in its own process --
/// the kernel's getpid/getpgid/getsid (rustix, safe), NOT `ps`, whose
/// session-id keyword macOS `ps` lacks (`ps: sid: keyword not found`) and
/// whose `sess` prints 0 for every process (measured on the build Air
/// 2026-12-19, where `ps -o ...sid=` failed the v0.27.0 mac leg). A no-op in
/// an ordinary run and it never spawns.
#[cfg(unix)]
#[test]
fn probe_child_prints_its_ids() {
    if std::env::var_os(CHILD_IDS_PROBE_VAR).is_none() {
        return;
    }
    let me = rustix::process::getpid();
    let pgid = rustix::process::getpgid(Some(me)).expect("getpgid self");
    let sid = rustix::process::getsid(Some(me)).expect("getsid self");
    println!(
        "{CHILD_IDS_PROBE_LINE}pid={} pgid={} sid={}",
        me.as_raw_pid(),
        pgid.as_raw_pid(),
        sid.as_raw_pid()
    );
}

/// On POSIX a child spawned `detached: true` starts a new session (`setsid`),
/// as node's does: its pid is its process group id AND its session id, both
/// different from this test process's. Each of the three spawn paths does it:
/// `spawn_child` (tokio Command), `spawn_sync` (std Command), and the raw
/// extra-fd `spawn_extra` (pre_exec). A plain child in each path is the
/// control: same pgid and same sid as this process.
///
/// The ids are the kernel's (getpgid(2)/getsid(2), through rustix's safe
/// API), never `ps`: `ps -o ...sid=` is procps-only -- macOS `ps` rejects the
/// keyword and its `sess` alias prints 0 for every process (measured on the
/// build Air 2026-12-19).
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn detached_children_start_a_new_session_on_every_spawn_path() {
    let pid_of = |pid: u32| rustix::process::Pid::from_raw(pid as i32).expect("a positive pid");
    let ids = |pid: u32| -> (i32, i32) {
        let p = pid_of(pid);
        let pgid = rustix::process::getpgid(Some(p)).expect("getpgid");
        let sid = rustix::process::getsid(Some(p)).expect("getsid");
        (pgid.as_raw_pid(), sid.as_raw_pid())
    };
    let self_pid = rustix::process::getpid().as_raw_pid() as u32;
    let (self_pgid, self_sid) = ids(self_pid);
    assert!(self_pgid > 0 && self_sid > 0, "this process has ids");

    let assert_ids = |pid: u32, pgid: i32, sid: i32, detached: bool, label: &str| {
        if detached {
            assert_eq!(pgid, pid as i32, "{label}: pgid == pid (new group leader)");
            assert_eq!(sid, pid as i32, "{label}: sid == pid (new session leader)");
            assert_ne!(sid, self_sid, "{label}: sid differs from the parent's");
            assert_ne!(pgid, self_pgid, "{label}: pgid differs from the parent's");
        } else {
            assert_eq!(pgid, self_pgid, "{label}: same pgid as the parent");
            assert_eq!(sid, self_sid, "{label}: same sid as the parent");
        }
    };

    let pid_script = "echo $$; exec sleep 3";

    for detached in [true, false] {
        let label = if detached { "detached" } else { "plain" };

        // 1. spawn_child (tokio Command), checked from the parent while alive.
        let (child, pid) = spawn_child(
            "sh".to_string(),
            vec!["-c".to_string(), pid_script.to_string()],
            None,
            None,
            false,
            stdio_pipe_all(),
            detached,
            false,
            None,
            false,
        )
        .expect("spawn_child sh");
        let (pgid, sid) = ids(pid);
        assert_ids(pid, pgid, sid, detached, &format!("spawn_child {label}"));
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
        drop(child);

        // 2. spawn_sync (std Command). This test binary is the child, told by
        // environment to print its own ids and exit at once: the parent is
        // blocked in spawn_sync until then, so it cannot read them itself.
        let exe = std::env::current_exe()
            .expect("current_exe")
            .to_string_lossy()
            .into_owned();
        let probe_args: Vec<String> = [
            "--exact",
            CHILD_IDS_PROBE_TEST,
            "--nocapture",
            "--test-threads=1",
        ]
        .map(String::from)
        .to_vec();
        let mut probe_env: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .filter(|(k, _)| !k.eq_ignore_ascii_case(CHILD_IDS_PROBE_VAR))
            .collect();
        probe_env.push((CHILD_IDS_PROBE_VAR.to_string(), "1".to_string()));
        let result = oam_core::child::spawn_sync(
            &exe,
            &probe_args,
            None,
            Some(&probe_env),
            None,
            false,
            120_000,
            1 << 20,
            None,
            stdio_pipe_all(),
            detached,
            false,
            None,
            false,
        );
        assert!(
            result.error.is_none(),
            "spawn_sync probe child failed: {}",
            result
                .error
                .as_ref()
                .map(|e| format!("{} {}", e.code, e.message))
                .unwrap_or_default()
        );
        assert_eq!(
            result.status,
            Some(0),
            "spawn_sync probe child exited {}:\n{}",
            result
                .status
                .map_or("by signal".to_string(), |c| c.to_string()),
            String::from_utf8_lossy(&result.stderr)
        );
        let line = String::from_utf8_lossy(&result.stdout).into_owned();
        let probe = line
            .lines()
            .find_map(|l| {
                l.find(CHILD_IDS_PROBE_LINE)
                    .map(|at| &l[at + CHILD_IDS_PROBE_LINE.len()..])
            })
            .unwrap_or_else(|| panic!("no probe line in the child's stdout:\n{line}"));
        let field = |name: &str| -> u32 {
            probe
                .split(' ')
                .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("no {name} in {probe:?}"))
        };
        let (cpid, cpgid, csid) = (field("pid"), field("pgid") as i32, field("sid") as i32);
        assert_ids(cpid, cpgid, csid, detached, &format!("spawn_sync {label}"));

        // 3. spawn_extra (pre_exec setsid), via the raw registry.
        let raw = spawn_extra(
            "sh",
            &["-c".to_string(), pid_script.to_string()],
            None,
            None,
            &[StdioFd::Ignore, StdioFd::ChildWrite, StdioFd::Ignore],
            detached,
            false,
            None,
        )
        .expect("spawn_extra sh");
        let raw_pid = raw.pid;
        let (pgid, sid) = ids(raw_pid);
        assert_ids(
            raw_pid,
            pgid,
            sid,
            detached,
            &format!("spawn_extra {label}"),
        );
        let reg: RawChildRegistry = Arc::new(Mutex::new(HashMap::new()));
        reg.lock().unwrap_or_else(|e| e.into_inner()).insert(1, raw);
        raw_kill(&reg, 1, Some("SIGKILL".to_string()));
        let _ = raw_wait(reg, 1).await;
    }
}
