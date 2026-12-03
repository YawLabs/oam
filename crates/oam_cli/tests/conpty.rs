//! Windows: the raw-mode switch against a REAL console.
//!
//! The pipe-based tests never reach the interesting code -- `tty_set_raw_mode`
//! returns at the `GetConsoleMode` failure long before the pending-read cancel
//! -- and the `oam_core::stdin` unit tests stop at the state machine. So these
//! tests put `oam run` behind a pseudoconsole (`CreatePseudoConsole` + an
//! `EXTENDED_STARTUPINFO_PRESENT` child, the same mechanism Windows Terminal
//! uses) and drive it through the paths that only exist on a console:
//!
//! - cooked -> raw with a read already pending: one keystroke must arrive as
//!   `data` WITHOUT Enter, and the line the cancel discarded must never
//!   surface as data;
//! - cooked -> raw on the buffer's LAST ROW: the synthetic Enter is echoed as
//!   a newline that scrolls the buffer, and the cursor restore has to put the
//!   next write right back after the text that was on screen;
//! - raw -> cooked with a raw read pending: the cancelled read must not eat
//!   the next prompt's first keystroke, which shows up as the console's echo
//!   of the answer losing it;
//! - raw -> cooked on the buffer's LAST ROW: a raw read echoes nothing, so the
//!   cancel must not move the cursor at all.
//!
//! Where the cursor ended up is judged on a replayed [`Screen`], not by
//! pattern-matching the escape stream: ConPTY is free to express one result as
//! nothing at all, a newline and a move back, a scroll, or a repaint, and what
//! a user sees is only where the next write lands.
//!
//! Not reachable from here: `EnterEcho::CarriageReturn`, a line read without
//! ENABLE_PROCESSED_INPUT. The child starts in the console's default input
//! mode, and `setRawMode` only ever clears PROCESSED_INPUT together with
//! LINE_INPUT, so that arm is covered by the `plan_console_switch` and
//! `SavedCursor` unit tests alone.
//!
//! ## Handing the child a WRITABLE console
//!
//! One flag makes this work, and leaving it out is silent. With neither handle
//! inheritance nor `STARTF_USESTDHANDLES`, CreateProcess copies this process's
//! std handles into a console child, and attaching the child to the
//! pseudoconsole replaces only the ones that are console handles
//! (microsoft/terminal#11276). So whenever cargo's own stdio is redirected --
//! a pipe under an automated runner or an agent's shell, a file under `> log`
//! -- the child keeps those handles, and everything it prints goes around the
//! pty. (Run from an interactive console tab they ARE console handles and get
//! replaced, so a run there can pass without the flag.)
//!
//! `STARTF_USESTDHANDLES` with all three handles left NULL stops the copy, and
//! the child's startup opens fresh handles on the pseudoconsole instead --
//! opened for READ AND WRITE, which is the part that matters. Both halves of
//! the cancel need a writable console input handle: `SetConsoleMode` (the flip
//! itself) and `WriteConsoleInputW` (the synthetic Enter).
//!
//! The obvious alternative does NOT work, and it fails in a way that quietly
//! makes every raw-mode assertion vacuous: routing through
//! `cmd /c <command> <CONIN$ >CONOUT$` also puts the child's stdio on the
//! console, but `<CONIN$` opens console input READ-ONLY, so `setRawMode(true)`
//! fails with ERROR_ACCESS_DENIED (measured on Windows 11 26200) and the child
//! never goes raw. YawLabs/oam#109.
//!
//! ## Which oam is under test
//!
//! The binary cargo built alongside these tests, unless `OAM_CONPTY_BIN`
//! names another. scripts/release-local.sh sets it to each Windows release
//! asset in turn -- including the x64 one, which only ever runs under the OS's
//! x64 emulation on the release box -- so the assets that ship are the ones
//! that pass, not a debug build made from the same commit. A name that does
//! not exist fails every console test instead of quietly testing the cargo
//! build in its place.
//!
//! ## A test target of its own
//!
//! Rather than a module of e2e.rs: windows-sys links `CreatePseudoConsole` as a
//! static import, so on a Windows without that export (before 10 1809) the
//! test binary holding it fails to LOAD. Kept apart, that costs these tests and
//! not the whole e2e suite.

#![cfg(windows)]

use std::io::{Read, Write};
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

// The guard against a run directory that inherits somebody else's project
// files (a `package.json` or a `node_modules` above the temp dir): see
// temp_guard.rs. This target's run dir is under the same temp dir e2e.rs's
// is, so it refuses on the same condition.
mod temp_guard;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

/// The pseudoconsole's size. `PTY_ROWS` is load-bearing for the last-row
/// tests: they park the cursor on the buffer's last row by writing more
/// newlines than it has rows, and [`Screen`] replays the output at this size.
const PTY_COLS: i16 = 120;
const PTY_ROWS: i16 = 40;

/// A fresh per-run temp file. The same shape as e2e.rs's helper, under its
/// own directory prefix so the two test binaries never share a run dir.
fn write_temp(name: &str, content: &str) -> PathBuf {
    static RUN_DIR: OnceLock<PathBuf> = OnceLock::new();
    let dir = RUN_DIR.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oam-conpty-{}-{nanos}", std::process::id()));
        // Before anything is written: refuse if a foreign project file sits
        // above this run directory, where oam's upward lookups would find it.
        temp_guard::assert_clean_ancestors(&dir);
        sweep_stale_run_dirs(&std::env::temp_dir());
        dir
    });
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    path
}

/// How old an `oam-conpty-*` directory must be before a later run removes it:
/// a day, as for e2e.rs's `oam-e2e-*` sweep -- far beyond any run and any
/// daemon it leaves (`OAM_DAEMON_IDLE_MS` is 1500 here), so a run in another
/// checkout never loses a directory it is still using.
const STALE_RUN_DIR_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Remove the `oam-conpty-*` directories earlier runs left in `temp`. A run
/// cannot remove its own (the tests share it for the life of the process and
/// there is no teardown hook), and scripts/release-local.sh runs this target
/// once per Windows asset, so each run sweeps what its predecessors left.
/// Best effort: an entry that cannot be read or removed is left for the next
/// run.
fn sweep_stale_run_dirs(temp: &Path) {
    sweep_run_dirs_stale_at(temp, std::time::SystemTime::now());
}

/// [`sweep_stale_run_dirs`] with the clock as a parameter, so its test can
/// age a directory without rewriting its mtime.
fn sweep_run_dirs_stale_at(temp: &Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("oam-conpty-")
        {
            continue;
        }
        let path = entry.path();
        // symlink_metadata: a link named like a run dir is never followed.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let stale = meta
            .modified()
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age >= STALE_RUN_DIR_AGE);
        if stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

// The sweep removes an `oam-conpty-*` directory a day old, and nothing else:
// not a fresh one, not a file, not another prefix.
#[test]
fn stale_run_dir_sweep_removes_only_old_oam_conpty_directories() {
    let temp = write_temp("sweep-fixture/.keep", "")
        .parent()
        .unwrap()
        .to_path_buf();
    let run = temp.join("oam-conpty-1-1");
    let other = temp.join("not-oam-conpty-2-2");
    let file = temp.join("oam-conpty-3-3");
    for dir in [&run, &other] {
        std::fs::create_dir_all(dir.join("nested")).unwrap();
    }
    std::fs::write(&file, "").unwrap();
    sweep_run_dirs_stale_at(&temp, std::time::SystemTime::now());
    assert!(run.exists(), "a fresh run dir is kept");
    sweep_run_dirs_stale_at(
        &temp,
        std::time::SystemTime::now() + STALE_RUN_DIR_AGE + Duration::from_secs(60),
    );
    assert!(!run.exists(), "a day-old run dir is removed");
    assert!(other.exists(), "another prefix is kept");
    assert!(file.exists(), "a file is kept");
}

/// The oam binary the console tests run: `OAM_CONPTY_BIN` when it is set (see
/// the docs at the top of this file), otherwise the one cargo built for this
/// test target.
fn oam_under_test() -> PathBuf {
    match std::env::var_os("OAM_CONPTY_BIN").filter(|value| !value.is_empty()) {
        Some(bin) => {
            let bin = PathBuf::from(bin);
            assert!(
                bin.is_file(),
                "OAM_CONPTY_BIN={} is not a file. Refusing to fall back to the \
                 cargo-built oam, which would pass for a binary nobody asked about.",
                bin.display()
            );
            bin
        }
        None => PathBuf::from(env!("CARGO_BIN_EXE_oam")),
    }
}

/// A pseudoconsole with a child attached: writes to `input` are keystrokes,
/// everything the child paints lands in `seen`.
struct ConPty {
    /// The command line the child was started with, for failure messages --
    /// with `OAM_CONPTY_BIN` in play, which binary failed is the first question.
    command_line: String,
    hpc: isize,
    input: std::fs::File,
    process: OwnedHandle,
    thread: OwnedHandle,
    attribute_list: Vec<u8>,
    seen: Arc<Mutex<Vec<u8>>>,
}

fn new_pipe() -> (HANDLE, HANDLE) {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    // SAFETY: both out-parameters are live stack handles; the null
    // security attributes and zero size are the documented defaults. The
    // return is checked before either handle is used.
    let ok = unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) };
    assert!(ok != 0, "CreatePipe");
    (read, write)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// This process's environment with `overrides` applied, in the
/// double-NUL-terminated UTF-16 form CreateProcessW wants under
/// CREATE_UNICODE_ENVIRONMENT.
fn environment_block(overrides: &[(&str, String)]) -> Vec<u16> {
    let mut block: Vec<u16> = Vec::new();
    for (key, value) in std::env::vars() {
        if overrides
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(&key))
        {
            continue;
        }
        block.extend(wide(&format!("{key}={value}")));
    }
    for (key, value) in overrides {
        block.extend(wide(&format!("{key}={value}")));
    }
    block.push(0);
    block
}

impl ConPty {
    /// `oam run <script> --no-check` on a fresh pseudoconsole.
    fn spawn(script: &Path) -> Self {
        Self::spawn_command(&format!(
            "\"{}\" run \"{}\" --no-check",
            oam_under_test().display(),
            script.display()
        ))
    }

    /// Run `command_line` on a fresh pseudoconsole, with its stdio bound
    /// to that console -- see the docs at the top of this file for why that takes
    /// STARTF_USESTDHANDLES and three NULL handles rather than nothing at
    /// all.
    fn spawn_command(command_line: &str) -> Self {
        let (in_read, in_write) = new_pipe();
        let (out_read, out_write) = new_pipe();

        let mut hpc: isize = 0;
        let size = COORD {
            X: PTY_COLS,
            Y: PTY_ROWS,
        };
        // SAFETY: both handles come from CreatePipe above and are still
        // open; `hpc` is a live stack out-parameter. The HRESULT is
        // checked before the console is used.
        let hr = unsafe { CreatePseudoConsole(size, in_read, out_write, 0, &mut hpc) };
        assert_eq!(hr, 0, "CreatePseudoConsole");
        // The pseudoconsole owns its ends now; this side keeps the others.
        // SAFETY: both handles are open and owned here, and neither is
        // used again after the close.
        unsafe {
            CloseHandle(in_read);
            CloseHandle(out_write);
        }

        // Size the attribute list, then fill it with the console handle.
        let mut bytes: usize = 0;
        // SAFETY: the documented sizing call -- a null list with a live
        // out-parameter for the size. It reports failure (the buffer is
        // absent), so the return is deliberately not asserted.
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut bytes);
        }
        assert!(bytes > 0, "attribute list size");
        let mut attribute_list = vec![0u8; bytes];
        let list = attribute_list.as_mut_ptr().cast::<core::ffi::c_void>();
        // SAFETY: `list` points at `bytes` writable bytes just allocated
        // for exactly this call, and `bytes` is the size that call asked
        // for. The list is deleted in Drop before the buffer is freed.
        let ok = unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) };
        assert!(ok != 0, "InitializeProcThreadAttributeList");
        // SAFETY: `list` is the initialised attribute list. For
        // PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE lpValue is the HPCON VALUE
        // itself, not a pointer to it (the handle is pointer-sized and
        // opaque) -- passing its address instead leaves the child with no
        // console at all, which is silent: it starts, writes into
        // nothing, and exits 0.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpc as *const core::ffi::c_void,
                std::mem::size_of::<isize>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(ok != 0, "UpdateProcThreadAttribute");

        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = list;
        // The whole reason the child's output reaches the pty: see the docs
        // at the top of this file. The three handles stay NULL, so none of
        // this process's std handles are copied into the child, and its
        // startup opens read/write handles on the pseudoconsole instead.
        startup.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;

        let cache = write_temp("oam-cache-conpty/.keep", "")
            .parent()
            .unwrap()
            .to_path_buf();
        let mut command = wide(command_line);
        // The child gets this process's environment with the cache
        // redirected -- built as a block rather than set with set_var,
        // which would mutate the environment of every other test sharing
        // this binary.
        let environment = environment_block(&[
            ("OAM_CACHE_DIR", cache.display().to_string()),
            // Nothing here type-checks, so no daemon should start; if one
            // does, it must not idle for long holding the binary under test
            // (a release asset, under OAM_CONPTY_BIN). Same cap as the
            // release script's smoke run.
            ("OAM_DAEMON_IDLE_MS", "1500".to_string()),
        ]);
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: `command` is a live NUL-terminated UTF-16 buffer (the
        // API writes into it, hence `as_mut_ptr`), `startup` is a live
        // STARTUPINFOEXW whose cb and attribute list are set above, and
        // `info` is a live out-parameter. The null application name,
        // security attributes, environment and directory are the
        // documented defaults.
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                command.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr().cast::<core::ffi::c_void>(),
                std::ptr::null(),
                std::ptr::addr_of!(startup).cast::<STARTUPINFOW>(),
                &mut info,
            )
        };
        assert!(ok != 0, "CreateProcessW under the pseudoconsole");

        // SAFETY: every handle below was just produced by the calls above
        // and is owned by nothing else; each is wrapped exactly once.
        let (process, thread, mut reader, input) = unsafe {
            (
                OwnedHandle::from_raw_handle(info.hProcess),
                OwnedHandle::from_raw_handle(info.hThread),
                std::fs::File::from_raw_handle(out_read),
                std::fs::File::from_raw_handle(in_write),
            )
        };
        let seen = Arc::new(Mutex::new(Vec::<u8>::new()));
        {
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Err(e) => {
                            seen.lock()
                                .unwrap()
                                .extend_from_slice(format!("[READ ERROR {e}]").as_bytes());
                            break;
                        }
                        Ok(n) => seen.lock().unwrap().extend_from_slice(&buf[..n]),
                    }
                }
            });
        }
        Self {
            command_line: command_line.to_string(),
            hpc,
            input,
            process,
            thread,
            attribute_list,
            seen,
        }
    }

    fn raw_output(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }

    /// The output with the escapes a terminal would consume stripped, so
    /// assertions read like what a person sees.
    fn text(&self) -> String {
        strip_escapes(&self.raw_output())
    }

    /// Assert that `second` landed on screen immediately after `first`, the
    /// way a person would see it -- see [`written_right_after`].
    fn assert_written_right_after(&self, first: &str, second: &str) {
        if let Err(why) = written_right_after(&self.raw_output(), first, second) {
            panic!("{why}\nraw: {:?}", self.raw_output());
        }
    }

    /// The screen as it stood just before `marker` was first written.
    fn screen_before(&self, marker: &str) -> Screen {
        let raw = self.raw_output();
        let at = raw
            .find(marker)
            .unwrap_or_else(|| panic!("never saw {marker:?}: {raw:?}"));
        Screen::replay(&raw[..at])
    }

    fn wait_for(&self, needle: &str) -> String {
        self.wait_until(needle, |text| text.contains(needle))
    }

    /// Poll the escape-stripped output until `done` holds. `what` names the
    /// wait in the failure message.
    ///
    /// Gives up after 45 s, or 5 s after the child exits: a child that has
    /// exited writes nothing more, and 5 s is far past what the pseudoconsole
    /// takes to render and flush its last output. Without that, an assertion
    /// on output a finished child never printed -- the usual way these tests
    /// fail -- sat out the full 45 s.
    fn wait_until(&self, what: &str, done: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut exited_at: Option<Instant> = None;
        loop {
            let text = self.text();
            if done(&text) {
                return text;
            }
            if exited_at.is_none() && self.exit_code().is_some() {
                exited_at = Some(Instant::now());
            }
            let drained = exited_at.is_some_and(|at| at.elapsed() > Duration::from_secs(5));
            assert!(
                Instant::now() < deadline && !drained,
                "never saw {what} on the console; child {} ({}); raw {:?}; text {text:?}",
                self.exit_state(),
                self.command_line,
                self.raw_output()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.input.write_all(bytes).unwrap();
        self.input.flush().unwrap();
    }

    fn wait_exit(&self) -> u32 {
        // SAFETY: `process` is a live process handle owned by this struct.
        let waited = unsafe { WaitForSingleObject(self.process_handle(), 30_000) };
        assert_eq!(waited, 0, "the child exits");
        let mut code: u32 = 0;
        // SAFETY: same handle, plus a live stack out-parameter; read only
        // after the call reports success.
        let ok = unsafe { GetExitCodeProcess(self.process_handle(), &mut code) };
        assert!(ok != 0, "GetExitCodeProcess");
        code
    }

    /// The child's exit code; None while it runs, or when its state cannot
    /// be read.
    fn exit_code(&self) -> Option<u32> {
        let mut code: u32 = 0;
        // SAFETY: a live process handle owned by this struct plus a live
        // stack out-parameter, read only when the call reports success.
        let ok = unsafe { GetExitCodeProcess(self.process_handle(), &mut code) };
        // STILL_ACTIVE is what a running process reports.
        (ok != 0 && code != 259).then_some(code)
    }

    /// The exit code, or that there is none yet, for a failure message.
    fn exit_state(&self) -> String {
        match self.exit_code() {
            Some(code) => format!("exited {code}"),
            None => "not exited".to_string(),
        }
    }

    fn process_handle(&self) -> HANDLE {
        use std::os::windows::io::AsRawHandle;
        self.process.as_raw_handle()
    }
}

impl Drop for ConPty {
    fn drop(&mut self) {
        // SAFETY: the child may still be running (a failed assertion skips
        // wait_exit), so it is killed before the console it is attached to
        // goes away; the attribute list is deleted while its buffer is
        // still alive. Every handle here is owned by this struct.
        unsafe {
            TerminateProcess(self.process_handle(), 1);
            ClosePseudoConsole(self.hpc);
            DeleteProcThreadAttributeList(
                self.attribute_list.as_mut_ptr().cast::<core::ffi::c_void>(),
            );
        }
        let _ = &self.thread;
    }
}

/// One escape sequence, as [`read_escape`] delimits it.
enum Escape {
    /// CSI: the parameter and intermediate bytes, then the final byte.
    Csi(String, char),
    /// A CSI the output ended inside of, with what was read of it.
    CsiCut(String),
    /// OSC, run to its BEL or ST (or to the end of the output).
    Osc,
    /// A charset designation (`ESC ( B` and the like), both bytes taken.
    Charset,
    /// Any other escape: the one byte after ESC, None at the end of the
    /// output.
    Other(Option<char>),
}

/// Reads one escape sequence off `chars`, the ESC itself already taken. The
/// one place that decides where a sequence ends, so [`strip_escapes`] (what
/// `wait_for` matches against) and [`Screen::feed`] (what cursor assertions
/// replay) can never disagree about which bytes are text.
fn read_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Escape {
    match chars.next() {
        // CSI: parameters and intermediates, then one final byte in @..~.
        Some('[') => {
            let mut body = String::new();
            loop {
                match chars.next() {
                    Some(f @ '\u{40}'..='\u{7e}') => return Escape::Csi(body, f),
                    Some(p) => body.push(p),
                    None => return Escape::CsiCut(body),
                }
            }
        }
        // OSC: runs to BEL or ST.
        Some(']') => {
            while let Some(p) = chars.next() {
                if p == '\u{7}' {
                    break;
                }
                if p == '\u{1b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
            Escape::Osc
        }
        // Charset designation: one more byte.
        Some('(' | ')' | '*' | '+') => {
            chars.next();
            Escape::Charset
        }
        other => Escape::Other(other),
    }
}

/// `raw` with the escapes a terminal would consume (and carriage returns)
/// stripped: the text behind [`ConPty::text`], pulled out so it is testable
/// without a console. Unlike [`Screen::feed`] it accepts any sequence, and one
/// the output ends inside of: it is polled while the child is still writing.
fn strip_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            let _ = read_escape(&mut chars);
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// A minimal VT screen: enough of the escape set ConPTY emits to replay its
/// output onto a grid and say where the next write lands.
///
/// Anything outside that set PANICS rather than being guessed at, so a cursor
/// assertion made on this screen is never quietly wrong about a sequence it
/// did not understand. The exceptions set a mode or ask a question without
/// touching the grid: an allowlist of DEC private modes (see `private_mode`),
/// keyboard-protocol and device-attribute forms, and the cursor-shape DECSCUSR.
struct Screen {
    cells: Vec<Vec<char>>,
    row: usize,
    col: usize,
    /// A write into the last column leaves the cursor there with the wrap
    /// pending; the next printable wraps first (VT's deferred wrap).
    wrap_pending: bool,
    saved: (usize, usize),
}

impl Screen {
    fn new(rows: usize, cols: usize) -> Self {
        Self {
            cells: vec![vec![' '; cols]; rows],
            row: 0,
            col: 0,
            wrap_pending: false,
            saved: (0, 0),
        }
    }

    /// `output` replayed onto a blank pseudoconsole-sized screen. It must end
    /// on a sequence boundary: cut it just before a printable, never inside an
    /// escape.
    fn replay(output: &str) -> Self {
        let mut screen = Self::new(PTY_ROWS as usize, PTY_COLS as usize);
        screen.feed(output);
        screen
    }

    fn rows(&self) -> usize {
        self.cells.len()
    }

    fn cols(&self) -> usize {
        self.cells[0].len()
    }

    /// Row `row` as text, trailing blanks dropped.
    fn line(&self, row: usize) -> String {
        let line: String = self.cells[row].iter().collect();
        line.trim_end().to_string()
    }

    /// Every non-blank row, numbered from 1 the way conhost counts, for a
    /// failure message.
    fn dump(&self) -> String {
        (0..self.rows())
            .filter(|&row| !self.line(row).is_empty())
            .map(|row| format!("{:>3}|{}", row + 1, self.line(row)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Where the next printable character goes, as (row, column).
    fn next_write(&self) -> (usize, usize) {
        if self.wrap_pending {
            ((self.row + 1).min(self.rows() - 1), 0)
        } else {
            (self.row, self.col)
        }
    }

    fn feed(&mut self, output: &str) {
        let mut chars = output.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\u{1b}' => match read_escape(&mut chars) {
                    Escape::Csi(body, final_byte) => self.csi(&body, final_byte),
                    Escape::CsiCut(body) => panic!("the output ends inside CSI {body:?}"),
                    // The window title and charset designations paint nothing.
                    Escape::Osc | Escape::Charset => {}
                    Escape::Other(Some('7')) => self.saved = (self.row, self.col),
                    Escape::Other(Some('8')) => {
                        (self.row, self.col) = self.saved;
                        self.wrap_pending = false;
                    }
                    Escape::Other(Some('D')) => self.line_feed(),
                    Escape::Other(Some('E')) => {
                        self.col = 0;
                        self.line_feed();
                    }
                    Escape::Other(Some('M')) => self.reverse_index(),
                    Escape::Other(Some('=' | '>')) => {}
                    Escape::Other(other) => panic!("Screen does not model ESC {other:?}"),
                },
                '\r' => {
                    self.col = 0;
                    self.wrap_pending = false;
                }
                '\n' | '\u{b}' | '\u{c}' => self.line_feed(),
                '\u{8}' => {
                    self.col = self.col.saturating_sub(1);
                    self.wrap_pending = false;
                }
                '\t' => self.col = ((self.col / 8 + 1) * 8).min(self.cols() - 1),
                '\u{7}' => {}
                c if c.is_control() => panic!("Screen does not model control {c:?}"),
                c => self.print(c),
            }
        }
    }

    fn print(&mut self, c: char) {
        if self.wrap_pending {
            self.col = 0;
            self.line_feed();
        }
        self.cells[self.row][self.col] = c;
        if self.col + 1 == self.cols() {
            self.wrap_pending = true;
        } else {
            self.col += 1;
        }
    }

    fn line_feed(&mut self) {
        self.wrap_pending = false;
        if self.row + 1 == self.rows() {
            self.scroll_up(1);
        } else {
            self.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.wrap_pending = false;
        if self.row == 0 {
            self.scroll_down(1);
        } else {
            self.row -= 1;
        }
    }

    fn scroll_up(&mut self, count: usize) {
        let (rows, cols) = (self.rows(), self.cols());
        for _ in 0..count.min(rows) {
            self.cells.remove(0);
            self.cells.push(vec![' '; cols]);
        }
    }

    fn scroll_down(&mut self, count: usize) {
        let (rows, cols) = (self.rows(), self.cols());
        for _ in 0..count.min(rows) {
            self.cells.pop();
            self.cells.insert(0, vec![' '; cols]);
        }
    }

    /// A DEC private sequence, `ESC[?` already taken off. Only modes that
    /// neither move the cursor nor change what is on screen or where text
    /// lands get through. The rest panic -- the alternate screen (?47, ?1047,
    /// ?1049), column mode (?3), origin mode (?6), autowrap (?7), margins
    /// (?69) and anything unlisted -- because honouring them is work this
    /// model does not do.
    fn private_mode(modes: &str, final_byte: char) {
        // Cursor keys, cursor blink, cursor visibility, focus reporting,
        // bracketed paste, synchronized output, win32-input-mode.
        const INERT: [&str; 7] = ["1", "12", "25", "1004", "2004", "2026", "9001"];
        match final_byte {
            'h' | 'l' if modes.split(';').all(|mode| INERT.contains(&mode)) => {}
            // Status and keyboard-protocol queries: they ask, and paint nothing.
            'n' | 'u' => {}
            _ => panic!("Screen does not model CSI \"?{modes}\"{final_byte}"),
        }
    }

    fn blank(&mut self, row: usize, columns: std::ops::Range<usize>) {
        for col in columns {
            self.cells[row][col] = ' ';
        }
    }

    fn csi(&mut self, body: &str, final_byte: char) {
        if let Some(modes) = body.strip_prefix('?') {
            Self::private_mode(modes, final_byte);
            return;
        }
        // Keyboard-protocol settings and device-attribute queries: they
        // configure or ask, and put nothing on the grid.
        if body.starts_with(['>', '=', '<']) {
            return;
        }
        if body.contains(|c: char| (' '..='/').contains(&c)) {
            // DECSCUSR (`ESC[2 q`), the cursor's shape, is the one
            // intermediate-byte form with a reason to be here.
            assert!(
                body.ends_with(' ') && final_byte == 'q',
                "Screen does not model CSI {body:?}{final_byte}"
            );
            return;
        }
        let params: Vec<usize> = body.split(';').map(|p| p.parse().unwrap_or(0)).collect();
        // A missing or zero count or position means 1.
        let n = |index: usize| params.get(index).copied().filter(|&v| v > 0).unwrap_or(1);
        let (rows, cols) = (self.rows(), self.cols());
        let (row, col) = (self.row, self.col);
        match final_byte {
            // CUP / HVP.
            'H' | 'f' => {
                (self.row, self.col) = ((n(0) - 1).min(rows - 1), (n(1) - 1).min(cols - 1));
            }
            // VPA, then CHA / HPA.
            'd' => self.row = (n(0) - 1).min(rows - 1),
            'G' | '`' => self.col = (n(0) - 1).min(cols - 1),
            // CUU, CUD / VPR, CUF / HPR, CUB, CNL, CPL.
            'A' => self.row = row.saturating_sub(n(0)),
            'B' | 'e' => self.row = (row + n(0)).min(rows - 1),
            'C' | 'a' => self.col = (col + n(0)).min(cols - 1),
            'D' => self.col = col.saturating_sub(n(0)),
            'E' => (self.row, self.col) = ((row + n(0)).min(rows - 1), 0),
            'F' => (self.row, self.col) = (row.saturating_sub(n(0)), 0),
            // ED / EL / ECH: erase, and the cursor stays put.
            'J' => match params[0] {
                0 => {
                    self.blank(row, col..cols);
                    (row + 1..rows).for_each(|r| self.blank(r, 0..cols));
                }
                1 => {
                    (0..row).for_each(|r| self.blank(r, 0..cols));
                    self.blank(row, 0..col + 1);
                }
                2 | 3 => (0..rows).for_each(|r| self.blank(r, 0..cols)),
                other => panic!("Screen does not model ED {other}"),
            },
            'K' => match params[0] {
                0 => self.blank(row, col..cols),
                1 => self.blank(row, 0..col + 1),
                2 => self.blank(row, 0..cols),
                other => panic!("Screen does not model EL {other}"),
            },
            'X' => self.blank(row, col..(col + n(0)).min(cols)),
            // ICH / DCH, within the row.
            '@' => (0..n(0).min(cols - col)).for_each(|_| {
                self.cells[row].pop();
                self.cells[row].insert(col, ' ');
            }),
            'P' => (0..n(0).min(cols - col)).for_each(|_| {
                self.cells[row].remove(col);
                self.cells[row].push(' ');
            }),
            // IL / DL, with the whole screen as the scroll region.
            'L' => {
                (0..n(0).min(rows - row)).for_each(|_| {
                    self.cells.pop();
                    self.cells.insert(row, vec![' '; cols]);
                });
                self.col = 0;
            }
            'M' => {
                (0..n(0).min(rows - row)).for_each(|_| {
                    self.cells.remove(row);
                    self.cells.push(vec![' '; cols]);
                });
                self.col = 0;
            }
            // SU / SD.
            'S' => self.scroll_up(n(0)),
            'T' => self.scroll_down(n(0)),
            // SCOSC / SCORC.
            's' if body.is_empty() => self.saved = (row, col),
            'u' if body.is_empty() => (self.row, self.col) = self.saved,
            // SGR, window operations, reports: nothing on the grid.
            'm' | 't' | 'n' | 'c' => return,
            other => panic!("Screen does not model CSI {body:?}{other}"),
        }
        self.wrap_pending = false;
    }
}

/// Whether, in `output`, `second` was written immediately after `first` on the
/// replayed screen: the check behind [`ConPty::assert_written_right_after`],
/// pulled out so it is testable without a console. Both markers must be free
/// of spaces, which ConPTY renders as cursor moves.
fn written_right_after(output: &str, first: &str, second: &str) -> Result<(), String> {
    let at = output
        .find(second)
        .ok_or_else(|| format!("{second:?} never appeared"))?;
    let screen = Screen::replay(&output[..at]);
    let (row, col) = screen.next_write();
    let before: String = screen.cells[row][..col].iter().collect();
    if before.ends_with(first) {
        Ok(())
    } else {
        Err(format!(
            "{second:?} was written at row {} column {}, not right after {first:?}; \
             that row reads {:?}. The screen before it:\n{}",
            row + 1,
            col + 1,
            screen.line(row),
            screen.dump()
        ))
    }
}

#[test]
fn screen_replays_text_cursor_moves_and_erases() {
    let screen =
        Screen::replay("\u{1b}[?25l\u{1b}[2J\u{1b}[m\u{1b}[Hname?\u{1b}[1Cbob\r\nX\u{1b}[3;5HY");
    assert_eq!(screen.line(0), "name? bob");
    assert_eq!(screen.line(1), "X");
    assert_eq!(screen.line(2), "    Y");
    assert_eq!(screen.next_write(), (2, 5));

    let screen = Screen::replay("abcdef\u{1b}[3D\u{1b}[K");
    assert_eq!(screen.line(0), "abc");
    assert_eq!(screen.next_write(), (0, 3));
}

#[test]
fn screen_scrolls_from_the_last_row_and_a_bare_cup_goes_home() {
    let parked = "\n".repeat(60);
    let screen = Screen::replay(&format!("{parked}[pre]\r\n"));
    assert_eq!(
        screen.line(PTY_ROWS as usize - 2),
        "[pre]",
        "the newline scrolled it up a row"
    );
    assert_eq!(screen.next_write(), (PTY_ROWS as usize - 1, 0));

    let screen = Screen::replay(&format!("{parked}[pre]\u{1b}[H"));
    assert_eq!(screen.next_write(), (0, 0));
}

#[test]
fn screen_defers_the_wrap_from_the_last_column() {
    let full = "x".repeat(PTY_COLS as usize);
    let screen = Screen::replay(&full);
    assert_eq!(screen.line(0), full);
    assert_eq!(
        screen.next_write(),
        (1, 0),
        "the wrap is pending, not taken"
    );
    assert_eq!(screen.line(1), "");

    // What tells a deferred wrap from an eager one: a CR while the wrap is
    // pending returns to the START of the full row, and the next character
    // overwrites its first cell. An eager wrap would have put it on row 2.
    let screen = Screen::replay(&format!("{full}\rY"));
    assert!(screen.line(0).starts_with("Yx"), "{:?}", screen.line(0));
    assert_eq!(screen.next_write(), (0, 1));
}

#[test]
fn stripped_text_and_the_screen_end_an_escape_at_the_same_byte() {
    // A CSI ends on any final byte in @..~ (here `~` and a letter), a charset
    // designation takes two bytes after ESC, an OSC runs to BEL or to ST, and
    // any other escape is one byte.
    assert_eq!(
        strip_escapes(
            "a\u{1b}[3~b\u{1b}[1;31mc\u{1b}(Bd\u{1b}]0;title\u{7}e\u{1b}]0;t\u{1b}\\f\u{1b}=g\r\n"
        ),
        "abcdefg\n"
    );
    // A sequence the output stops inside of swallows nothing that came before.
    assert_eq!(strip_escapes("done\u{1b}[12"), "done");
    assert_eq!(strip_escapes("done\u{1b}"), "done");

    // The screen reads the same sequences as the same amount of non-text.
    let raw = "a\u{1b}[1;31mb\u{1b}(Bc\u{1b}]0;title\u{7}d\u{1b}]0;t\u{1b}\\e\u{1b}=f";
    assert_eq!(Screen::replay(raw).line(0), strip_escapes(raw));
    assert_eq!(strip_escapes(raw), "abcdef");
}

#[test]
#[should_panic(expected = "does not model CSI")]
fn screen_refuses_a_private_mode_that_changes_the_screen() {
    // The alternate screen: honouring it would mean a second grid.
    Screen::replay("\u{1b}[?25l\u{1b}[?1049h");
}

#[test]
#[should_panic(expected = "does not model CSI")]
fn screen_refuses_a_sequence_it_does_not_model() {
    // DECSTBM: a scroll region would change what a newline does.
    Screen::replay("\u{1b}[5;10r");
}

#[test]
fn written_right_after_follows_the_cursor_through_moves_and_scrolls() {
    let parked = "\n".repeat(60);
    let last = PTY_ROWS;
    // Nothing between the markers.
    assert_eq!(written_right_after("[raw][off]", "[raw]", "[off]"), Ok(()));
    // A newline, then a move straight back.
    assert_eq!(
        written_right_after("[pre]\r\n\u{1b}[1;6H[post]", "[pre]", "[post]"),
        Ok(())
    );
    // On the last row the newline scrolls, so "straight back" is a row up.
    let scrolled_back = format!("{parked}[pre]\r\n\u{1b}[{};6H[post]", last - 1);
    assert_eq!(
        written_right_after(&scrolled_back, "[pre]", "[post]"),
        Ok(())
    );
    // The same move without allowing for the scroll lands on the blank row.
    let not_stepped_up = format!("{parked}[pre]\r\n\u{1b}[{last};6H[post]");
    assert!(written_right_after(&not_stepped_up, "[pre]", "[post]").is_err());
    // No restore at all: the next line.
    let not_restored = format!("{parked}[pre]\r\n[post]");
    assert!(written_right_after(&not_restored, "[pre]", "[post]").is_err());
    // The raw -> cooked regression this file guards, as measured: the cursor
    // put back a row too high from the last row.
    let moved_up = format!(
        "{parked}[raw]\u{1b}[?25l\u{1b}[{};6H\u{1b}[?25h[off]",
        last - 1
    );
    let err = written_right_after(&moved_up, "[raw]", "[off]").unwrap_err();
    assert!(err.contains(&format!("row {}", last - 1)), "{err}");
    // A repaint that homes the cursor and redraws, then puts it back: fine.
    assert_eq!(
        written_right_after(
            "[raw]\u{1b}[H\u{1b}[2J[raw]\u{1b}[1;6H[off]",
            "[raw]",
            "[off]"
        ),
        Ok(())
    );
}

/// The harness itself: a pseudoconsole that paints nothing would make
/// every assertion below vacuous, so prove it carries output first.
#[test]
fn the_pseudoconsole_harness_carries_child_output() {
    let pty = ConPty::spawn_command("cmd.exe /c echo HARNESS_OK");
    pty.wait_for("HARNESS_OK");
    assert_eq!(pty.wait_exit(), 0);
}

/// A read is pending in COOKED mode when the TUI goes raw: the keystroke
/// must arrive without Enter, and the line the cancel discarded must not
/// be delivered as data.
#[test]
fn raw_mode_after_a_prompt_delivers_a_keystroke_without_enter() {
    let script = write_temp(
        "conpty_raw.mjs",
        r#"
import * as readline from 'node:readline/promises';
const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
const answer = await rl.question('name? ');
rl.close();
console.log('[answer ' + JSON.stringify(answer) + ']');
// The Readable refills after every push, so by now a COOKED read is blocked
// in the console -- the shape a TUI started after a prompt has.
await new Promise((r) => setTimeout(r, 300));
process.stdin.setRawMode(true);
process.stdin.resume();
console.log('[raw on isRaw=' + process.stdin.isRaw + ' isTTY=' + process.stdin.isTTY + ']');
const keys = [];
process.stdin.on('data', (d) => {
  const chunk = d.toString();
  // The harness sends no CR or LF after the answer, so one arriving here can
  // only be the line the cancel was meant to discard. Say so at once, rather
  // than leaving the harness to time out on a key log that can never match.
  if (chunk.includes('\r') || chunk.includes('\n')) {
    console.log('[LEAK ' + JSON.stringify(chunk) + ']');
    process.exit(3);
  }
  keys.push(chunk);
  console.log('[keys ' + JSON.stringify(keys) + ']');
  if (keys.length === 2) process.exit(0);
});
"#,
    );
    let mut pty = ConPty::spawn(&script);
    // The console renders the prompt trailing space as a cursor move, so
    // the stripped text ends at the "?".
    pty.wait_for("name?");
    pty.send(b"bob\r");
    pty.wait_for("[answer \"bob\"]");
    // Load-bearing: if the child ever failed to go raw, every
    // assertion below would pass for the wrong reason.
    pty.wait_for("[raw on isRaw=true");

    // ONE byte, no Enter. Before the cancel landed, this produced nothing
    // until the user pressed Enter.
    pty.send(b"h");
    let text = pty.wait_until("the first key log, or a leak", |text| {
        text.contains("[keys [\"h\"]]") || text.contains("[LEAK")
    });
    assert!(
        !text.contains("[LEAK"),
        "the line the cancel discarded was delivered as data: {text:?}"
    );
    pty.send(b"i");
    pty.wait_for("[keys [\"h\",\"i\"]]");
    assert_eq!(pty.wait_exit(), 0);
}

/// Going raw with a COOKED read pending, on the buffer's LAST ROW. The
/// synthetic Enter that cancels the read is echoed as a newline, which
/// scrolls the buffer; the cursor restore has to put the next write right
/// back after the text that was on screen -- a row above where the cursor
/// was saved, since that text scrolled up with everything else.
///
/// Both halves of the restore are gated here. Skip `restore_cursor` and the
/// next write starts the fresh line under `[pre]`; skip the scroll step-up in
/// `SavedCursor::restore_target` and it lands at the right column of that
/// blank line.
#[test]
fn going_raw_on_the_last_row_puts_the_cursor_back_after_the_prompt() {
    let script = write_temp(
        "conpty_cooked_to_raw_last_row.mjs",
        r#"
import * as readline from 'node:readline/promises';
// Park the cursor on the buffer's last row: more newlines than it has rows.
process.stdout.write('\n'.repeat(60));
const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
await rl.question('name? ');
rl.close();
process.stdout.write('[pre]');
// The Readable refilled after the answer, so a COOKED read is blocked in the
// console by now: the read the switch has to cancel.
await new Promise((r) => setTimeout(r, 300));
process.stdin.setRawMode(true);
process.stdout.write('[post]');
setTimeout(() => process.exit(0), 200);
"#,
    );
    let mut pty = ConPty::spawn(&script);
    pty.wait_for("name?");
    pty.send(b"bob\r");
    pty.wait_for("[post]");
    assert_eq!(pty.wait_exit(), 0);
    pty.assert_written_right_after("[pre]", "[post]");
}

/// A raw read pending across the switch back to cooked mode must not eat
/// the first keystroke of the next prompt.
///
/// The answer alone does not prove it: the bytes reach the JS stream
/// either way, so a raw read that swallows the whole of `yes\r` still
/// hands readline "yes". What a swallowed keystroke costs is the
/// CONSOLE's echo -- oam's readline does no echoing of its own, it
/// relies on ENABLE_ECHO_INPUT -- so an un-cancelled raw read shows up as
/// the answer missing from the screen. Both are asserted; the echo is the
/// one that discriminates.
#[test]
fn returning_to_cooked_mode_does_not_eat_the_next_answer() {
    let script = write_temp(
        "conpty_raw_to_cooked.mjs",
        r#"
import * as readline from 'node:readline/promises';
process.stdin.setRawMode(true);
process.stdin.resume();
const seen = [];
const onKey = (d) => seen.push(d.toString());
process.stdin.on('data', onKey);
process.stdout.write('[raw]');
// Wait for the harness's 'q'. A RAW read is pending again the moment this
// chunk is pushed -- node's Readable refills after every push -- which is
// the read the switch below has to cancel.
await new Promise((resolve) => {
  const check = () => (seen.join('').includes('q') ? resolve() : setTimeout(check, 20));
  check();
});
process.stdin.removeListener('data', onKey);
process.stdin.setRawMode(false);
const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
const answer = await rl.question('again? ');
rl.close();
console.log('[again=' + JSON.stringify(answer) + ']');
process.exit(0);
"#,
    );
    let mut pty = ConPty::spawn(&script);
    pty.wait_for("[raw]");
    pty.send(b"q");
    pty.wait_for("again?");
    pty.send(b"yes\r");
    let text = pty.wait_until("the answer line", |text| {
        text.split("[again=")
            .nth(1)
            .is_some_and(|rest| rest.contains("\"]"))
    });
    assert!(
        text.contains("[again=\"yes\"]"),
        "readline must get the whole answer: {text:?}"
    );
    assert_eq!(pty.wait_exit(), 0);
    // Read the echo off the replayed screen, where an overwrite is an
    // overwrite; the escape-stripped text would read it as more text.
    let screen = pty.screen_before("[again=");
    let prompt = (0..screen.rows())
        .map(|row| screen.line(row))
        .find(|line| line.contains("again?"))
        .unwrap_or_else(|| panic!("no prompt on screen:\n{}", screen.dump()));
    assert!(
        prompt.ends_with("again? yes"),
        "the console must echo the whole answer -- a raw read left pending across \
         the switch swallows keystrokes un-echoed. The prompt row reads {prompt:?}; \
         the screen:\n{}",
        screen.dump()
    );
}

/// Leaving raw mode with a raw read pending must not move the cursor: a
/// raw read echoes nothing, so there is nothing to undo.
///
/// The cursor is parked on the buffer's LAST ROW on purpose, because that
/// is where a raw read wrongly treated as a line read gives itself away. A
/// restore saved for an Enter believed to scroll steps up a row only from the
/// last row (`SavedCursor::restore_target`); anywhere else it writes the
/// position the cursor already has, conhost paints nothing, and the
/// assertion passes whatever the code does. That is how this test read
/// before it parked the cursor here: dropping the pre-flip-mode gate in
/// `plan_console_switch`, so that every switch used `EnterEcho::Newline`,
/// left it green. (libuv only does that for a pending LINE read; a raw read
/// it cancels with a focus event and no cursor restore.)
#[test]
fn leaving_raw_mode_on_the_last_row_does_not_move_the_cursor() {
    let script = write_temp(
        "conpty_raw_off.mjs",
        r#"
// Park the cursor on the buffer's last row: more newlines than it has rows.
process.stdout.write('\n'.repeat(60));
process.stdin.setRawMode(true);
process.stdin.resume();
process.stdin.on('data', () => {});
process.stdout.write('[raw]');
// A raw read is pending by now (the stream refills after every push).
setTimeout(() => {
  process.stdin.setRawMode(false);
  process.stdout.write('[off]');
  setTimeout(() => process.exit(0), 200);
}, 500);
"#,
    );
    let pty = ConPty::spawn(&script);
    pty.wait_for("[raw]");
    pty.wait_for("[off]");
    assert_eq!(pty.wait_exit(), 0);
    pty.assert_written_right_after("[raw]", "[off]");
}

/// Text to a REAL console goes through WriteConsoleW as UTF-16, the way
/// node (libuv) and std write it: WriteFile would hand the console UTF-8
/// bytes to read in its code page, and "h\u{e9}llo \u{2014}" comes out as
/// mojibake (`\u{393}\u{c7}\u{f6}` for the dash) on the CP437 a fresh console
/// has. What `op_stdout_write` -> `win_console_write` has to get right on
/// the way:
///
/// - a character cut between two writes (`Buffer` halves of "\u{20ac}") is
///   carried and completed by the next write, never replaced;
/// - an invalid byte is one U+FFFD, and decoding goes on past it;
/// - a payload over libuv's 8192-unit WriteConsoleW chunk is chunked, and
///   an astral character (a surrogate pair) on the boundary moves whole to
///   the next chunk rather than leaving a lone high surrogate on this one.
///
/// The decoder and the chunking are unit-tested in node_ops.rs; this is the
/// same text through the real console, read back off the pseudoconsole.
#[test]
fn console_text_is_utf16_with_cut_characters_carried_and_bad_bytes_replaced() {
    let script = write_temp(
        "conpty_text.mjs",
        r"
// U+20AC is e2 82 ac: the first two bytes in one write, the last in the next.
process.stdout.write(Buffer.from([0xe2, 0x82]));
process.stdout.write(Buffer.from([0xac, 0x21]));
process.stdout.write('h\u{e9}llo \u{2014} \u{2713} \u{4e2d}\u{6587}\n');
// '[' ff ']': a byte no UTF-8 sequence starts with.
process.stdout.write(Buffer.from([0x5b, 0xff, 0x5d]));
// 8191 units, then U+1F600 (two units, straddling the 8192 boundary), then
// more: over one WriteConsoleW chunk.
process.stdout.write('a'.repeat(8191) + '\u{1F600}' + 'b'.repeat(100) + '[END]');
console.log('[done]');
",
    );
    let pty = ConPty::spawn(&script);
    let text = pty.wait_for("[done]");
    assert_eq!(pty.wait_exit(), 0);
    for expected in [
        "\u{20ac}!",
        "h\u{e9}llo \u{2014} \u{2713}",
        "\u{4e2d}\u{6587}",
        "[\u{fffd}]",
        "\u{1f600}",
        "[END]",
    ] {
        assert!(
            text.contains(expected),
            "the console shows {expected:?}: {text:?}"
        );
    }
    assert!(
        !text.contains("\u{393}\u{c7}"),
        "no mojibake (UTF-8 read as CP437): {text:?}"
    );
}

/// #331: `fstat` of a console opened by name answers as node's does. A
/// console handle libuv can see is one -- which takes read access -- is a
/// character device; one opened to write only is, to libuv, a file whose
/// information it asks for and a console has none of: `EISDIR`, syscall
/// `fstat`. NUL answers either way. Measured against node v22.22.2 in a
/// console; the opens themselves are conformance case 394's.
///
/// #379: `tty.isatty` of each descriptor agrees with that `fstat` -- true for
/// a console libuv can read the mode of, false for one opened write-only and
/// for NUL -- and, asked again once the descriptor is closed, is false
/// without throwing.
#[test]
fn fstat_of_a_console_opened_by_name_answers_as_node() {
    let script = write_temp(
        "conpty_console_fstat.mjs",
        r#"
import fs from 'node:fs';
import tty from 'node:tty';
const rows = [];
for (const [name, flag] of [
  ['\\\\.\\CON', 'w'], ['\\\\.\\CON', 'r'],
  ['\\\\.\\CONOUT$', 'w'], ['\\\\.\\CONOUT$', 'a'], ['\\\\.\\CONOUT$', 'r+'], ['\\\\.\\CONOUT$', 'r'],
  ['\\\\.\\CONIN$', 'r'], ['\\\\.\\CONIN$', 'r+'], ['\\\\.\\CONIN$', 'w'],
  ['\\\\.\\NUL', 'w'], ['\\\\.\\NUL', 'r'],
]) {
  const fd = fs.openSync(name, flag);
  let row;
  try {
    const s = fs.fstatSync(fd);
    row = `chr ${s.mode.toString(8)}`;
  } catch (e) {
    row = `${e.code} ${e.syscall}`;
  }
  const atty = tty.isatty(fd);
  fs.closeSync(fd);
  rows.push(`${name.slice(4)} ${flag}: ${row} ${atty}/${tty.isatty(fd)}`);
}
// One row per line, each far short of the console's 120 columns: the match
// below must not depend on how the pseudoconsole renders a wrapped line.
for (const row of rows) console.log('[fstat ' + row + ']');
console.log('[fstat rows ' + rows.length + ']');
"#,
    );
    let pty = ConPty::spawn(&script);
    for row in [
        "CON w: EISDIR fstat false/false",
        "CON r: chr 20000 true/false",
        "CONOUT$ w: EISDIR fstat false/false",
        "CONOUT$ a: EISDIR fstat false/false",
        "CONOUT$ r+: chr 20000 true/false",
        "CONOUT$ r: chr 20000 true/false",
        "CONIN$ r: chr 20000 true/false",
        "CONIN$ r+: chr 20000 true/false",
        "CONIN$ w: EISDIR fstat false/false",
        "NUL w: chr 20666 false/false",
        "NUL r: chr 20666 false/false",
    ] {
        pty.wait_for(&format!("[fstat {row}]"));
    }
    pty.wait_for("[fstat rows 11]");
    assert_eq!(pty.wait_exit(), 0);
}

/// #391: on a terminal, the stdio streams are node's tty classes and a
/// program can make its own over the console. The values are node v22.22.2's
/// in this same pseudoconsole: stdout, stderr and stdin are instances (and
/// `instanceof net.Socket`), isTTY is the prototype's on a WriteStream and
/// an own property on a ReadStream, columns x rows is the console's 120x40,
/// a WriteStream made over the console input has no size, and a stream made
/// by the constructor carries no `fd` -- node's stdio adds that. A console
/// opened by name is a terminal of the console's size (oam's descriptor for it
/// is a table number, never the OS's), a write honours its encoding, and
/// stdout's 'resize' watch adds no listeners a program can see.
#[test]
fn stdio_on_a_console_are_the_tty_stream_classes() {
    let script = write_temp(
        "conpty_tty_classes.mjs",
        r"
import tty from 'node:tty';
import net from 'node:net';
import fs from 'node:fs';
const so = process.stdout, se = process.stderr, si = process.stdin;
const w = new tty.WriteStream(1);
const r = tty.ReadStream(0);
const rows = [
  so instanceof tty.WriteStream, se instanceof tty.WriteStream, si instanceof tty.ReadStream,
  so instanceof net.Socket, si instanceof net.Socket,
  so.isTTY, Object.hasOwn(so, 'isTTY'), Object.hasOwn(si, 'isTTY'), si.isRaw,
  so.fd, se.fd, si.fd, so._isStdio, so.destroySoon === so.destroy,
  so.columns + 'x' + so.rows, so.getWindowSize().join('x'), w.columns + 'x' + w.rows,
  w.fd, r.fd, r.isRaw, typeof new tty.WriteStream(0).columns,
  tty.isatty(0), tty.isatty(1), tty.isatty(2),
  so.hasColors(256, {}) === so.getColorDepth({}) >= 8,
];
// Two lines, each short of the console's 120 columns: a wrapped line would
// not match.
console.log('[tty ' + rows.slice(0, 14).join(',') + ']');
console.log('[size ' + rows.slice(14).join(',') + ']');
const fd = fs.openSync('\\\\.\\CONOUT$', 'r+');
const c = new tty.WriteStream(fd);
c.write('5b6865785d0a', 'hex');
c.write('W2Jhc2U2NF0K', 'base64');
so.on('resize', () => {});
console.log('[named ' + [
  tty.isatty(fd), c.columns + 'x' + c.rows, c.getWindowSize().join('x'),
  so.listenerCount('newListener'), so.listenerCount('removeListener'),
  so.listenerCount('resize'),
  // node's carry an internal 'end' listener oam's do not (docs entry 56).
  new tty.WriteStream(1).eventNames().filter((name) => name !== 'end').length,
].join(',') + ']');
",
    );
    let pty = ConPty::spawn(&script);
    pty.wait_for("[tty true,true,true,true,true,true,false,true,false,1,2,0,true,true]");
    pty.wait_for("[size 120x40,120x40,120x40,,,false,undefined,true,true,true,true]");
    pty.wait_for("[hex]");
    pty.wait_for("[base64]");
    pty.wait_for("[named true,120x40,120x40,0,0,1,0]");
    assert_eq!(pty.wait_exit(), 0);
}

/// #381: `new tty.WriteStream(fd)` and `new tty.ReadStream(fd)` over a
/// console opened by name ask what libuv's `uv_tty_init` asks, in its order:
/// a console input buffer that answers GetNumberOfConsoleInputEvents (read
/// access) is taken at once; anything else must answer
/// GetConsoleScreenBufferInfo (read access) and then GetConsoleCursorInfo,
/// which a screen buffer opened without write access fails. A refusal is
/// `ERR_TTY_INIT_FAILED` with the failing call's errno: EPERM for
/// ERROR_ACCESS_DENIED (a console the open's access does not let libuv use),
/// EBADF for ERROR_INVALID_HANDLE (NUL, no console at all). So a console that
/// IS a terminal to `isatty` -- CONOUT$ opened `r` or `a+` -- can still be
/// refused. Every row is node v22.22.2's in this same pseudoconsole; the two
/// constructors answer alike, and a mismatch between them prints as one.
#[test]
fn tty_streams_over_a_console_opened_by_name_init_as_node() {
    let script = write_temp(
        "conpty_tty_init.mjs",
        r#"
import fs from 'node:fs';
import tty from 'node:tty';
import net from 'node:net';
const verdict = (C, fd) => {
  try {
    new C(fd);
    return 'ok';
  } catch (e) {
    return e.code === 'ERR_TTY_INIT_FAILED' ? e.info.code : `${e.code}?`;
  }
};
for (const name of ['CON', 'CONOUT$', 'CONIN$', 'NUL']) {
  const row = [];
  for (const flag of ['r', 'r+', 'rs+', 'w', 'w+', 'a', 'a+', 'as+']) {
    let fd;
    try {
      fd = fs.openSync('\\\\.\\' + name, flag);
    } catch (e) {
      row.push(`${flag}=${e.code}`);
      continue;
    }
    const w = verdict(tty.WriteStream, fd);
    const r = verdict(tty.ReadStream, fd);
    row.push(`${flag}=${tty.isatty(fd) ? 'T' : 'F'}:${w === r ? w : `W${w}/R${r}`}`);
    fs.closeSync(fd);
  }
  console.log(`[init ${name} ${row.join(' ')}]`);
}
// The whole error, for an EPERM and an EBADF refusal.
for (const [name, flag] of [['CONOUT$', 'r'], ['NUL', 'r+']]) {
  const fd = fs.openSync('\\\\.\\' + name, flag);
  try {
    new tty.WriteStream(fd);
  } catch (e) {
    console.log(`[error ${[e.name, e.code, e.syscall, e.errno, e.info.code, e.info.errno, e.info.syscall].join(',')}]`);
    console.log(`[message ${e.message}]`);
  }
  fs.closeSync(fd);
}
// node's net.Socket shape for a console it takes: a screen buffer has a
// size, an input buffer none.
const shape = (s) => [
  s instanceof net.Socket, s.isTTY, s.columns + 'x' + s.rows,
  s.getWindowSize ? s.getWindowSize().join('x') : '-',
  s.getColorDepth ? typeof s.getColorDepth() : '-', s.isRaw, typeof s.setRawMode,
].join(',');
for (const [name, flag] of [['CONOUT$', 'r+'], ['CONIN$', 'r']]) {
  const fd = fs.openSync('\\\\.\\' + name, flag);
  console.log(`[shape ${name} W ${shape(new tty.WriteStream(fd))} R ${shape(new tty.ReadStream(fd))}]`);
  fs.closeSync(fd);
  // A descriptor that is closed is no terminal, and asking does not throw.
  console.log(`[closed ${name} ${tty.isatty(fd)}]`);
}
"#,
    );
    let pty = ConPty::spawn(&script);
    pty.wait_for(
        "[init CON r=T:ok r+=EINVAL rs+=EINVAL w=F:EPERM w+=EINVAL a=EINVAL a+=T:ok as+=T:ok]",
    );
    pty.wait_for(
        "[init CONOUT$ r=T:EPERM r+=T:ok rs+=T:ok w=F:EPERM w+=T:ok a=F:EPERM a+=T:EPERM as+=T:EPERM]",
    );
    pty.wait_for(
        "[init CONIN$ r=T:ok r+=T:ok rs+=T:ok w=F:EPERM w+=T:ok a=F:EPERM a+=T:ok as+=T:ok]",
    );
    pty.wait_for(
        "[init NUL r=F:EBADF r+=F:EBADF rs+=F:EBADF w=F:EBADF w+=F:EBADF a=F:EBADF a+=F:EBADF as+=F:EBADF]",
    );
    pty.wait_for(
        "[error SystemError,ERR_TTY_INIT_FAILED,uv_tty_init,-4048,EPERM,-4048,uv_tty_init]",
    );
    pty.wait_for(
        "[message TTY initialization failed: uv_tty_init returned EPERM (operation not permitted)]",
    );
    pty.wait_for(
        "[error SystemError,ERR_TTY_INIT_FAILED,uv_tty_init,-4083,EBADF,-4083,uv_tty_init]",
    );
    pty.wait_for(
        "[message TTY initialization failed: uv_tty_init returned EBADF (bad file descriptor)]",
    );
    pty.wait_for(
        "[shape CONOUT$ W true,true,120x40,120x40,number,,undefined R true,true,undefinedxundefined,-,-,false,function]",
    );
    pty.wait_for("[closed CONOUT$ false]");
    pty.wait_for(
        "[shape CONIN$ W true,true,undefinedxundefined,x,number,,undefined R true,true,undefinedxundefined,-,-,false,function]",
    );
    pty.wait_for("[closed CONIN$ false]");
    assert_eq!(pty.wait_exit(), 0);
}
