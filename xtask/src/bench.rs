//! `cargo xtask bench`: micro-benchmark harness for the oam JS runtime.
//!
//! Eleven benchmark cases measure different layers of the stack:
//!   1. cold-start             -- process start to exit on a trivial script
//!   2. url-parse              -- URL constructor throughput (10k parses)
//!   3. http-throughput        -- node:http + fetch loopback (200 req)
//!   4. http-keepalive-latency -- per-request ms of small fetches on one pooled connection
//!   5. fs-read                -- fs.readFileSync hot-loop (1000 reads of 4KB)
//!   6. json-parse             -- JSON.parse + JSON.stringify (1000 round-trips)
//!   7. crypto-hash            -- SHA-256 hash of 64KB (1000 iterations)
//!   8. mcp-cold-start         -- process spawn to first MCP initialize response
//!   9. mcp-idle-rss           -- RSS (MB) after initialize, server idle
//!  10. mcp-first-call-latency -- tools/call round-trip on warm server
//!  11. ts-cold-start          -- 20-module TypeScript graph load, per cache state
//!
//! With `--compare`, the same scripts run under every runtime found on
//! PATH (node, bun, deno) and the harness reports a comparison table. The
//! mcp-* cases additionally carry an `oam_sdk` row -- the same oam binary
//! running the `@modelcontextprotocol/sdk` server instead of the built-in
//! `oam:mcp` -- so "oam is fast because of `oam:mcp`" and "the oam runtime is
//! fast" can be told apart.
//!
//! A `--compare` run refuses a node/bun whose version is not the one pinned in
//! `.node-version` / `.bun-version` (`OAM_ALLOW_VERSION_MISMATCH=1` downgrades
//! that to a warning); the pinned runtimes are what the columns are published
//! as.
//!
//! With `--case <name>` (repeatable) only those cases run, and their rows are
//! MERGED into the committed files rather than replacing them: the header
//! stamp keeps describing the last full run, each re-measured row carries its
//! own commit, and `ts-cold-start` -- which has its own section because it
//! publishes several rows per runtime -- carries its own stamp.
//!
//! Outputs: bench/results.json (machine) and BENCHMARKS.md (human),
//! both COMMITTED -- the receipt is in the repo.
//!
//! Environment: `BENCH_HARDWARE_CLASS` is optional free text naming the class
//! of machine (a CPU model, "M-series laptop"), recorded as `hardware_class`
//! in the JSON and printed on the BENCHMARKS.md stamp line. Unset, the field
//! reads `unknown` and the stamp line omits it. Both files are public: name a
//! class of hardware, never a host.

use crate::conformance::{
    capture_version, ensure_oam_built, git_short_commit, repo_root, run_with_timeout,
};

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ config

// Sample counts: how many times each case is run, with the MEDIAN published.
//
// These were 10 / 5 / 3 and that was too few to publish. Three runs of
// UNCHANGED code disagreed by up to 40%, and each one was an outlier somewhere
// different -- `f096b5d` on cold-start (node 168.84ms against ~113ms in the runs
// either side), `acec008` on crypto-hash (node 292.29ms against ~205ms). Node's
// binary was byte-identical across all three, so every bit of that spread was
// sampling noise being published as measurement, and it made the tables look
// like oam had regressed when nothing about oam had changed.
//
// The cold-start figures in that paragraph are coarser than they look: until
// `run_to_exit` replaced it, cold-start was timed around `run_with_timeout`,
// whose exit check sleeps 50 ms between polls, so every sample was rounded up
// to the next poll. ~113 and 168.84 are two and three polls: node's exit did
// land in a later poll window on `f096b5d`, but the true gap could be anything
// from almost nothing to about 100 ms, so "50%" is a poll count, not a measured
// swing. The crypto-hash pair is script-timed and stands as measured.
//
// Raising the constants does not re-measure anything: rows in the committed
// `bench/results.json` whose `iterations` is below these were taken at the old
// counts, and stay so until a full run on a quiet box replaces them.
//
// A median over n=5 is not a stable statistic. n=15 costs about 3x the wall
// clock on a run that already takes minutes, which is cheap for a number that
// goes in the README and gets quoted at people. Raise these before trusting a
// tighter comparison, not after.
//
// Load still matters more than n: do not measure on a busy machine. The
// interleaving in `run_timed_case_interleaved`, `run_mcp_case_interleaved` and
// `run_ts_cold_start` protects the RATIOS of the cases that go through them
// from uniform drift, but nothing protects the absolutes from a test suite
// running alongside -- and `cold-start`, the one remaining
// `BLOCK_SAMPLED_CASES` entry, is not interleaved at all, so not even its ratio
// is protected.
const COLD_START_ITERS: usize = 20;
const TIMED_ITERS: usize = 15;
const HTTP_ITERS: usize = 10;
/// Per-sample, not per-case -- each sample is its own process spawn.
const CASE_TIMEOUT: Duration = Duration::from_secs(120);

/// Every case, in the order the tables print them. `--case` names come from
/// this list and nowhere else.
const CASE_NAMES: [&str; 11] = [
    "cold-start",
    "url-parse",
    "http-throughput",
    "http-keepalive-latency",
    "fs-read",
    "json-parse",
    "crypto-hash",
    "mcp-cold-start",
    "mcp-idle-rss",
    "mcp-first-call-latency",
    TS_CASE,
];
/// The one case that does not fit the main table (several rows per runtime),
/// so it gets its own section in both output files.
const TS_CASE: &str = "ts-cold-start";

/// The cases that share the main `case x runtime` table.
fn main_cases() -> impl Iterator<Item = &'static str> {
    CASE_NAMES.iter().copied().filter(|c| *c != TS_CASE)
}

/// The cases whose scripts time themselves inside the runtime under test and
/// print the figure (`run_timed_case_interleaved`). Spelled out rather than
/// derived as "everything not block-sampled": that derivation was right only
/// while the mcp-* cases were block-sampled, and would have listed them as
/// script-timed the moment they were interleaved.
const SCRIPT_TIMED_CASES: [&str; 6] = [
    "url-parse",
    "http-throughput",
    "http-keepalive-latency",
    "fs-read",
    "json-parse",
    "crypto-hash",
];

/// The harness-timed cases that drive an MCP server over stdio, sampled
/// ROUND-ROBIN across every participant (`run_mcp_case_interleaved`): one
/// sample per runtime per round, rather than one runtime's whole block before
/// the next runtime starts.
const MCP_CASES: [&str; 3] = ["mcp-cold-start", "mcp-idle-rss", "mcp-first-call-latency"];

/// The cases sampled in per-runtime BLOCKS: every sample of one runtime is
/// taken before the next runtime starts (`for rt in &runtimes` in `run`).
/// Every other case is interleaved, one sample per runtime per round
/// (`run_timed_case_interleaved`, `run_mcp_case_interleaved`,
/// `run_ts_cold_start`). The mcp-* trio used to be here too; it moved to
/// round-robin sampling so a load spike cannot land on one runtime's block.
///
/// The published "Reproducing this" text is generated from this list, so the
/// claim a reader sees about drift is the one the code keeps. It used to say
/// every case was interleaved.
const BLOCK_SAMPLED_CASES: [&str; 1] = ["cold-start"];

/// The one case whose figure is a memory reading rather than a time.
const RSS_CASE: &str = "mcp-idle-rss";

/// The version of `@modelcontextprotocol/sdk` the other runtimes' `mcp-*`
/// rows are measured with. Pinned, and stamped on those rows as `mcp_sdk`:
/// the install used to take whatever was current the day a box first ran
/// `--compare` and keep it forever, so two boxes published different
/// baselines under one label and neither output file said which.
const MCP_SDK_VERSION: &str = "1.29.0";

/// Whether a row was measured against the SDK server (every `mcp-*` case on
/// a runtime other than oam, which serves its built-in `oam:mcp`). The
/// `oam_sdk` row is the oam binary driving the SDK fixture, so it qualifies
/// too: `oam_sdk != "oam"`.
fn uses_sdk_server(case: &str, runtime: &str) -> bool {
    case.starts_with("mcp-") && runtime != "oam"
}

/// The extra participant measured on the mcp-* cases: the SAME oam binary,
/// running the `@modelcontextprotocol/sdk` server the node/bun rows use
/// instead of the built-in `oam:mcp`. It separates "oam's MCP module is fast"
/// from "the oam runtime is fast", and is never measured on any other case.
const OAM_SDK_RUNTIME: &str = "oam_sdk";

/// Resolve `--case` filters against `CASE_NAMES`, preserving table order. An
/// unknown name is an error rather than a silent no-op run: a typo that
/// measured nothing and then "merged" nothing would look like success.
fn select_cases(only: &[String]) -> Result<Vec<&'static str>> {
    if only.is_empty() {
        return Ok(CASE_NAMES.to_vec());
    }
    for name in only {
        if !CASE_NAMES.contains(&name.as_str()) {
            bail!(
                "unknown case `{name}` -- the cases are: {}",
                CASE_NAMES.join(", ")
            );
        }
    }
    Ok(CASE_NAMES
        .iter()
        .copied()
        .filter(|c| only.iter().any(|o| o == c))
        .collect())
}

// ----------------------------------------------------------------- runtime

#[derive(Clone)]
struct Runtime {
    name: String,
    exe: PathBuf,
    version: String,
}

impl Runtime {
    fn build_cmd(&self, script: &Path, extra_args: &[String]) -> Command {
        let mut cmd = Command::new(&self.exe);
        match self.name.as_str() {
            "oam" => {
                cmd.arg("run").arg(script).arg("--no-check");
                if !extra_args.is_empty() {
                    cmd.arg("--");
                    cmd.args(extra_args);
                }
            }
            "deno" => {
                cmd.arg("run").arg("--allow-all").arg(script);
                cmd.args(extra_args);
            }
            "bun" => {
                cmd.arg("run").arg(script);
                cmd.args(extra_args);
            }
            _ => {
                cmd.arg(script);
                cmd.args(extra_args);
            }
        }
        cmd
    }
}

/// Removes the staging directory when the benchmark run ends.
struct StagedBinary {
    dir: PathBuf,
}

impl Drop for StagedBinary {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Copy the just-built oam binary out of `target/`, then exec it once before
/// any timing starts.
///
/// WHY THIS EXISTS
/// `target/` is not a stable place to measure from. Its contents change
/// underneath a running benchmark: a concurrent `cargo build` -- another
/// terminal, an editor checking on save, a sibling agent -- replaces the binary
/// mid-run, and freshly-written bytes are cold where the installed `node.exe`
/// and `bun.exe` they are compared against are warm. The asymmetry lands
/// entirely on oam, the one binary under test.
///
/// CORRECTION, recorded because the first version of this comment was wrong.
/// It claimed an on-access scanner rescans build outputs on EVERY exec and
/// cited 306 ms from `target/` against 61 ms staged -- a 5.0x handicap. That
/// does NOT reproduce: the same interleaved comparison on a settled tree
/// measures 1.03x. The original numbers were taken while a concurrent session
/// was rebuilding oam, so each exec hit different bytes -- mtime and size both
/// moved during the run. It was a moving file, not a permanent per-exec scan.
/// (306 and 61 came from the cold-start timer of the time, which rounded each
/// sample up to its 50 ms exit poll: they are six polls against one, so the
/// ratio was never as exact as "5.0x" says.)
///
/// The mitigation is unchanged and still correct: a private copy is stable for
/// the duration of the run no matter what cargo does to `target/`. But it
/// defends against a moving target rather than a scanner, and the magnitude is
/// situational rather than a fixed 5x.
///
/// Staging disables nothing and needs no privileges. Where nothing is
/// rebuilding concurrently it is a file copy that changes no result.
///
/// KNOWN ASYMMETRY, and it favours oam. The pre-exec below absorbs a
/// first-execution cost -- notably an on-access malware scan of the image --
/// once, outside the timed loop. node and bun get no equivalent: they are
/// exec'd from their install directories on every iteration, so if a scanner is
/// scanning per exec, they pay it every time and oam does not. Measured on this
/// machine 2026-08-10 with McAfee on-access active: `node --version`, which
/// exits before node's own bootstrap, took 770-850ms against a historical
/// ~113ms cold-start (two of the old timer's 50 ms polls), while `cmd /c exit`
/// (small, in System32, trusted) stayed at 42ms. A run taken in that state reported oam at 0.04x node on
/// `mcp-cold-start` -- roughly an order of magnitude better than every
/// neighbouring run -- and was discarded rather than published.
///
/// So: `cold-start`, `mcp-cold-start` and `mcp-first-call-latency` are only
/// trustworthy on a machine with no per-exec scanning, and the in-process cases
/// (`url-parse`, `json-parse`, `crypto-hash`) are the ones that stay honest when
/// it is present -- they were within a few percent of the previous run in the
/// same discarded measurement. Sanity-check a spawn-bound result against the
/// others before believing it; if the compute cases match history and the spawn
/// cases moved by multiples, the machine moved, not the runtime.
///
/// Failure is non-fatal -- a bench run with a warning beats no bench run.
fn stage_for_benchmark(oam: &Path) -> Result<(PathBuf, StagedBinary)> {
    let file_name = oam
        .file_name()
        .context("oam binary path has no file name")?
        .to_owned();
    // PID-suffixed so two runs on one machine cannot collide.
    let dir = std::env::temp_dir().join(format!("oam-bench-stage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating staging dir {}", dir.display()))?;
    let staged = dir.join(file_name);
    // fs::copy carries permission bits, so the exec bit survives on unix.
    std::fs::copy(oam, &staged)
        .with_context(|| format!("copying {} to {}", oam.display(), staged.display()))?;
    // Absorb the one-time scan here, outside every measured iteration.
    let _ = Command::new(&staged)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok((staged, StagedBinary { dir }))
}

/// The runtimes `--compare` looks for on PATH, in column order. Each is both
/// the row name and the executable, and answers `--version`. The published
/// "Reproducing this" text lists them from here, so it cannot name fewer
/// than the harness measures (it once said "node and bun" beside deno rows).
const COMPARE_RUNTIMES: [&str; 3] = ["node", "bun", "deno"];

fn discover_runtimes(oam: PathBuf, oam_version: &str) -> Vec<Runtime> {
    let mut runtimes = vec![Runtime {
        name: "oam".to_string(),
        exe: oam,
        version: oam_version.to_string(),
    }];
    for name in COMPARE_RUNTIMES {
        if let Ok(path) = which(name) {
            let version = capture_version(&path, &["--version"]);
            runtimes.push(Runtime {
                name: name.to_string(),
                exe: path,
                version,
            });
        }
    }
    runtimes
}

/// The runtime version pins the bench enforces: the version manager files
/// at the repo root, and the spelling `capture_version` sees on that runtime.
const NODE_PIN_FILE: &str = crate::node_pin::PIN_FILE;
const BUN_PIN_FILE: &str = ".bun-version";
/// The env var that downgrades a version mismatch to a loud warning.
const ALLOW_VERSION_MISMATCH_ENV: &str = "OAM_ALLOW_VERSION_MISMATCH";

/// Normalise a runtime's `--version` output to the pin file's form: trimmed,
/// CR stripped, and one leading `v` removed. `node --version` prints
/// `v26.13.1` and `.node-version` pins `26.13.1`; `bun --version` prints bare
/// `1.4.5`. Both sides go through this, so the comparison is on the version
/// numbers, not on which runtime prefixes its output.
fn version_core(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed.strip_prefix('v').unwrap_or(trimmed).to_string()
}

/// Compare one runtime's reported version (already trimmed `--version` stdout)
/// against the version its pin file names (`pin_raw` is the FILE TEXT, parsed
/// with `crate::node_pin::parse_pin`). `None` when they agree or the runtime
/// was not found; `Some(message)` when the mismatch must be reported (the
/// caller warns and continues if `allow` is set, errors otherwise).
///
/// The comparison is on `version_core` of both sides: `v26.13.1` and
/// `26.13.1` are the same pin, and a pin file that does not parse as
/// MAJOR.MINOR.PATCH is an error in itself rather than a silent pass.
fn pin_mismatch(
    what: &str,
    pin_file: &str,
    pin_text: &str,
    found: Option<&str>,
) -> Result<Option<String>> {
    let Some(found) = found else {
        return Ok(None); // runtime absent (no --compare, or not installed)
    };
    let Some(pinned) = crate::node_pin::parse_pin(pin_text) else {
        bail!(
            "{pin_file} must hold exactly one MAJOR.MINOR.PATCH version, got {:?}",
            pin_text.chars().take(80).collect::<String>()
        );
    };
    let pinned_core = version_core(&pinned);
    let found_core = version_core(found);
    if pinned_core == found_core {
        return Ok(None);
    }
    let shown = pin_text.trim();
    Ok(Some(format!(
        "{what} on PATH is {found}, but {pin_file} pins {shown}. Put {what} {shown} first on \
         PATH (scripts/lib/{what}-pin.sh provisions the pinned {what}), or set \
         {ALLOW_VERSION_MISMATCH_ENV}=1 for an ad-hoc run against a different version."
    )))
}

/// Enforce the bench's runtime pins (`.node-version`, `.bun-version`) against
/// the runtimes `discover_runtimes` found. Absent runtimes are skipped: the
/// pins describe what a present runtime must be, not what must be installed.
fn enforce_runtime_pins(repo: &Path, runtimes: &[Runtime]) -> Result<()> {
    let allow = std::env::var(ALLOW_VERSION_MISMATCH_ENV)
        .map(|v| v == "1")
        .unwrap_or(false);
    for (what, pin_file) in [("node", NODE_PIN_FILE), ("bun", BUN_PIN_FILE)] {
        let Some(rt) = runtimes.iter().find(|r| r.name == what) else {
            continue;
        };
        let pin_path = repo.join(pin_file);
        let pin_text = std::fs::read_to_string(&pin_path).with_context(|| {
            format!(
                "{} is missing or unreadable -- it pins the {what} the bench compares against",
                pin_path.display()
            )
        })?;
        if let Some(message) = pin_mismatch(what, pin_file, &pin_text, Some(&rt.version))? {
            if allow {
                eprintln!("WARNING: {message}");
            } else {
                bail!("{message}");
            }
        }
    }
    Ok(())
}

/// Portable PATH lookup. The previous impl shelled out to `where`, which is
/// Windows-only -- on Unix it does not exist, so node/bun/deno were silently
/// dropped and `--compare` benchmarked oam alone. Walk PATH ourselves instead,
/// trying the Windows executable suffixes where applicable.
fn which(name: &str) -> Result<PathBuf> {
    let path_var = std::env::var_os("PATH").context("PATH is not set")?;
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    let found = which_in(name, &dirs, cfg!(windows))
        .with_context(|| format!("{name} not found on PATH"))?;
    // The one case where this lookup and the shell's disagree: say so, or the
    // figures are for a different install than `name` runs at the prompt.
    if let Some(wrapper) = shadowed_wrapper(name, &dirs, &found, cfg!(windows)) {
        println!(
            "  note: {name} resolves to {} though {} comes first on PATH (an image is preferred to a batch wrapper)",
            found.display(),
            wrapper.display()
        );
    }
    Ok(found)
}

/// The `.cmd` / `.bat` wrapper for `name` that [`which_in`] passed over on
/// its way to `found`: one in a directory EARLIER on PATH than the `.exe` it
/// chose, which is the one a shell would have run. `None` when the choice is
/// the first match anyway -- no wrapper before it, a wrapper beside it in the
/// same directory (where the shell's PATHEXT order picks the `.exe` too), or
/// off Windows.
fn shadowed_wrapper(name: &str, dirs: &[PathBuf], found: &Path, windows: bool) -> Option<PathBuf> {
    if !windows || is_batch_wrapper(found) {
        return None;
    }
    let chosen_dir = found.parent()?;
    for dir in dirs {
        if dir == chosen_dir {
            return None;
        }
        for ext in [".cmd", ".bat"] {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// `hardware_class` as the result file records it, from what
/// `BENCH_HARDWARE_CLASS` holds: the text, trimmed, or "unknown" when the
/// variable is unset, empty or only whitespace. `BENCH_HARDWARE_CLASS=` (set
/// to nothing, the usual way of clearing a variable for one command) used to
/// be recorded as "", which the stamp line then printed as a class.
fn hardware_class(raw: Option<&str>) -> String {
    match raw.map(str::trim) {
        Some(text) if !text.is_empty() => text.to_string(),
        _ => "unknown".to_string(),
    }
}

/// The lookup behind [`which`], with the directory list and the platform
/// passed in so the suffix order is testable.
///
/// On Windows the executable suffixes are tried BEFORE the bare name. An
/// npm-installed tool leaves both `bun` (an sh shim, for Git Bash) and
/// `bun.cmd` in one directory; the bare name is a shell script `Command`
/// cannot exec, so taking it first made that runtime fail every case.
///
/// A real image (`.exe`) ANYWHERE on PATH also beats a batch wrapper in an
/// earlier directory. `Command` runs a `.cmd` through `cmd.exe`, so the child
/// the harness holds is the wrapper, not the runtime: its PID is what
/// `mcp-idle-rss` would read, and its start-up is inside every spawn-timed
/// figure. A wrapper is still returned when it is all there is --
/// [`is_batch_wrapper`] is how the callers notice. (A launcher that is itself
/// an `.exe` and spawns the real runtime, as some version managers install,
/// cannot be told apart here; the recorded `exe` and version are the check.)
fn which_in(name: &str, dirs: &[PathBuf], windows: bool) -> Option<PathBuf> {
    if windows {
        for dir in dirs {
            let candidate = dir.join(format!("{name}.exe"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let exts: &[&str] = if windows {
        &[".cmd", ".bat", ""]
    } else {
        &[""]
    };
    for dir in dirs {
        for ext in exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Whether `exe` is a `.cmd` / `.bat`, which `Command` runs through `cmd.exe`
/// rather than as the runtime itself. See [`which_in`].
fn is_batch_wrapper(exe: &Path) -> bool {
    exe.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

// ------------------------------------------------------------ case runner

struct CaseResult {
    runtime: String,
    name: String,
    median: f64,
    min: f64,
    max: f64,
    p50: f64,
    p95: f64,
    p99: f64,
    unit: String,
    iterations: usize,
    warmup_iterations: usize,
    samples: Vec<f64>,
}

/// Returns (p50, min, max, p95, p99) from sorted samples.
fn stats(samples: &[f64]) -> (f64, f64, f64, f64, f64) {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = sorted.len();
    let p50 = if n.is_multiple_of(2) {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    } else {
        sorted[n / 2]
    };
    let p95 = sorted[((95.0 / 100.0 * n as f64).round() as usize).clamp(1, n) - 1];
    let p99 = sorted[((99.0 / 100.0 * n as f64).round() as usize).clamp(1, n) - 1];
    (p50, sorted[0], sorted[n - 1], p95, p99)
}

/// Sample every runtime for one case, INTERLEAVED: one iteration of each
/// runtime per round, round-robin, rather than one runtime's whole block
/// before the next runtime starts.
///
/// Why this matters more than it looks. Blocked sampling makes the comparison
/// hostage to whatever else the machine is doing: a load spike that lands
/// during runtime A's block inflates A's median and never touches B's, so the
/// ratio the table reports is drift, not a difference between the runtimes.
/// The failure is silent -- every individual timing is real, the run reports no
/// error, and the conclusion is simply wrong.
///
/// That is not hypothetical here. Measuring under contention on this project
/// produced three separate wrong conclusions in one session ("oam is a
/// cold-start regression", later a claimed 5.0x scanner penalty), each of which
/// took a deliberate re-measurement to overturn. Interleaving spreads any spike
/// across every runtime in the same round, so drift largely cancels in the
/// comparison instead of being attributed to one side.
///
/// A failing runtime is recorded and skipped for the remaining rounds rather
/// than aborting the case, so one broken runtime cannot destroy the others'
/// samples. `stage_for_benchmark` handles the orthogonal problem of the binary
/// being replaced mid-run.
fn run_timed_case_interleaved(
    case_name: &str,
    runtimes: &[Runtime],
    script: &Path,
    iters: usize,
    extra_args: &[String],
) -> Vec<(String, Result<CaseResult>)> {
    let mut samples: Vec<Vec<f64>> = vec![Vec::with_capacity(iters); runtimes.len()];
    let mut failed: Vec<Option<String>> = vec![None; runtimes.len()];

    // One line per case rather than per runtime: the rounds interleave, so
    // per-runtime progress lines would interleave too and read as noise.
    let names: Vec<&str> = runtimes.iter().map(|r| r.name.as_str()).collect();
    print!("  {case_name} [{}]: ", names.join(" "));
    let _ = std::io::Write::flush(&mut std::io::stdout());

    for i in 0..iters {
        for (idx, rt) in runtimes.iter().enumerate() {
            if failed[idx].is_some() {
                continue;
            }
            match sample_once(case_name, rt, script, extra_args, i) {
                Ok(v) => samples[idx].push(v),
                // `{e:#}`, as the ts and mcp paths keep it: the cause chain,
                // not just the outermost context (a spawn failure's OS error).
                Err(e) => failed[idx] = Some(format!("{e:#}")),
            }
        }
        print!(".");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
    println!(" done");

    runtimes
        .iter()
        .enumerate()
        .map(|(idx, rt)| {
            let name = rt.name.clone();
            if let Some(err) = &failed[idx] {
                return (name, Err(anyhow::anyhow!("{err}")));
            }
            let s = std::mem::take(&mut samples[idx]);
            let (p50, min, max, p95, p99) = stats(&s);
            (
                rt.name.clone(),
                Ok(CaseResult {
                    runtime: rt.name.clone(),
                    name: case_name.to_string(),
                    median: p50,
                    min,
                    max,
                    p50,
                    p95,
                    p99,
                    unit: "ms".to_string(),
                    iterations: s.len(),
                    warmup_iterations: 0,
                    samples: s,
                }),
            )
        })
        .collect()
}

/// One timed iteration. Split out of the sampling loop so the interleaved
/// driver can take a single sample per runtime per round.
fn sample_once(
    case_name: &str,
    rt: &Runtime,
    script: &Path,
    extra_args: &[String],
    i: usize,
) -> Result<f64> {
    let out = run_with_timeout(&mut rt.build_cmd(script, extra_args), CASE_TIMEOUT)?;
    if out.timed_out {
        bail!("{}/{case_name}: iteration {i} timed out", rt.name);
    }
    if out.code != 0 {
        bail!(
            "{}/{case_name}: iteration {i} exit {}; stderr: {}",
            rt.name,
            out.code,
            out.stderr.chars().take(200).collect::<String>()
        );
    }
    let v: serde_json::Value = serde_json::from_str(out.stdout.trim()).with_context(|| {
        format!(
            "{}/{case_name}: iter {i} parse failed: {}",
            rt.name,
            out.stdout.chars().take(100).collect::<String>()
        )
    })?;
    v["elapsed_ms"].as_f64().with_context(|| {
        format!(
            "{}/{case_name}: iter {i} printed no numeric elapsed_ms: {}",
            rt.name,
            out.stdout.chars().take(100).collect::<String>()
        )
    })
}

/// What `rows` record as `clock` on a cold-start row: the figure is spawn to
/// the instant the process's output pipes closed (`run_to_exit`). Rows
/// without it predate that timer and were rounded up to a 50 ms exit poll;
/// the generated legend says so when it finds one.
const COLD_START_CLOCK: &str = "pipe-close";

fn run_cold_start(rt: &Runtime, script: &Path) -> Result<CaseResult> {
    print!("  {}/cold-start: ", rt.name);
    let mut samples = Vec::with_capacity(COLD_START_ITERS);
    for i in 0..COLD_START_ITERS {
        // Not `run_with_timeout`: its exit check sleeps 50 ms between polls,
        // so a clock read after it returns rounds every sample up to the next
        // poll -- the committed figures sat at one, two and six polls.
        let ran = run_to_exit(&mut rt.build_cmd(script, &[]), CASE_TIMEOUT)
            .with_context(|| format!("{}/cold-start: iteration {i}", rt.name))?;
        if ran.code != 0 {
            bail!(
                "{}/cold-start: iteration {i} exit {}; stderr: {}",
                rt.name,
                ran.code,
                error_line(&ran.stderr)
            );
        }
        samples.push(ran.exited.as_secs_f64() * 1000.0);
        print!(".");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
    println!(" done");

    let (p50, min, max, p95, p99) = stats(&samples);
    Ok(CaseResult {
        runtime: rt.name.clone(),
        name: "cold-start".to_string(),
        median: p50,
        min,
        max,
        p50,
        p95,
        p99,
        unit: "ms".to_string(),
        iterations: COLD_START_ITERS,
        warmup_iterations: 0,
        samples,
    })
}

/// One MCP server process under measurement, driven over stdio.
///
/// Two things the mcp-* cases need on EVERY path, which is why they are a
/// type rather than inline code:
///
/// * a deadline on each response. Stdout is read on its own thread and the
///   lines arrive over a channel, so a server that starts but never answers
///   fails the sample after `CASE_TIMEOUT` instead of hanging the bench on a
///   blocking read;
/// * the child is killed and reaped when this drops, so an error return (a
///   timeout, a closed pipe, a failed write) cannot leave a server running.
///
/// Stdin stays open until drop: closing it is EOF, which a server may treat
/// as "no more input" and exit on before writing its response.
struct McpServer {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    /// Each non-empty stdout line, with the instant its read returned. The
    /// clock stops on the reader thread, so a figure carries no harness
    /// scheduling between the line landing and the main thread noticing.
    lines: std::sync::mpsc::Receiver<(Instant, String)>,
}

impl McpServer {
    fn spawn(mut cmd: Command) -> Result<Self> {
        use std::io::BufRead;

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().context("spawn MCP server")?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let (tx, lines) = std::sync::mpsc::channel();
        // Built before the pipes are checked, so the drop below reaps the
        // child if either is missing.
        let server = McpServer {
            child,
            stdin,
            lines,
        };
        if server.stdin.is_none() {
            bail!("mcp server stdin was not piped");
        }
        let stdout = stdout.context("mcp server stdout")?;
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    // EOF or a read error: dropping `tx` tells the receiver.
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let at = Instant::now();
                        if !line.trim().is_empty() && tx.send((at, line.clone())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(server)
    }

    /// Write one newline-terminated JSON-RPC message.
    fn send(&mut self, msg: &str) -> Result<()> {
        use std::io::Write;
        let stdin = self.stdin.as_mut().context("mcp server stdin")?;
        stdin.write_all(msg.as_bytes())?;
        stdin.flush()?;
        Ok(())
    }

    /// The instant the successful response to request `id` was read, or an
    /// error naming `what` when the server answers with an error, closes
    /// stdout first or does not answer within `timeout` (one deadline for the
    /// whole wait, however many unrelated lines arrive before it).
    ///
    /// The line is checked, not just counted. This used to stop the clock on
    /// ANY non-empty line, so an error reply (protocol version refused,
    /// unknown tool), a server-initiated notification or a log line on stdout
    /// was published as a successful round-trip.
    fn next_response(&self, id: u64, what: &str, timeout: Duration) -> Result<Instant> {
        use std::sync::mpsc::RecvTimeoutError;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok((at, line)) => match classify_rpc_line(&line, id) {
                    RpcLine::Answer => return Ok(at),
                    RpcLine::Unrelated => {}
                    RpcLine::Failed(why) => bail!("{what} was {why}"),
                },
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("server closed stdout before {what}")
                }
                Err(RecvTimeoutError::Timeout) => {
                    bail!("no {what} within {}s", timeout.as_secs())
                }
            }
        }
    }
}

/// What one stdout line is to a harness waiting on the response to one
/// request.
#[derive(Debug, PartialEq)]
enum RpcLine {
    /// The successful response to the request.
    Answer,
    /// Not the response: a notification, a request from the server, the
    /// response to some other id, or a line that is not JSON at all. The wait
    /// goes on.
    Unrelated,
    /// The response, and it reports a failure. Carries the reason.
    Failed(String),
}

/// Classify one stdout line against the JSON-RPC request `id`.
///
/// A message carrying `method` is a request or notification FROM the server,
/// whose ids are its own numbering and may collide with the harness's, so it
/// is never the response. A tool result with `isError: true` is a failure:
/// MCP reports a tool-level error inside a successful JSON-RPC `result`.
fn classify_rpc_line(line: &str, id: u64) -> RpcLine {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return RpcLine::Unrelated;
    };
    if msg.get("method").is_some() || msg.get("id").and_then(serde_json::Value::as_u64) != Some(id)
    {
        return RpcLine::Unrelated;
    }
    let quote = |v: &serde_json::Value| v.to_string().chars().take(200).collect::<String>();
    if let Some(error) = msg.get("error").filter(|e| !e.is_null()) {
        return RpcLine::Failed(format!("a JSON-RPC error: {}", quote(error)));
    }
    match msg.get("result") {
        None => RpcLine::Failed("a reply with neither `result` nor `error`".to_string()),
        Some(result) if result["isError"] == true => {
            RpcLine::Failed(format!("a tool error: {}", quote(result)))
        }
        Some(_) => RpcLine::Answer,
    }
}

impl Drop for McpServer {
    fn drop(&mut self) {
        // Close stdin first, then kill: the measurement is over either way.
        self.stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One MCP participant: a runtime, the server script it spawns (oam's own
/// `oam:mcp` fixture or the `@modelcontextprotocol/sdk` one), and the row name
/// its results are published under (the runtime's name, or `oam_sdk` for the
/// oam binary driving the SDK fixture).
struct McpParticipant<'a> {
    rt: &'a Runtime,
    row: String,
    script: PathBuf,
}

/// Pause between samples of an mcp-* case, per case: 100 ms for `mcp-idle-rss`
/// so the OS can reclaim a killed server's memory before the next spawn, 50 ms
/// for the two timed cases to let descriptors settle.
fn mcp_iter_sleep_ms(case_name: &str) -> u64 {
    if case_name == RSS_CASE { 100 } else { 50 }
}

// The JSON-RPC messages the mcp-* cases send. Built once per case rather than
// per sample; every participant and every round sends the same text.
fn mcp_init_msg() -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "clientInfo": { "name": "bench", "version": "0.0.1" },
            "capabilities": {}
        }
    })
    .to_string()
        + "\n"
}

/// MCP requires an `initialized` notification after the initialize response.
fn mcp_initialized_notif() -> String {
    serde_json::json!({
        "jsonrpc": "2.0", "method": "notifications/initialized"
    })
    .to_string()
        + "\n"
}

fn mcp_call_msg() -> String {
    serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "noop", "arguments": {} }
    })
    .to_string()
        + "\n"
}

/// One sample of one mcp-* case for one participant. `Err` names the
/// participant and the iteration; `Ok(None)` when the sample ran but produced
/// no figure to record (only `mcp-idle-rss` can: the OS refused an RSS read).
///
/// The three cases share this entry point so the interleaved driver has one
/// call site per round instead of a per-case match inside the loop.
fn mcp_sample_once(case_name: &str, p: &McpParticipant<'_>, i: usize) -> Result<Option<f64>> {
    let rt = p.rt;
    match case_name {
        "mcp-cold-start" => {
            let cmd = rt.build_cmd(&p.script, &[]);
            let start = Instant::now();
            let mut server = McpServer::spawn(cmd)?;
            // Write the initialize request and wait for the successful response
            // to it. Stdin stays open until `server` drops (see McpServer).
            server.send(&mcp_init_msg())?;
            let answered = server
                .next_response(1, "the initialize response", CASE_TIMEOUT)
                .with_context(|| format!("{}/mcp-cold-start iter {i}", rt.name))?;
            let elapsed = answered.duration_since(start).as_secs_f64() * 1000.0;
            drop(server); // close stdin, kill and reap AFTER reading the response
            Ok(Some(elapsed))
        }
        "mcp-idle-rss" => {
            let mut server = McpServer::spawn(rt.build_cmd(&p.script, &[]))?;
            let pid = server.child.id();
            // A server that never answers `initialize` is not "idle after
            // initialize": fail the sample rather than publish the RSS of a
            // process in some other state (or wait on it forever).
            server.send(&mcp_init_msg())?;
            server
                .next_response(1, "the initialize response", CASE_TIMEOUT)
                .with_context(|| format!("{}/mcp-idle-rss iter {i}", rt.name))?;
            // Server is now idle (waiting for next request) -- sample RSS.
            let sampled = process_rss_bytes(pid);
            drop(server);
            Ok(sampled.map(|bytes| bytes as f64 / (1024.0 * 1024.0)))
        }
        "mcp-first-call-latency" => {
            let iter_label = || format!("{}/mcp-first-call-latency iter {i}", rt.name);
            let mut server = McpServer::spawn(rt.build_cmd(&p.script, &[]))?;
            // Drain the initialize response.
            server.send(&mcp_init_msg())?;
            server
                .next_response(1, "the initialize response", CASE_TIMEOUT)
                .with_context(iter_label)?;
            // Send the initialized notification (required by MCP spec before tools/call).
            server.send(&mcp_initialized_notif())?;
            // Now measure: send tools/call, time to response.
            let call_start = Instant::now();
            server.send(&mcp_call_msg())?;
            let answered = server
                .next_response(2, "the tools/call response", CASE_TIMEOUT)
                .with_context(iter_label)?;
            let elapsed_ms = answered.duration_since(call_start).as_secs_f64() * 1000.0;
            drop(server);
            Ok(Some(elapsed_ms))
        }
        _ => unreachable!("{case_name} is not an mcp-* case"),
    }
}

/// Sample the mcp-* cases ROUND-ROBIN across every participant: one sample of
/// each runtime per round, `COLD_START_ITERS` rounds, so a load spike lands on
/// all of them in the same round instead of on whichever runtime ran alone.
/// This is the same argument `run_timed_case_interleaved` makes; the mcp-*
/// trio used to take one runtime's whole block before starting the next.
///
/// Failure semantics mirror `run_timed_case_interleaved`: a sample that errors
/// records the failure and skips that participant for the remaining rounds
/// rather than aborting the case, so one broken runtime cannot destroy the
/// others' samples; the participant's row is then reported as an error named
/// `{row}/{case}` (its row label, which is the runtime name except for
/// `oam_sdk`). A sample that runs but yields no figure (an unreadable RSS)
/// is simply not pushed, and a participant left with zero samples fails the
/// case naming the reason -- never a silent empty result.
///
/// Prints one progress line per case, like `run_timed_case_interleaved`:
/// `  {case_name} [oam oam_sdk node ...]: .... done`. Per-runtime lines would
/// interleave the rounds they are meant to describe and read as noise.
fn run_mcp_case_interleaved(
    case_name: &str,
    participants: &[McpParticipant<'_>],
) -> Vec<(String, Result<CaseResult>)> {
    let iters = COLD_START_ITERS;
    let mut samples: Vec<Vec<f64>> = vec![Vec::with_capacity(iters); participants.len()];
    // mcp-idle-rss measures the RSS of the process the harness spawned, so
    // that process has to BE the runtime. Through a batch wrapper it is
    // cmd.exe, a few MB that would be published as the runtime's memory with
    // no error; such a participant is refused here (as before the mcp cases
    // were interleaved) while the others still run.
    let mut failed: Vec<Option<String>> = participants
        .iter()
        .map(|p| {
            (case_name == RSS_CASE && is_batch_wrapper(&p.rt.exe)).then(|| {
                format!(
                    "{} resolves to a batch wrapper ({}), so the process the harness can \
                     measure is cmd.exe rather than the runtime; put the runtime's own \
                     executable on PATH",
                    p.rt.name,
                    p.rt.exe
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                )
            })
        })
        .collect();

    let labels: Vec<&str> = participants.iter().map(|p| p.row.as_str()).collect();
    print!("  {case_name} [{}]: ", labels.join(" "));
    let _ = std::io::Write::flush(&mut std::io::stdout());

    for i in 0..iters {
        for (idx, p) in participants.iter().enumerate() {
            if failed[idx].is_some() {
                continue;
            }
            match mcp_sample_once(case_name, p, i) {
                Ok(Some(v)) => samples[idx].push(v),
                Ok(None) => {}
                Err(e) => {
                    failed[idx] = Some(format!("{e:#}"));
                    continue;
                }
            }
            // Per SAMPLE, as the per-runtime loops had it: the pause lets the
            // OS reclaim the killed server's descriptors (and memory) before
            // the next spawn of this participant.
            std::thread::sleep(Duration::from_millis(mcp_iter_sleep_ms(case_name)));
        }
        print!(".");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
    println!(" done");

    let unit = if case_name == RSS_CASE { "MB" } else { "ms" };
    // One completion line per row, in the same shape the per-runtime loops
    // printed (`  {row}/{case}: .... done`), so a reader (or a log grep) still
    // sees which rows finished and how many samples each one gave; the dots
    // above are the interleaved rounds, which no single row owns.
    for (idx, p) in participants.iter().enumerate() {
        match &failed[idx] {
            Some(_) => println!("  {}/{case_name}: failed", p.row),
            None => println!(
                "  {}/{case_name}: {} done",
                p.row,
                ".".repeat(samples[idx].len())
            ),
        }
    }
    let results: Vec<(String, Result<CaseResult>)> = participants
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let row = p.row.clone();
            if let Some(err) = &failed[idx] {
                return (row, Err(anyhow::anyhow!("{err}")));
            }
            let s = std::mem::take(&mut samples[idx]);
            if s.is_empty() {
                let why = if case_name == RSS_CASE {
                    "no RSS samples collected (process_rss_bytes returned None on every iter)"
                } else {
                    "no samples collected"
                };
                return (row, Err(anyhow::anyhow!(why)));
            }
            let (p50, min, max, p95, p99) = stats(&s);
            (
                row,
                Ok(CaseResult {
                    runtime: p.row.clone(),
                    name: case_name.to_string(),
                    median: p50,
                    min,
                    max,
                    p50,
                    p95,
                    p99,
                    unit: unit.to_string(),
                    iterations: s.len(),
                    warmup_iterations: 0,
                    samples: s,
                }),
            )
        })
        .collect();
    results
}

/// Who is measured on an mcp-* case, in column order: every runtime, plus --
/// when oam is present and the SDK fixture was built -- one extra `oam_sdk`
/// row (the same oam executable driving the `@modelcontextprotocol/sdk`
/// server the node/bun rows use, so a reader can separate "oam is fast because
/// of the built-in `oam:mcp`" from "the oam runtime is fast").
///
/// A runtime whose server script is absent (SDK install failed and the
/// runtime is not oam) is dropped from the list, with `skipped` naming the
/// participant that was planned and left out so the caller can report it as a
/// failure under the same `{row}/{case}` name it always has.
///
/// An `oam_sdk` participant shares its `Runtime` (same exe, same version, so
/// the JSON `runtimes` entry's exe/version describe it) and differs only in
/// its row name and script -- which is why the participant carries the `row`
/// separately from the runtime it spawns.
struct McpPlan<'a> {
    participants: Vec<McpParticipant<'a>>,
    skipped: Vec<String>,
}

fn mcp_plan<'a>(case_name: &str, runtimes: &'a [Runtime], scripts: &Scripts) -> McpPlan<'a> {
    let mut participants: Vec<McpParticipant<'a>> = Vec::new();
    let mut skipped = Vec::new();
    for rt in runtimes {
        let row = rt.name.clone();
        // Per-runtime SDK-vs-builtin selection, unchanged: oam drives its own
        // `oam:mcp` fixture, every other runtime the SDK one.
        let script = if rt.name == "oam" {
            Some(scripts.mcp_server.clone())
        } else {
            scripts.sdk_mcp_server.clone()
        };
        match script {
            Some(script) => participants.push(McpParticipant { rt, row, script }),
            // Named under the same `{row}/{case}` the failure list always used.
            None => skipped.push(format!("{row}/{case_name}")),
        }
    }
    // The extra oam_sdk row: only with oam present and the SDK fixture built.
    if let Some(oam) = runtimes.iter().find(|r| r.name == "oam")
        && let Some(sdk) = &scripts.sdk_mcp_server
    {
        participants.push(McpParticipant {
            rt: oam,
            row: OAM_SDK_RUNTIME.to_string(),
            script: sdk.clone(),
        });
    }
    McpPlan {
        participants,
        skipped,
    }
}

/// The memory figure, in KB, from `tasklist /FO CSV /NH` output. The one
/// parse `process_rss_bytes` uses on Windows, split out so the tests exercise
/// the production code rather than a copy of it.
///
/// The memory field embeds a thousands separator, so splitting the line on
/// ',' cuts THAT FIELD in half. The previous version did exactly that and
/// rejoined the halves in reverse -- "22,220 K" parsed as 22022 -- so every
/// RSS figure this ever reported on Windows was scrambled, plausibly enough
/// to go unnoticed. Take the last QUOTED field instead, which is
/// separator-agnostic.
#[cfg(target_os = "windows")]
fn parse_tasklist_rss_kb(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.contains('"'))?;
    let field = line.rsplit('"').nth(1)?;
    let digits: String = field.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// The `VmRSS` figure, in kB, from the text of `/proc/<pid>/status`. The one
/// parse `process_rss_bytes` uses on Linux, split out (and compiled under
/// `test` on every host) so the tests exercise the production code.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_vmrss_kb(status: &str) -> Option<u64> {
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Read RSS of a running process in bytes. Best-effort; returns None on failure.
fn process_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(target_os = "windows")]
    {
        // Query Windows via `tasklist /FI "PID eq <pid>" /FO CSV /NH`
        // Output: "oam.exe","<pid>","Console","1","12,345 K"
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let kb = parse_tasklist_rss_kb(&text)?;
        Some(kb * 1024)
    }
    #[cfg(target_os = "linux")]
    {
        // /proc/<pid>/status VmRSS line: "VmRSS:   12345 kB"
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let kb = parse_proc_status_vmrss_kb(&status)?;
        Some(kb * 1024)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        // macOS (and other non-linux unix): no /proc. Read the child's RSS by
        // PID via sysinfo. sysinfo's Process::memory() already returns bytes.
        use sysinfo::{Pid, ProcessesToUpdate, System};
        let pid = Pid::from_u32(pid);
        let mut sys = System::new();
        sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        sys.process(pid).map(|p| p.memory())
    }
}

// ---------------------------------------------------------- ts-cold-start

/// Modules in the generated TypeScript graph, not counting the entry.
const TS_MODULES: usize = 20;
/// The entry imports module 1 and every `TS_FANOUT_STRIDE`th module directly
/// (the fan-out); every module imports the next one (the chain).
const TS_FANOUT_STRIDE: usize = 5;

/// The states a TypeScript load is measured in. Each is a published row, in
/// this order.
///
/// The three oam rows bracket the bytecode cache: `NoCache` is the floor with
/// the cache switched off, `Cold` adds the cost of producing it, `Warm` shows
/// what consuming it saves. When this case was written none of them skipped
/// the `.ts` -> JS transpile itself (only `node_modules` got the install-time
/// precompile), which made `Warm` the row a transpile cache had to move;
/// since the transpile cache shipped (`oam_loader::transpile_cache`,
/// `OAM_TRANSPILE_CACHE`), `Warm` has it warm too. Before this case, nothing
/// measured the TypeScript path in any state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TsState {
    /// `OAM_CODE_CACHE=0` and a fresh `OAM_CACHE_DIR` per run: transpile plus
    /// a full V8 compile, with no bytecode produced, written or consumed.
    NoCache,
    /// Caches on and a fresh `OAM_CACHE_DIR` per run: a project's first run,
    /// which transpiles, compiles, AND serializes + writes the bytecode.
    Cold,
    /// Caches on and one `OAM_CACHE_DIR` primed by an untimed run, then
    /// reused: every run after the first.
    Warm,
    /// The reference runtime as installed, with no cache control.
    Reference,
}

impl TsState {
    const OAM: [TsState; 3] = [TsState::NoCache, TsState::Cold, TsState::Warm];

    fn variant(self) -> &'static str {
        match self {
            TsState::NoCache => "no-cache",
            TsState::Cold => "cold",
            TsState::Warm => "warm",
            TsState::Reference => "reference",
        }
    }
}

/// One published row of the ts-cold-start case.
struct TsRow {
    variant: String,
    result: CaseResult,
}

/// Everything the ts-cold-start case publishes. It has its own section in
/// both output files rather than a line in the main table because its shape
/// is different: several rows per runtime, one per cache state.
struct TsSection {
    /// The node flag that ran the fixture, when a node row exists.
    node_flag: Option<String>,
    rows: Vec<TsRow>,
    /// `runtime variant` of each planned row that failed and is absent from
    /// `rows`, so `run` can count it with the other failures.
    failed: Vec<String>,
}

/// Row label as published: `oam no-cache`, `oam cold`, `oam warm`, `node`.
fn ts_row_label(runtime: &str, variant: &str) -> String {
    if variant == TsState::Reference.variant() {
        runtime.to_string()
    } else {
        format!("{runtime} {variant}")
    }
}

struct TsFixture {
    entry: PathBuf,
}

/// One module of the graph. `@N@` is the zero-padded module number, `@I@` the
/// plain one; the `@CHILD_*@` slots link to the next module and are empty on
/// the last. The syntax is chosen to exercise a transpiler, not a type checker:
/// interfaces and `import type` (erased), a const-object + type-alias "enum"
/// (ERASABLE, so every node from 22.18 onward runs it with no flag at all),
/// generics on inner functions, and enough statements per module that the
/// compile is not trivially empty.
///
/// The enum USED to be a real `export enum Stage@N@ { ... }`, which is
/// non-erasable and made node need `--experimental-transform-types`. Node 26
/// dropped that flag (strip-only now), so the fixture carries a TS `enum`
/// nowhere and the reference row runs bare `node main.ts` on every supported
/// node.
const TS_MODULE_TEMPLATE: &str = r#"// mod@N@.ts -- generated by `cargo xtask bench` (ts-cold-start fixture). Do not edit.

@IMPORTS@
export interface Record@N@ {
  id: number;
  label: string;
  tags: readonly string[];
@CHILD_FIELD@}

export const Stage@N@ = { Idle: 0, Parsing: 1, Bound: 2, Emitted: 3 } as const;
export type Stage@N@ = (typeof Stage@N@)[keyof typeof Stage@N@];

export type Pair@N@<A, B> = { first: A; second: B };

function scale@N@<T extends { id: number }>(value: T, factor: number): number {
  return value.id * factor;
}

function describe@N@(record: Record@N@): string {
  const stage: Stage@N@ = record.id % 2 === 0 ? Stage@N@.Bound : Stage@N@.Parsing;
  return `${record.label}:${stage}:${record.tags.length}`;
}

function combine@N@<K extends string, V>(entries: ReadonlyArray<Pair@N@<K, V>>): Map<K, V> {
  const out = new Map<K, V>();
  for (const { first, second } of entries) {
    out.set(first, second);
  }
  return out;
}

export function make@N@(id: number): Record@N@ {
  return { id, label: 'mod@N@', tags: ['a', 'b', 'c']@CHILD_INIT@ };
}

export function run@N@(seed: number): number {
  const record = make@N@(seed);
  const pairs = combine@N@([
    { first: 'x', second: seed },
    { first: 'y', second: seed + 1 },
  ]);
  return scale@N@(record, @I@) + describe@N@(record).length + pairs.size@CHILD_CALL@;
}
"#;

/// The entry. Its first stdout line is what the case times to, and every row
/// must print the same one -- a runtime that evaluated the const-object
/// "enum" differently would disagree on the total, and the harness treats that
/// as a failure rather than a timing.
const TS_ENTRY_TEMPLATE: &str = r#"// main.ts -- generated by `cargo xtask bench` (ts-cold-start fixture). Do not edit.

@IMPORTS@
interface Summary {
  total: number;
  parts: readonly number[];
}

function summarize(parts: readonly number[]): Summary {
  let total = 0;
  for (const part of parts) {
    total += part;
  }
  return { total, parts };
}

const probe: Record01 = make01(0);
const summary: Summary = summarize([probe.tags.length, @CALLS@]);
console.log(`ok ${summary.total} ${summary.parts.length}`);
"#;

fn ts_module_source(i: usize, next: Option<usize>) -> String {
    let (imports, child_field, child_init, child_call) = match next {
        Some(j) => {
            let nn = format!("{j:02}");
            (
                format!(
                    "import {{ make{nn}, run{nn} }} from './mod{nn}.ts';\n\
                     import type {{ Record{nn} }} from './mod{nn}.ts';\n\n"
                ),
                format!("  child?: Record{nn};\n"),
                format!(", child: make{nn}(id + 1)"),
                format!(" + run{nn}(seed + 1)"),
            )
        }
        None => Default::default(),
    };
    TS_MODULE_TEMPLATE
        .replace("@IMPORTS@\n", &imports)
        .replace("@CHILD_FIELD@", &child_field)
        .replace("@CHILD_INIT@", &child_init)
        .replace("@CHILD_CALL@", &child_call)
        .replace("@I@", &i.to_string())
        .replace("@N@", &format!("{i:02}"))
}

fn ts_fanout() -> impl Iterator<Item = usize> {
    (1..=TS_MODULES).filter(|i| *i == 1 || i.is_multiple_of(TS_FANOUT_STRIDE))
}

fn ts_entry_source() -> String {
    let mut imports = String::from(
        "import { make01, run01 } from './mod01.ts';\nimport type { Record01 } from './mod01.ts';\n",
    );
    for i in ts_fanout().skip(1) {
        imports.push_str(&format!("import {{ run{i:02} }} from './mod{i:02}.ts';\n"));
    }
    imports.push('\n');
    let calls: Vec<String> = ts_fanout().map(|i| format!("run{i:02}({i})")).collect();
    TS_ENTRY_TEMPLATE
        .replace("@IMPORTS@\n", &imports)
        .replace("@CALLS@", &calls.join(", "))
}

/// Generate the module graph under `dir`. Byte-for-byte deterministic, so the
/// bytecode cache keys are stable within a run and two runs' fixtures diff
/// clean. Generated at bench time like every other script here; nothing in
/// it is slow enough to be worth committing.
fn write_ts_fixture(dir: &Path) -> Result<TsFixture> {
    std::fs::create_dir_all(dir)?;
    // node reads the module format of a `.ts` file from the nearest
    // package.json; oam infers it from the source. Say it once so they agree.
    std::fs::write(
        dir.join("package.json"),
        "{\"name\":\"ts-cold-start-fixture\",\"private\":true,\"type\":\"module\"}\n",
    )?;
    for i in 1..=TS_MODULES {
        let next = (i < TS_MODULES).then_some(i + 1);
        std::fs::write(dir.join(format!("mod{i:02}.ts")), ts_module_source(i, next))?;
    }
    let entry = dir.join("main.ts");
    std::fs::write(&entry, ts_entry_source())?;
    Ok(TsFixture { entry })
}

/// The command for one row. Every cache variable is set explicitly rather
/// than inherited: the row label promises a state, and nothing in the
/// harness's own environment may be able to change it.
///
/// That includes `OAM_TRANSPILE_CACHE`, pinned ON for all three oam rows (its
/// default). It used to be inherited, so a shell exporting
/// `OAM_TRANSPILE_CACHE=0` made the `warm` row re-run oxc on every sample
/// under a legend saying both caches are warm -- and the `.v8c` count cannot
/// see that. The rows differ in the BYTECODE cache and in whether the cache
/// directory is fresh; a fresh directory is what makes the transpile cache
/// cold on `no-cache` and `cold`.
fn ts_cmd(
    rt: &Runtime,
    state: TsState,
    entry: &Path,
    cache_dir: &Path,
    node_flag: Option<&str>,
) -> Command {
    let mut cmd = Command::new(&rt.exe);
    if state == TsState::Reference {
        // `NODE_TS_NATIVE` (and `None`) both mean "no flag": the point of the
        // probe is that a current node needs none, and passing the literal
        // string "native" would be an unknown option.
        if let Some(flag) = node_flag.filter(|f| *f != NODE_TS_NATIVE) {
            cmd.arg(flag);
        }
        cmd.arg(entry);
        // Node's compile cache is opt-in via this variable; the row is node as
        // installed, so make sure the environment has not opted in.
        cmd.env_remove("NODE_COMPILE_CACHE");
    } else {
        // `--no-check` matches `oam run`'s default (`--check` is off unless
        // asked for); it is passed anyway so a change of that default cannot
        // change what the row measures. The published text quotes this order.
        cmd.arg("run").arg(entry).arg("--no-check");
        cmd.env("OAM_CACHE_DIR", cache_dir);
        cmd.env(
            "OAM_CODE_CACHE",
            if state == TsState::NoCache { "0" } else { "1" },
        );
        cmd.env("OAM_TRANSPILE_CACHE", TS_TRANSPILE_CACHE);
    }
    cmd
}

/// What `ts_cmd` pins `OAM_TRANSPILE_CACHE` to on every oam row, and what the
/// section records as `transpile_cache` so a reader (and `push_ts_markdown`)
/// can tell a pinned measurement from one taken before the pin existed.
const TS_TRANSPILE_CACHE: &str = "1";

/// The line of a stderr dump worth quoting: the first one naming an error,
/// else the first non-empty one. Node prints the offending source and a caret
/// before the `SyntaxError [ERR_...]` line, so "first line" alone is a path.
fn error_line(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines
        .iter()
        .find(|l| l.contains("Error"))
        .or(lines.first())
        .map(|l| l.chars().take(200).collect())
        .unwrap_or_default()
}

/// The `node_flag` value recorded when node ran the fixture with no flag at
/// all: Node 22.18+ / 24 / 25 / 26 strip types natively, so an erasable
/// fixture needs nothing passed. It is a named value and not the empty string
/// so a JSON row can say "native" without looking like a missing flag.
const NODE_TS_NATIVE: &str = "native";

/// The flags [`probe_node_ts_flag`] tries, in order, AFTER the no-flag run.
/// `--experimental-strip-types` was the opt-in spelling before native
/// stripping; `--experimental-transform-types` was removed in Node 26
/// (strip-only now), so it is last and will simply fail there.
const NODE_TS_FLAG_ATTEMPTS: [&str; 2] = [
    "--experimental-strip-types",
    "--experimental-transform-types",
];

/// Which TypeScript mode runs the fixture under the installed node, probed
/// against the real fixture, cheapest mode first:
///
///   1. no flag (`node entry.ts`) -- Node 22.18+/24/25/26 strip types
///      natively, and the fixture is erasable-only so this is what a current
///      node uses;
///   2. `--experimental-strip-types` -- the opt-in spelling on 22.6-22.17;
///   3. `--experimental-transform-types` -- only for a node with neither of
///      the above (an enum-bearing fixture would need it; this one has no
///      enum, so it is the last resort).
///
/// Returns `Ok(NODE_TS_NATIVE)` for the no-flag run, else the flag string.
/// `Err` carries the last mode's reason for the console line.
fn probe_node_ts_flag(node: &Runtime, entry: &Path) -> std::result::Result<String, String> {
    let mut why = String::new();
    // The no-flag attempt first: `None` means "no extra arg", and its label
    // for the console is `node <entry>` (the caller prints the mode).
    for flag in std::iter::once(None).chain(NODE_TS_FLAG_ATTEMPTS.iter().copied().map(Some)) {
        let mut cmd = Command::new(&node.exe);
        if let Some(flag) = flag {
            cmd.arg(flag);
        }
        cmd.arg(entry).env_remove("NODE_COMPILE_CACHE");
        let label = flag.unwrap_or("(no flag)");
        match run_with_timeout(&mut cmd, CASE_TIMEOUT) {
            Ok(out) if out.code == 0 && out.stdout.starts_with("ok ") => {
                return Ok(flag
                    .map(str::to_string)
                    .unwrap_or_else(|| NODE_TS_NATIVE.to_string()));
            }
            Ok(out) => {
                why = format!("{label}: exit {} ({})", out.code, error_line(&out.stderr));
            }
            Err(e) => why = format!("{label}: {e}"),
        }
    }
    Err(why)
}

/// What a child's output pipes report, each from its own reader thread.
enum PipeEvent {
    /// The first stdout line, with the instant `read_line` returned.
    FirstLine(Instant, String),
    /// One of the two pipes reached end-of-file, at this instant.
    Closed(Instant),
}

/// One process followed from spawn to exit by [`run_to_exit`].
struct Exited {
    /// Spawn to the first stdout line, and that line, when there was one.
    first_line: Option<(Duration, String)>,
    /// Spawn to the instant the last of stdout and stderr closed.
    exited: Duration,
    code: i32,
    stderr: String,
}

/// Spawn `cmd` with piped output and follow it to exit, every wait bounded by
/// `timeout` from spawn.
///
/// Both clocks stop on the reader threads, the instant a read returns, so a
/// figure carries no harness scheduling and no poll interval: the first-line
/// clock when `read_line` returns, the exit clock when the last of stdout and
/// stderr reaches end-of-file. A process's pipe ends close as it terminates,
/// so that instant is its exit. (A `try_wait` poll quantizes to its sleep;
/// `run_with_timeout`'s 50 ms one rounded every cold-start sample up to it.)
/// Both pipes are drained throughout, so a chatty child cannot block on a
/// full pipe and inflate its own number.
///
/// The readers are never joined. End-of-file needs every holder of a pipe to
/// close it, and a process the child left behind with inherited stdio holds
/// it past the child's exit; joining then parked the harness with no
/// deadline -- the hang `conformance::run_with_timeout` documents and bounds.
/// Here such a run times out instead, and its readers end with the last
/// holder. Only the direct child is killed.
fn run_to_exit(cmd: &mut Command, timeout: Duration) -> Result<Exited> {
    use std::io::{BufRead, Read};
    use std::sync::{Arc, Mutex, mpsc};

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let mut child = cmd.spawn().with_context(|| format!("spawning {cmd:?}"))?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("spawned without the piped stdout and stderr it was given");
    };

    let (tx, events) = mpsc::channel();
    let stdout_tx = tx.clone();
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        if let Ok(n) = reader.read_line(&mut line)
            && n > 0
        {
            let _ = stdout_tx.send(PipeEvent::FirstLine(Instant::now(), line));
        }
        // To end-of-file; a first line that was not UTF-8 lands here too.
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
        let _ = stdout_tx.send(PipeEvent::Closed(Instant::now()));
    });
    let stderr_bytes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&stderr_bytes);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => match sink.lock() {
                    Ok(mut all) => all.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                },
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = tx.send(PipeEvent::Closed(Instant::now()));
    });

    let deadline = start + timeout;
    let mut first_line = None;
    let mut open_pipes = 2;
    let mut closed_at = start;
    while open_pipes > 0 {
        match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(PipeEvent::FirstLine(at, line)) => first_line = Some((at - start, line)),
            Ok(PipeEvent::Closed(at)) => {
                open_pipes -= 1;
                closed_at = closed_at.max(at);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                if first_line.is_none() {
                    bail!("no stdout line within {}s", timeout.as_secs());
                }
                bail!("did not exit within {}s of spawn", timeout.as_secs());
            }
        }
    }

    // The pipes are closed, so the child is exiting or gone; this is off the
    // clock, and bounded for a child that closed its output and kept running.
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(-1);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "closed its output but did not exit within {}s of spawn",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let stderr = stderr_bytes
        .lock()
        .map(|all| String::from_utf8_lossy(&all).into_owned())
        .unwrap_or_default();
    Ok(Exited {
        first_line,
        exited: closed_at - start,
        code,
        stderr,
    })
}

/// Wall-clock from process spawn to its first stdout line, then wait for a
/// clean exit. Returns the elapsed milliseconds and that line. The clock and
/// the bounded waits are [`run_to_exit`]'s.
fn time_to_first_line(cmd: &mut Command, timeout: Duration) -> Result<(f64, String)> {
    let ran = run_to_exit(cmd, timeout)?;
    let Some((elapsed, line)) = ran.first_line else {
        bail!(
            "exit {} before any stdout line; stderr: {}",
            ran.code,
            error_line(&ran.stderr)
        );
    };
    if ran.code != 0 {
        bail!("exit {}; stderr: {}", ran.code, error_line(&ran.stderr));
    }
    Ok((elapsed.as_secs_f64() * 1000.0, line.trim_end().to_string()))
}

/// Bytecode blobs under a cache root. The row labels are load-bearing, and
/// this is how the harness checks them: a `no-cache` run must leave none, a
/// `cold` run must leave some, a `warm` prime must have left some to consume.
fn count_v8c(dir: &Path) -> usize {
    fn walk(dir: &Path, n: &mut usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, n);
            } else if path.extension().is_some_and(|e| e == "v8c") {
                *n += 1;
            }
        }
    }
    let mut n = 0;
    walk(dir, &mut n);
    n
}

/// Every `.v8c` blob under a cache root with its mtime. Equal snapshots
/// before and after a run mean the run neither added nor rewrote a blob,
/// which is what a `warm` run that CONSUMED the cache leaves (the e2e cache
/// tests hold oam to the same contract). A count alone cannot tell a consumed
/// cache from one rejected and rewritten in place.
fn v8c_mtimes(dir: &Path) -> std::collections::BTreeMap<PathBuf, Option<std::time::SystemTime>> {
    fn walk(
        dir: &Path,
        out: &mut std::collections::BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "v8c") {
                let mtime = entry.metadata().and_then(|m| m.modified()).ok();
                out.insert(path, mtime);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, &mut out);
    out
}

/// What every sample of the case shares.
struct TsRun<'a> {
    entry: &'a Path,
    /// Per-sample fresh cache directories are created and removed under here.
    tmp: &'a Path,
    /// The one primed directory every `Warm` sample reuses.
    warm_dir: &'a Path,
    /// `warm_dir`'s blobs as the prime left them; every `Warm` sample must
    /// leave them exactly so.
    warm_blobs: &'a std::collections::BTreeMap<PathBuf, Option<std::time::SystemTime>>,
    node_flag: Option<&'a str>,
}

/// One timed run of one row. `expected` is the first line every row has to
/// agree on, set by whichever row ran first.
fn ts_sample_once(
    run: &TsRun<'_>,
    rt: &Runtime,
    state: TsState,
    i: usize,
    expected: &mut Option<String>,
) -> Result<f64> {
    let label = format!("{}/{}", rt.name, state.variant());
    let fresh = matches!(state, TsState::NoCache | TsState::Cold);
    let cache_dir = if fresh {
        run.tmp.join(format!("ts-cache-{}-{i}", state.variant()))
    } else {
        run.warm_dir.to_path_buf()
    };
    if fresh {
        std::fs::create_dir_all(&cache_dir)?;
    }

    let outcome = time_to_first_line(
        &mut ts_cmd(rt, state, run.entry, &cache_dir, run.node_flag),
        CASE_TIMEOUT,
    );
    // Inspect, then discard, the per-run cache before deciding anything else,
    // so a failed run does not leave its directory behind.
    let blobs = fresh.then(|| {
        let n = count_v8c(&cache_dir);
        let _ = std::fs::remove_dir_all(&cache_dir);
        n
    });

    let (ms, line) = outcome.with_context(|| format!("{label}: iteration {i}"))?;
    if !line.starts_with("ok ") {
        bail!("{label}: iteration {i} printed {line:?}, not the fixture's `ok ...` line");
    }
    match expected {
        Some(agreed) if *agreed != line => bail!(
            "{label}: iteration {i} printed {line:?} where an earlier row printed {agreed:?} \
             -- the runtimes disagree on what the fixture computes"
        ),
        Some(_) => {}
        None => *expected = Some(line),
    }
    match (state, blobs) {
        (TsState::NoCache, Some(n)) if n > 0 => bail!(
            "{label}: iteration {i} wrote {n} .v8c blob(s) under OAM_CODE_CACHE=0 -- the off \
             switch did not take, so this is not a no-cache measurement"
        ),
        (TsState::Cold, Some(0)) => bail!(
            "{label}: iteration {i} wrote no .v8c blobs -- the cache is not producing, so this \
             row would be a no-cache row in disguise"
        ),
        _ => {}
    }
    if state == TsState::Warm {
        let now = v8c_mtimes(run.warm_dir);
        if now != *run.warm_blobs {
            bail!(
                "{label}: iteration {i} changed the primed cache ({} .v8c blob(s) after the \
                 prime, {} now, or one rewritten) -- the cache was not consumed, so this is \
                 not a warm measurement",
                run.warm_blobs.len(),
                now.len()
            );
        }
    }
    Ok(ms)
}

/// ts-cold-start: spawn to first stdout line of the generated TypeScript
/// graph, one row per cache state for oam plus node as installed, sampled
/// round-robin across the rows like `run_timed_case_interleaved` so drift
/// lands on every row rather than on whichever ran last.
fn run_ts_cold_start(runtimes: &[Runtime], fixture: &TsFixture, tmp: &Path) -> Result<TsSection> {
    let mut plan: Vec<(&Runtime, TsState)> = Vec::new();
    let mut node_flag: Option<String> = None;
    let mut failed_rows = Vec::new();
    for rt in runtimes {
        match rt.name.as_str() {
            "oam" => plan.extend(TsState::OAM.iter().map(|s| (rt, *s))),
            "node" => match probe_node_ts_flag(rt, &fixture.entry) {
                Ok(flag) => {
                    println!(
                        "  node: runs the fixture with {}",
                        if flag == NODE_TS_NATIVE {
                            "no flag (native type stripping)".to_string()
                        } else {
                            flag.clone()
                        }
                    );
                    node_flag = Some(flag);
                    plan.push((rt, TsState::Reference));
                }
                // node is on PATH and was meant to be the reference, so its
                // missing row is a failure, not a by-design skip.
                Err(why) => {
                    println!("  node/{TS_CASE}: skipped -- {why}");
                    failed_rows.push(format!(
                        "node/{TS_CASE} (no TypeScript mode ran the fixture)"
                    ));
                }
            },
            other => println!(
                "  {other}/{TS_CASE}: skipped (this case measures oam per cache state, with node as the reference)"
            ),
        }
    }
    if plan.is_empty() {
        bail!("no runtime to measure");
    }

    // Prime the warm cache once, untimed. Every warm sample then consumes
    // what this run produced.
    let warm_dir = tmp.join("ts-cache-warm");
    let mut warm_blobs = std::collections::BTreeMap::new();
    if plan.iter().any(|(_, s)| *s == TsState::Warm) {
        let oam = runtimes
            .iter()
            .find(|r| r.name == "oam")
            .context("oam runtime")?;
        std::fs::create_dir_all(&warm_dir)?;
        time_to_first_line(
            &mut ts_cmd(oam, TsState::Warm, &fixture.entry, &warm_dir, None),
            CASE_TIMEOUT,
        )
        .context("priming the warm cache")?;
        warm_blobs = v8c_mtimes(&warm_dir);
        if warm_blobs.is_empty() {
            bail!("the warm-cache prime wrote no .v8c blobs, so the warm row would be a cold row");
        }
    }

    let iters = COLD_START_ITERS;
    let mut samples: Vec<Vec<f64>> = vec![Vec::with_capacity(iters); plan.len()];
    let mut failed: Vec<Option<String>> = vec![None; plan.len()];
    let mut expected: Option<String> = None;

    let labels: Vec<String> = plan
        .iter()
        .map(|(rt, s)| format!("{}:{}", rt.name, s.variant()))
        .collect();
    print!("  {TS_CASE} [{}]: ", labels.join(" "));
    let _ = std::io::Write::flush(&mut std::io::stdout());

    let run = TsRun {
        entry: &fixture.entry,
        tmp,
        warm_dir: &warm_dir,
        warm_blobs: &warm_blobs,
        node_flag: node_flag.as_deref(),
    };
    for i in 0..iters {
        for (idx, (rt, state)) in plan.iter().enumerate() {
            if failed[idx].is_some() {
                continue;
            }
            match ts_sample_once(&run, rt, *state, i, &mut expected) {
                Ok(v) => samples[idx].push(v),
                Err(e) => failed[idx] = Some(format!("{e:#}")),
            }
        }
        print!(".");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
    println!(" done");
    let _ = std::fs::remove_dir_all(&warm_dir);

    let mut rows = Vec::new();
    for (idx, (rt, state)) in plan.iter().enumerate() {
        if let Some(err) = &failed[idx] {
            println!(
                "  {}/{TS_CASE} {}: FAILED -- {err}",
                rt.name,
                state.variant()
            );
            failed_rows.push(format!("{}/{TS_CASE} {}", rt.name, state.variant()));
            continue;
        }
        let s = std::mem::take(&mut samples[idx]);
        let (p50, min, max, p95, p99) = stats(&s);
        rows.push(TsRow {
            variant: state.variant().to_string(),
            result: CaseResult {
                runtime: rt.name.clone(),
                name: TS_CASE.to_string(),
                median: p50,
                min,
                max,
                p50,
                p95,
                p99,
                unit: "ms".to_string(),
                iterations: s.len(),
                // The prime is the one run whose figure is not published.
                warmup_iterations: usize::from(*state == TsState::Warm),
                samples: s,
            },
        });
    }
    if rows.is_empty() {
        bail!("every row failed");
    }
    // A node row with no oam rows to compare against is a reference to
    // nothing; still worth publishing, but say so.
    if !rows.iter().any(|r| r.result.runtime == "oam") {
        println!("  note: no oam row survived; the section has only the reference");
    }
    Ok(TsSection {
        node_flag,
        rows,
        failed: failed_rows,
    })
}

// ------------------------------------------------------------------ entry

pub fn run(release: bool, compare: bool, only: &[String]) -> Result<()> {
    let repo = repo_root()?;

    // Resolved FIRST -- before the build, the staging copy and the temp dir --
    // so a typo fails in under a second and leaves nothing behind. (It used
    // to sit below all three while claiming this; `ensure_oam_built` always
    // invokes cargo.)
    let selected = select_cases(only)?;
    let filtered = !only.is_empty();
    let results_path = repo.join("bench").join("results.json");
    // A filtered run merges into the committed file; refuse up front if there
    // is nothing to merge into, rather than after the measurements.
    let existing: Option<serde_json::Value> = if filtered {
        let text = std::fs::read_to_string(&results_path).with_context(|| {
            format!(
                "--case merges into {}, which is missing -- run once without --case first",
                results_path.display()
            )
        })?;
        Some(serde_json::from_str(&text).context("parsing bench/results.json")?)
    } else {
        None
    };

    let oam = ensure_oam_built(&repo, release)?;
    // Time a file nothing else is writing to, not a build artifact `cargo` may
    // replace mid-run. See stage_for_benchmark.
    // `_staged` must stay alive for the whole run: dropping it deletes the copy.
    let (oam, _staged) = match stage_for_benchmark(&oam) {
        Ok((path, guard)) => (path, Some(guard)),
        Err(err) => {
            eprintln!(
                "  warning: could not stage the oam binary out of target/ ({err}).\n  \
                 It is being measured in place: a concurrent `cargo build` can replace it \
                 mid-run, and freshly written bytes are cold where the installed runtimes \
                 are warm.\n  \
                 Do not build while this runs, and distrust oam's spawn-bound rows if \
                 anything did."
            );
            (oam, None)
        }
    };
    let profile = if release { "release" } else { "debug" };
    let oam_version = capture_version(&oam, &["--version"]);
    let commit = git_short_commit(&repo);

    let runtimes = if compare {
        discover_runtimes(oam, &oam_version)
    } else {
        vec![Runtime {
            name: "oam".to_string(),
            exe: oam,
            version: oam_version.clone(),
        }]
    };
    // The bench columns are a published comparison, so the runtimes they name
    // must be the pinned builds (`.node-version`, `.bun-version`) -- a box with
    // an unpinned node/bun on PATH would publish numbers attributed to the
    // wrong version. A runtime the run does not have (no `--compare`, or not
    // installed) is skipped by the helper itself.
    enforce_runtime_pins(&repo, &runtimes)?;

    // The TypeScript section is replaced whole by a filtered run, so a
    // runtime this run will not measure would lose its committed row --
    // node's reference row, on any run without --compare. Refused here,
    // before anything is measured.
    if let Some(existing) = &existing
        && selected.contains(&TS_CASE)
    {
        let measured: Vec<&str> = runtimes.iter().map(|r| r.name.as_str()).collect();
        let dropped = ts_rows_a_rerun_would_drop(existing, &measured);
        if !dropped.is_empty() {
            bail!(
                "the committed {TS_CASE} section has rows for {} that this run would not \
                 measure, and the section is replaced whole -- pass --compare with {} on PATH, \
                 or the rerun would delete them",
                dropped.join(", "),
                dropped.join(" and ")
            );
        }
    }

    println!("oam bench @ {commit} ({profile})\n");
    for rt in &runtimes {
        println!("  {} {}", rt.name, rt.version);
        if is_batch_wrapper(&rt.exe) {
            println!(
                "    note: only a batch wrapper for {} is on PATH, so each spawn goes through \
                 cmd.exe: its spawn-timed rows include that, and {RSS_CASE} is refused",
                rt.name
            );
        }
    }
    println!();

    let tmp = std::env::temp_dir().join(format!("oam-bench-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    // Removed on every exit from here on, an early `?` included.
    let _tmp_guard = StagedBinary { dir: tmp.clone() };

    // The SDK server (and its npm install) only when a row will use it: an
    // mcp-* case on a non-oam runtime, or the `oam_sdk` row (which every
    // mcp-* case carries whenever oam is present, so an oam-only mcp run needs
    // the SDK too).
    let needs_sdk = selected.iter().any(|case| {
        runtimes.iter().any(|rt| uses_sdk_server(case, &rt.name))
            || (MCP_CASES.contains(case) && runtimes.iter().any(|rt| rt.name == "oam"))
    });
    let scripts = write_scripts(&tmp, &repo, needs_sdk)?;
    let ts_fixture = write_ts_fixture(&tmp.join("ts-fixture"))?;
    // The `oam_sdk` participant is a ROW, not a runtime the run discovered: its
    // exe and version are oam's. It joins the published runtimes list (which
    // drives the table columns and the JSON `runtimes` array) only when an
    // mcp-* case will actually measure it, and lands at the END so the
    // `vs <runtimes[1]>` baseline stays whatever was discovered second (node).
    let mut table_runtimes = runtimes.clone();
    if MCP_CASES.iter().any(|case| selected.contains(case))
        && scripts.sdk_mcp_server.is_some()
        && let Some(oam_rt) = runtimes.iter().find(|rt| rt.name == "oam")
    {
        table_runtimes.push(Runtime {
            name: OAM_SDK_RUNTIME.to_string(),
            exe: oam_rt.exe.clone(),
            version: oam_rt.version.clone(),
        });
        println!(
            "  {OAM_SDK_RUNTIME} {} -- the oam binary running the @modelcontextprotocol/sdk server",
            oam_rt.version
        );
    }
    let mut all_results: Vec<CaseResult> = Vec::new();
    let mut ts_section: Option<TsSection> = None;
    // Every row this run set out to measure and did not. The files are still
    // written (a failed row shows as missing, see `merge_filtered_run`), but
    // the run exits non-zero naming them, so a caller cannot take a table
    // with holes for a clean run.
    let mut failures: Vec<String> = Vec::new();

    for case_name in &selected {
        println!("{case_name}:");

        if *case_name == TS_CASE {
            match run_ts_cold_start(&runtimes, &ts_fixture, &tmp) {
                Ok(section) => {
                    failures.extend(section.failed.iter().cloned());
                    ts_section = Some(section);
                }
                Err(e) => {
                    println!("  {TS_CASE}: FAILED -- {e:#}");
                    failures.push(TS_CASE.to_string());
                }
            }
            continue;
        }

        // The script-driven timed cases sample every runtime round-robin, so
        // background load cannot bias one runtime's block relative to another's.
        // The remaining cases (`BLOCK_SAMPLED_CASES`: cold-start alone) drive a
        // runtime through its own spawn path and keep the per-runtime loop
        // below, one whole block of samples per runtime. The generated
        // BENCHMARKS.md text says so, from that same list.
        let timed: Option<(&Path, usize, Vec<String>)> = match *case_name {
            "url-parse" => Some((scripts.url_parse.as_path(), TIMED_ITERS, vec![])),
            "http-throughput" => Some((scripts.http_throughput.as_path(), HTTP_ITERS, vec![])),
            "http-keepalive-latency" => {
                Some((scripts.http_keepalive_latency.as_path(), HTTP_ITERS, vec![]))
            }
            "fs-read" => Some((
                scripts.fs_read.as_path(),
                TIMED_ITERS,
                vec![scripts.data_file.to_string_lossy().to_string()],
            )),
            "json-parse" => Some((scripts.json_parse.as_path(), TIMED_ITERS, vec![])),
            "crypto-hash" => Some((scripts.crypto_hash.as_path(), TIMED_ITERS, vec![])),
            _ => None,
        };
        if let Some((script, iters, extra)) = timed {
            for (rt_name, result) in
                run_timed_case_interleaved(case_name, &runtimes, script, iters, &extra)
            {
                match result {
                    Ok(r) => all_results.push(r),
                    Err(e) => {
                        println!("  {rt_name}/{case_name}: FAILED -- {e}");
                        failures.push(format!("{rt_name}/{case_name}"));
                    }
                }
            }
            continue;
        }

        if MCP_CASES.contains(case_name) {
            let plan = mcp_plan(case_name, &runtimes, &scripts);
            for row in &plan.skipped {
                println!("  {row}: skipped (SDK install failed)");
                failures.push(row.clone());
            }
            for (row, result) in run_mcp_case_interleaved(case_name, &plan.participants) {
                match result {
                    Ok(r) => all_results.push(r),
                    Err(e) => {
                        // `{e:#}`: the mcp-* errors carry the iteration as
                        // context and the reason (timeout, closed pipe) as the
                        // cause.
                        println!("  {row}/{case_name}: FAILED -- {e:#}");
                        failures.push(format!("{row}/{case_name}"));
                    }
                }
            }
            continue;
        }

        debug_assert!(
            BLOCK_SAMPLED_CASES.contains(case_name),
            "{case_name} takes the per-runtime path but is not in BLOCK_SAMPLED_CASES"
        );
        for rt in &runtimes {
            let result = match *case_name {
                "cold-start" => run_cold_start(rt, &scripts.cold_start),
                _ => unreachable!(),
            };
            match result {
                Ok(r) => all_results.push(r),
                Err(e) => {
                    // `{e:#}`: the cold-start errors carry the iteration as
                    // context and the reason as the cause.
                    println!("  {}/{case_name}: FAILED -- {e:#}", rt.name);
                    failures.push(format!("{}/{case_name}", rt.name));
                }
            }
        }
    }

    let _ = std::fs::remove_dir_all(&tmp);

    // ------------------------------------------------------------- table
    let main_selected: Vec<&str> = selected.iter().copied().filter(|c| *c != TS_CASE).collect();
    if !main_selected.is_empty() {
        print_table(&all_results, &table_runtimes, &main_selected);
    }
    if let Some(ts) = &ts_section {
        print_ts_table(ts);
    }

    // --------------------------------------------------------- write files
    // BENCHMARKS.md is derived from the JSON, never from this run's structs
    // directly, so a merged file and a fresh one go through the same code.
    let fresh = build_json(
        &all_results,
        &table_runtimes,
        ts_section.as_ref(),
        &commit,
        profile,
    );
    let json = match existing {
        Some(existing) => {
            let measured: Vec<&str> = table_runtimes.iter().map(|r| r.name.as_str()).collect();
            merge_filtered_run(existing, fresh, &selected, &measured)?
        }
        None => fresh,
    };
    std::fs::create_dir_all(repo.join("bench"))?;
    std::fs::write(&results_path, serde_json::to_string_pretty(&json)?)?;
    std::fs::write(repo.join("BENCHMARKS.md"), build_markdown(&json))?;

    // A filtered run keeps every row it did not re-measure, stamps and all,
    // so the written file can still describe an older oam than the one in
    // this workspace. Name each such stamp; the fix is a full run.
    let stale = stale_oam_stamps(&json, env!("CARGO_PKG_VERSION"));
    if !stale.is_empty() {
        eprintln!(
            "  warning: bench/results.json still carries oam stamp(s) a minor version or more \
             behind the workspace ({}): {}.\n  \
             Those rows describe that older runtime; re-run without --case before citing them.",
            env!("CARGO_PKG_VERSION"),
            stale.join(", ")
        );
    }

    if !failures.is_empty() {
        // Not "merged": a failed main-table row was removed rather than
        // re-measured, and a TypeScript section that failed whole was kept
        // as it was.
        bail!(
            "wrote BENCHMARKS.md + bench/results.json, but {} row(s) failed and have no figure \
             from this run: {} -- see the FAILED lines above",
            failures.len(),
            failures.join(", ")
        );
    }
    if filtered {
        println!(
            "merged {} into BENCHMARKS.md + bench/results.json",
            selected.join(", ")
        );
    } else {
        println!("wrote BENCHMARKS.md + bench/results.json");
    }
    Ok(())
}

/// `(major, minor)` of a version string such as `0.21.1` or `v0.21.1`.
fn major_minor(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.trim_start_matches('v').split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor))
}

/// Every distinct `"version": "oam X.Y.Z..."` stamp anywhere in `doc` (the
/// top-level runtimes list, per-row stamps, the TypeScript section) whose
/// major.minor is below `workspace`'s. Sorted, deduplicated. A stamp or a
/// workspace version that does not parse is left out: the warning it feeds
/// names only what it can show is older.
fn stale_oam_stamps(doc: &serde_json::Value, workspace: &str) -> Vec<String> {
    fn walk(v: &serde_json::Value, ws: (u64, u64), out: &mut std::collections::BTreeSet<String>) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, child) in map {
                    if k == "version"
                        && let Some(s) = child.as_str()
                        && let Some(rest) = s.strip_prefix("oam ")
                        && let Some(mm) = rest.split_whitespace().next().and_then(major_minor)
                        && mm < ws
                    {
                        out.insert(s.to_string());
                    }
                    walk(child, ws, out);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, ws, out);
                }
            }
            _ => {}
        }
    }
    let Some(ws) = major_minor(workspace) else {
        return Vec::new();
    };
    let mut out = std::collections::BTreeSet::new();
    walk(doc, ws, &mut out);
    out.into_iter().collect()
}

/// Fold a `--case` run into the committed results.
///
/// The rows this run measured -- every selected case, for every runtime that
/// took part -- are replaced, whether or not they succeeded: a case that
/// failed shows as missing rather than as last month's number wearing today's
/// label. Everything else is kept verbatim, including the top-level stamp,
/// which keeps describing the last full run; each fresh row carries its own
/// `commit` so the markdown can say which rows are from a different tree.
/// The TypeScript section is replaced whole when it was measured and kept
/// when it was not, since it stamps itself.
///
/// Profile and host must match: a debug row in a release table, or a mac row
/// in a windows one, is a mixture the single header line cannot express.
/// `host` is only `<os>-<arch>`, not a machine: two boxes of one triple pass
/// it. `hardware_class` is compared too, but only when both sides recorded
/// one (`BENCH_HARDWARE_CLASS`); an unrecorded class says nothing to compare.
fn merge_filtered_run(
    mut doc: serde_json::Value,
    fresh: serde_json::Value,
    selected: &[&str],
    measured_runtimes: &[&str],
) -> Result<serde_json::Value> {
    for key in ["profile", "host"] {
        if doc[key] != fresh[key] {
            bail!(
                "bench/results.json was measured with {key} {} and this run is {key} {} -- \
                 a filtered run cannot merge across that; run without --case to replace the file",
                doc[key],
                fresh[key]
            );
        }
    }
    let recorded_class = |v: &serde_json::Value| {
        v["hardware_class"]
            .as_str()
            .filter(|c| !c.is_empty() && *c != "unknown")
            .map(str::to_string)
    };
    if let (Some(was), Some(now)) = (recorded_class(&doc), recorded_class(&fresh))
        && was != now
    {
        bail!(
            "bench/results.json was measured on hardware class {was:?} and this run is {now:?} -- \
             a filtered run cannot merge across that; run without --case to replace the file"
        );
    }

    let field = |v: &serde_json::Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let mut rows: Vec<serde_json::Value> = doc["results"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| {
            !(selected.contains(&field(r, "case").as_str())
                && measured_runtimes.contains(&field(r, "runtime").as_str()))
        })
        .collect();
    // A fresh row carries the version of the binary that measured it, beside
    // its commit stamp: the runtimes list keeps describing the full run
    // behind every other row.
    let fresh_runtimes = fresh["runtimes"].as_array().cloned().unwrap_or_default();
    rows.extend(
        fresh["results"]
            .as_array()
            .iter()
            .flat_map(|a| a.iter().cloned())
            .map(|mut row| {
                if let Some(rt) = fresh_runtimes
                    .iter()
                    .find(|rt| rt["name"] == row["runtime"])
                {
                    row["version"] = rt["version"].clone();
                }
                row
            }),
    );

    // Runtimes: the list names the binaries behind the main table's rows,
    // and most of them are the last full run's, so an entry is never
    // replaced -- re-measured rows say their own version. A runtime the
    // full run did not have joins when this run put a row under it; the
    // TypeScript section stamps its own.
    let mut runtimes: Vec<serde_json::Value> =
        doc["runtimes"].as_array().cloned().unwrap_or_default();
    let fresh_main_rows = fresh["results"].as_array().cloned().unwrap_or_default();
    for rt in fresh_runtimes {
        if fresh_main_rows.iter().any(|r| r["runtime"] == rt["name"])
            && !runtimes.iter().any(|r| r["name"] == rt["name"])
        {
            runtimes.push(rt);
        }
    }

    // Table order: by case, then by runtime column, so the merged file diffs
    // like a fresh one rather than growing an appendix.
    let case_index = |r: &serde_json::Value| {
        CASE_NAMES
            .iter()
            .position(|c| *c == field(r, "case"))
            .unwrap_or(usize::MAX)
    };
    let rt_index = |r: &serde_json::Value| {
        runtimes
            .iter()
            .position(|rt| rt["name"] == r["runtime"])
            .unwrap_or(usize::MAX)
    };
    rows.sort_by_key(|r| (case_index(r), rt_index(r)));

    doc["schema"] = fresh["schema"].clone();
    doc["results"] = serde_json::Value::Array(rows);
    doc["runtimes"] = serde_json::Value::Array(runtimes);
    if selected.contains(&TS_CASE) && !fresh["ts_cold_start"].is_null() {
        doc["ts_cold_start"] = fresh["ts_cold_start"].clone();
    }
    Ok(doc)
}

/// The runtimes with a row in the committed TypeScript section that a run
/// measuring only `measured` would not re-measure. `merge_filtered_run`
/// replaces that section whole (it stamps itself, so its rows cannot come
/// from two runs), which would delete their rows; `run` refuses up front
/// instead. Without `--compare` this is node's reference row.
fn ts_rows_a_rerun_would_drop(existing: &serde_json::Value, measured: &[&str]) -> Vec<String> {
    let mut dropped: Vec<String> = Vec::new();
    for row in existing["ts_cold_start"]["rows"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(rt) = row["runtime"].as_str()
            && !measured.contains(&rt)
            && !dropped.iter().any(|d| d == rt)
        {
            dropped.push(rt.to_string());
        }
    }
    dropped
}

// ------------------------------------------------------------ scripts

struct Scripts {
    cold_start: PathBuf,
    url_parse: PathBuf,
    http_throughput: PathBuf,
    http_keepalive_latency: PathBuf,
    fs_read: PathBuf,
    json_parse: PathBuf,
    crypto_hash: PathBuf,
    data_file: PathBuf,
    mcp_server: PathBuf,
    /// SDK server script for node/bun/deno comparison. None when no row
    /// needs it (`needs_sdk`) or the install failed.
    sdk_mcp_server: Option<PathBuf>,
}

/// `needs_sdk`: whether any row this run measures uses the SDK server (see
/// `uses_sdk_server`). Only then is `bench/sdk-fixtures` written and npm run:
/// an oam-only or `--case url-parse` run has no use for either and used to
/// reach the network for them anyway.
fn write_scripts(tmp: &Path, repo: &Path, needs_sdk: bool) -> Result<Scripts> {
    let cold_start = tmp.join("bench_cold_start.mjs");
    std::fs::write(&cold_start, "console.log('ok');\n")?;

    let url_parse = tmp.join("bench_url_parse.mjs");
    std::fs::write(
        &url_parse,
        r#"const N = 10000;
const urls = [
    'https://user:pass@example.com:8080/path/to/resource?q=1&r=2#frag',
    'http://localhost:3000/api/v2/users',
    'https://subdomain.example.org/a/b/c?x=hello%20world',
    'ftp://files.example.net/pub/docs/rfc.txt',
    'https://example.com',
];
const t0 = performance.now();
for (let i = 0; i < N; i++) {
    new URL(urls[i % urls.length]);
}
const elapsed = performance.now() - t0;
console.log(JSON.stringify({ elapsed_ms: elapsed }));
"#,
    )?;

    let http_throughput = tmp.join("bench_http_throughput.mjs");
    std::fs::write(
        &http_throughput,
        r#"import http from 'node:http';
const N = 200;
const server = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'text/plain' });
    res.end('ok');
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const port = server.address().port;
const base = `http://127.0.0.1:${port}`;
const t0 = performance.now();
for (let i = 0; i < N; i++) {
    const res = await fetch(`${base}/bench`);
    await res.text();
}
const elapsed = performance.now() - t0;
server.close();
console.log(JSON.stringify({ elapsed_ms: elapsed, requests: N, rps: (N / elapsed) * 1000 }));
"#,
    )?;

    // #183's loop: the per-request cost of a small fetch on a warm pooled
    // connection -- the path every keep-alive client takes, where a
    // regression in the transport's per-request work shows rather than
    // drowning in connection setup. 50 warm-up fetches, then 10 batches of
    // 200 sequential fetches of a 2-byte body; `elapsed_ms` is the median
    // batch's milliseconds PER REQUEST (min and every batch alongside).
    let http_keepalive_latency = tmp.join("bench_http_keepalive_latency.mjs");
    std::fs::write(
        &http_keepalive_latency,
        r#"import http from 'node:http';
const WARMUP = 50;
const BATCHES = 10;
const PER_BATCH = 200;
const server = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'text/plain' });
    res.end('ok');
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const url = `http://127.0.0.1:${server.address().port}/`;
const get = async () => {
    const res = await fetch(url);
    if ((await res.text()) !== 'ok') throw new Error('unexpected body');
};
for (let i = 0; i < WARMUP; i++) await get();
const perRequest = [];
for (let b = 0; b < BATCHES; b++) {
    const t0 = performance.now();
    for (let i = 0; i < PER_BATCH; i++) await get();
    perRequest.push((performance.now() - t0) / PER_BATCH);
}
server.closeAllConnections?.();
server.close();
const sorted = [...perRequest].sort((a, b) => a - b);
const median = (sorted[BATCHES / 2 - 1] + sorted[BATCHES / 2]) / 2;
console.log(JSON.stringify({ elapsed_ms: median, min_ms: sorted[0], batches_ms: perRequest }));
"#,
    )?;

    let fs_read = tmp.join("bench_fs_read.mjs");
    std::fs::write(
        &fs_read,
        r#"import fs from 'node:fs';
const filePath = process.argv[process.argv.length - 1];
const N = 1000;
const t0 = performance.now();
for (let i = 0; i < N; i++) {
    fs.readFileSync(filePath, 'utf8');
}
const elapsed = performance.now() - t0;
console.log(JSON.stringify({ elapsed_ms: elapsed, reads: N }));
"#,
    )?;

    let json_parse = tmp.join("bench_json_parse.mjs");
    std::fs::write(
        &json_parse,
        r#"const N = 1000;
const obj = { users: Array.from({ length: 100 }, (_, i) => ({
    id: i, name: `user_${i}`, email: `user${i}@example.com`,
    roles: ['admin', 'viewer'], meta: { created: '2026-01-01', active: true }
})) };
const text = JSON.stringify(obj);
const t0 = performance.now();
for (let i = 0; i < N; i++) {
    JSON.stringify(JSON.parse(text));
}
const elapsed = performance.now() - t0;
console.log(JSON.stringify({ elapsed_ms: elapsed, ops: N, bytes: text.length }));
"#,
    )?;

    let crypto_hash = tmp.join("bench_crypto_hash.mjs");
    std::fs::write(
        &crypto_hash,
        r#"import crypto from 'node:crypto';
const N = 1000;
const data = Buffer.alloc(65536, 0x42);
const t0 = performance.now();
for (let i = 0; i < N; i++) {
    crypto.createHash('sha256').update(data).digest();
}
const elapsed = performance.now() - t0;
console.log(JSON.stringify({ elapsed_ms: elapsed, ops: N, bytes_per_op: data.length }));
"#,
    )?;

    let data_file = tmp.join("bench_data.txt");
    std::fs::write(&data_file, "x".repeat(4096))?;

    // MCP cold-start server: a minimal oam:mcp server with one tool.
    // The bench spawns this, sends initialize, and measures time to response.
    let mcp_server = tmp.join("bench_mcp_server.mjs");
    std::fs::write(
        &mcp_server,
        r#"import { McpServer } from 'oam:mcp';
const server = new McpServer({ name: 'bench', version: '0.0.1' });
server.tool('noop', {
  description: 'No-op benchmark tool',
  parameters: {},
  handler: async () => ({ content: [{ type: 'text', text: 'ok' }] }),
});
server.serve({ transport: 'stdio' });
"#,
    )?;

    // SDK MCP server: equivalent server using @modelcontextprotocol/sdk for
    // --compare runs. We install the SDK into bench/sdk-fixtures/ (cached across
    // runs -- stable path avoids Defender scan churn during the bench itself).
    let sdk_mcp_server = needs_sdk
        .then(|| build_sdk_mcp_server(&repo.join("bench").join("sdk-fixtures")))
        .flatten();

    Ok(Scripts {
        cold_start,
        url_parse,
        http_throughput,
        http_keepalive_latency,
        fs_read,
        json_parse,
        crypto_hash,
        data_file,
        mcp_server,
        sdk_mcp_server,
    })
}

/// Ensures @modelcontextprotocol/sdk is installed in `fixtures_dir` at
/// `MCP_SDK_VERSION` and returns the path to the server script. The fixtures
/// dir is stable across runs (bench/sdk-fixtures/) so the install only happens
/// once per pin -- avoids Windows Defender scan churn polluting the benchmark
/// measurements. A dir holding another version is reinstalled to the pin.
///
/// Every way of returning `None` prints why, so the "skipped (SDK install
/// failed)" lines that follow have a cause on the console.
fn build_sdk_mcp_server(fixtures: &Path) -> Option<PathBuf> {
    let fail = |what: &str, e: &dyn std::fmt::Display| {
        println!("  sdk-fixtures: FAILED -- {what}: {e} (skipping SDK leg)");
    };
    if let Err(e) = std::fs::create_dir_all(fixtures) {
        fail(&format!("creating {}", fixtures.display()), &e);
        return None;
    }

    let server = fixtures.join("bench_sdk_server.mjs");

    // Always (re)write the script so changes to the fixture are picked up.
    std::fs::write(
        &server,
        r#"import { Server } from '@modelcontextprotocol/sdk/server/index.js';
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { ListToolsRequestSchema, CallToolRequestSchema } from '@modelcontextprotocol/sdk/types.js';

const server = new Server({ name: 'bench', version: '0.0.1' }, { capabilities: { tools: {} } });

server.setRequestHandler(ListToolsRequestSchema, async () => ({
  tools: [{ name: 'noop', description: 'No-op benchmark tool', inputSchema: { type: 'object', properties: {} } }],
}));

server.setRequestHandler(CallToolRequestSchema, async () => ({
  content: [{ type: 'text', text: 'ok' }],
}));

const transport = new StdioServerTransport();
await server.connect(transport);
"#,
    )
    .map_err(|e| fail(&format!("writing {}", server.display()), &e))
    .ok()?;

    // Skip npm install only when the PINNED version is what is installed. A
    // bare "is anything there" check kept whatever a box first installed.
    if installed_sdk_version(fixtures).as_deref() == Some(MCP_SDK_VERSION) {
        return Some(server);
    }

    // Minimal package.json so npm install works without warnings.
    std::fs::write(
        fixtures.join("package.json"),
        r#"{"name":"bench-sdk-fixtures","version":"0.0.0","private":true,"type":"module"}"#,
    )
    .map_err(|e| fail("writing package.json", &e))
    .ok()?;

    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };

    let spec = format!("@modelcontextprotocol/sdk@{MCP_SDK_VERSION}");
    print!("  sdk-fixtures: npm install {spec} ... ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let status = match Command::new(npm)
        .args(["install", "--save-exact", spec.as_str()])
        .current_dir(fixtures)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => status,
        // The line above is mid-`print!`; finish it with the reason.
        Err(e) => {
            println!("FAILED: could not run {npm}: {e} (skipping SDK leg)");
            return None;
        }
    };
    if !status.success() {
        println!("FAILED (skipping SDK leg)");
        return None;
    }
    // The rows are stamped with the pin, so the pin has to be what runs.
    if installed_sdk_version(fixtures).as_deref() != Some(MCP_SDK_VERSION) {
        println!("FAILED: the installed SDK is not {MCP_SDK_VERSION} (skipping SDK leg)");
        return None;
    }
    println!("ok");

    Some(server)
}

/// The `version` in the installed SDK's own `package.json` under
/// `fixtures`, or `None` when it is not installed (or unreadable).
fn installed_sdk_version(fixtures: &Path) -> Option<String> {
    let manifest = fixtures
        .join("node_modules")
        .join("@modelcontextprotocol")
        .join("sdk")
        .join("package.json");
    let text = std::fs::read_to_string(manifest).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(doc["version"].as_str()?.to_string())
}

/// The index in `names` of the runtime the `vs <runtime>` column compares
/// against: the first compared runtime after oam, skipping the synthetic
/// `oam_sdk` row (which is a measurement, not a baseline). `None` for an
/// oam-only run -- with or without the `oam_sdk` row -- so no ratio column is
/// printed and the `vs` column never names `oam_sdk`.
fn compare_baseline_index(names: &[&str]) -> Option<usize> {
    names
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, n)| **n != OAM_SDK_RUNTIME)
        .map(|(i, _)| i)
}

// ------------------------------------------------------------ table output

fn print_table(results: &[CaseResult], runtimes: &[Runtime], case_names: &[&str]) {
    println!();
    if runtimes.len() == 1 {
        println!(
            "{:<20} {:>10} {:>10} {:>10} {:>6}",
            "case", "median", "min", "max", "unit"
        );
        println!("{}", "-".repeat(60));
        for r in results {
            println!(
                "{:<20} {:>10.2} {:>10.2} {:>10.2} {:>6}",
                r.name, r.median, r.min, r.max, r.unit
            );
        }
    } else {
        let rt_names: Vec<&str> = runtimes.iter().map(|r| r.name.as_str()).collect();
        let baseline = compare_baseline_index(&rt_names);
        print!("{:<20}", "case");
        for name in &rt_names {
            print!(" {:>10}", name);
        }
        if let Some(b) = baseline {
            print!(" {:>8}", format!("vs {}", rt_names[b]));
        }
        println!();
        println!(
            "{}",
            "-".repeat(20 + rt_names.len() * 11 + if baseline.is_some() { 9 } else { 0 })
        );

        for case_name in case_names {
            print!("{:<20}", case_name);
            let mut medians: Vec<Option<f64>> = Vec::new();
            for rt in runtimes {
                let result = results
                    .iter()
                    .find(|r| r.name == *case_name && r.runtime == rt.name);
                match result {
                    Some(r) => {
                        // The row's own unit: mcp-idle-rss is MB, and a
                        // literal "ms" here printed megabytes as a time.
                        let cell = format!("{:.2}{}", r.median, r.unit);
                        print!(" {cell:>11}");
                        medians.push(Some(r.median));
                    }
                    None => {
                        print!(" {:>10}", "--");
                        medians.push(None);
                    }
                }
            }
            if let Some(b) = baseline {
                if let (Some(oam), Some(base)) = (medians[0], medians[b]) {
                    let ratio = oam / base;
                    print!(" {:>7.2}x", ratio);
                } else {
                    print!(" {:>8}", "--");
                }
            }
            println!();
        }
    }
    println!();
}

fn print_ts_table(ts: &TsSection) {
    println!(
        "{:<20} {:>10} {:>10} {:>10} {:>6}",
        TS_CASE, "median", "min", "max", "unit"
    );
    println!("{}", "-".repeat(60));
    for row in &ts.rows {
        let r = &row.result;
        println!(
            "{:<20} {:>10.2} {:>10.2} {:>10.2} {:>6}",
            ts_row_label(&r.runtime, &row.variant),
            r.median,
            r.min,
            r.max,
            r.unit
        );
    }
    println!();
}

// -------------------------------------------------------------- JSON output

/// `exe` is the binary's file name only. The results file is committed to a
/// public repo, and the full path is the measuring box's layout (a home
/// directory, a per-run staging dir under temp) -- it identifies the box and
/// tells a reader nothing the `name` and `version` beside it do not.
fn runtime_json(rt: &Runtime) -> serde_json::Value {
    let exe = rt
        .exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| rt.name.clone());
    serde_json::json!({
        "name": rt.name,
        "version": rt.version,
        "exe": exe,
    })
}

/// One result row. `commit` is per row because a `--case` run can leave rows
/// from different trees in one file; on a full run every row's equals the
/// header's.
fn case_row_json(r: &CaseResult, commit: Option<&str>) -> serde_json::Value {
    let mut row = serde_json::json!({
        "runtime": r.runtime,
        "case": r.name,
        "unit": r.unit,
        "iterations": r.iterations,
        "warmup_iterations": r.warmup_iterations,
        "samples": r.samples,
        "p50": r.p50,
        "p95": r.p95,
        "p99": r.p99,
        "min": r.min,
        "max": r.max,
    });
    if let Some(commit) = commit {
        row["commit"] = serde_json::Value::String(commit.to_string());
    }
    row
}

fn build_json(
    results: &[CaseResult],
    runtimes: &[Runtime],
    ts: Option<&TsSection>,
    commit: &str,
    profile: &str,
) -> serde_json::Value {
    let rt_info: Vec<serde_json::Value> = runtimes.iter().map(runtime_json).collect();
    let cases: Vec<serde_json::Value> = results
        .iter()
        .map(|r| {
            let mut row = case_row_json(r, Some(commit));
            // Per row, so it survives a `--case` merge beside the row's own
            // commit, and a file whose rows predate the pin claims nothing.
            if uses_sdk_server(&r.name, &r.runtime) {
                row["mcp_sdk"] = serde_json::Value::String(MCP_SDK_VERSION.to_string());
            }
            // Same reasoning: a row from before the timer changed claims none.
            if r.name == "cold-start" {
                row["clock"] = serde_json::Value::String(COLD_START_CLOCK.to_string());
            }
            row
        })
        .collect();

    let timestamp = chrono_utc_now();
    let host = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);

    let mut doc = serde_json::json!({
        "schema": "oam-bench/4",
        "timestamp": timestamp,
        "commit": commit,
        "host": host,
        // Opt-in free text (see the module doc); the stamp line prints it
        // when it is set.
        "hardware_class": hardware_class(std::env::var("BENCH_HARDWARE_CLASS").ok().as_deref()),
        "profile": profile,
        "warmup_iterations": 0,
        "runtimes": rt_info,
        "results": cases,
    });

    // The TypeScript section stamps itself: it is re-measured on its own by
    // `--case ts-cold-start`, and its rows are per cache state, not per
    // runtime, so they do not belong in `results`.
    if let Some(ts) = ts {
        let participants: Vec<serde_json::Value> = runtimes
            .iter()
            .filter(|rt| ts.rows.iter().any(|r| r.result.runtime == rt.name))
            .map(runtime_json)
            .collect();
        let rows: Vec<serde_json::Value> = ts
            .rows
            .iter()
            .map(|r| {
                let mut row = case_row_json(&r.result, None);
                row["variant"] = serde_json::Value::String(r.variant.clone());
                row
            })
            .collect();
        doc["ts_cold_start"] = serde_json::json!({
            "commit": commit,
            "profile": profile,
            "host": host,
            "timestamp": timestamp,
            "modules": TS_MODULES,
            "iterations": COLD_START_ITERS,
            "node_flag": ts.node_flag,
            "transpile_cache": TS_TRANSPILE_CACHE,
            "runtimes": participants,
            "rows": rows,
        });
    }
    doc
}

// ---------------------------------------------------------- markdown output

/// "`a`, `b` and `c`": case names as the generated prose lists them.
fn code_list(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => quoted.concat(),
    }
}

/// The two paragraphs of BENCHMARKS.md that say where each figure is taken
/// and in what order the runs go. The case lists come from `SCRIPT_TIMED_CASES`,
/// `MCP_CASES`, `BLOCK_SAMPLED_CASES` and `TS_CASE`, the lists `run` dispatches
/// on, so the text cannot claim an ordering the code does not use. It used to
/// say every case was interleaved and that only two were timed from outside.
fn sampling_paragraphs() -> String {
    let script_timed = code_list(&SCRIPT_TIMED_CASES);
    let mut harness_timed: Vec<&str> = BLOCK_SAMPLED_CASES
        .iter()
        .copied()
        .filter(|c| *c != RSS_CASE)
        .collect();
    harness_timed.extend(MCP_CASES.iter().copied().filter(|c| *c != RSS_CASE));
    harness_timed.push(TS_CASE);
    let harness_timed = code_list(&harness_timed);
    let interleaved = code_list(&MCP_CASES);
    let block_sampled = code_list(&BLOCK_SAMPLED_CASES);
    // The spawn-bound warning used to sit on the block-sampled list, which was
    // exactly the spawn-bound cases. The mcp trio is interleaved now, so the
    // warning names the cases it is still about (the spawn-bound ones), not
    // the ones that happen to be block-sampled.
    let spawn_bound = code_list(&{
        let mut v: Vec<&str> = BLOCK_SAMPLED_CASES.to_vec();
        v.extend(MCP_CASES.iter().copied().filter(|c| *c != RSS_CASE));
        v
    });
    [
        "The script-timed cases (",
        script_timed.as_str(),
        ") time themselves inside the runtime under test and print the figure, so ",
        "process start is not in it. ",
        harness_timed.as_str(),
        " are timed by the harness from outside, from process spawn or from the ",
        "request it sends, and `",
        RSS_CASE,
        "` is a memory reading the harness takes from outside. A runtime that is not ",
        "on PATH is skipped, never estimated. The profile and host are recorded in the ",
        "line below, because a debug build against release Node is not a comparison; ",
        "set `BENCH_HARDWARE_CLASS` (free text naming a class of machine, never a ",
        "host) to have the hardware recorded beside them.\n\n",
        "Every figure is a MEDIAN over repeated process runs, and the per-case sample ",
        "count sits in the `iterations` field of ",
        "[`bench/results.json`](bench/results.json) alongside min/max/p95/p99 and the ",
        "raw samples -- read those before drawing a conclusion from a gap of a few ",
        "percent. How the runs are ordered depends on the case. The script-timed cases ",
        "(",
        script_timed.as_str(),
        "), ",
        interleaved.as_str(),
        " and `",
        TS_CASE,
        "` are interleaved: one run of each runtime (for `",
        TS_CASE,
        "`, of each row) per round, so background load that drifts over the run lands ",
        "on all of them rather than on whichever was measured last; their ratios ",
        "survive it, the absolute numbers do not. ",
        block_sampled.as_str(),
        " is NOT interleaved: all of one runtime's samples are taken before the next ",
        "runtime starts, so a load spike during one runtime's block moves that case's ",
        "ratio too. ",
        spawn_bound.as_str(),
        " are the spawn-bound cases, the ones most sensitive to load -- check them ",
        "against the interleaved cases before believing a shift in one. Do not compare ",
        "absolute figures across two runs on a machine that was doing different things ",
        "each time -- compare the ratios of the interleaved cases, or re-measure both ",
        "on a quiet box.\n\n",
    ]
    .concat()
}

/// Render BENCHMARKS.md from the results document. Takes the JSON rather than
/// this run's structs so a `--case` merge and a full run render through one
/// path, and so the file can be regenerated from `bench/results.json` alone.
fn build_markdown(doc: &serde_json::Value) -> String {
    let text = |v: &serde_json::Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let num = |v: &serde_json::Value, k: &str| v[k].as_f64().unwrap_or(f64::NAN);
    let commit = text(doc, "commit");
    let profile = text(doc, "profile");
    let host = text(doc, "host");
    let runtimes: Vec<(String, String)> = doc["runtimes"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|rt| (text(rt, "name"), text(rt, "version")))
                .collect()
        })
        .unwrap_or_default();
    let results: Vec<&serde_json::Value> = doc["results"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let find = |case: &str, runtime: &str| {
        results
            .iter()
            .copied()
            .find(|r| r["case"] == case && r["runtime"] == runtime)
    };

    let mut md = String::new();
    md.push_str("# Benchmarks\n\n");
    // The invocation has to be one a reader can paste. `cargo xtask bench`
    // needs a cargo alias configured; the portable spelling works from a bare
    // checkout, which is what someone reproducing these numbers has.
    md.push_str("Generated by `cargo run -p xtask -- bench` -- do not edit by hand.\n");
    md.push_str("Machine-readable twin: [`bench/results.json`](bench/results.json).\n\n");
    // Numbers without a method are a claim, not a measurement.
    // From `COMPARE_RUNTIMES`, the list `discover_runtimes` walks.
    let compared = match COMPARE_RUNTIMES.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => COMPARE_RUNTIMES.concat(),
    };
    md.push_str(&format!(
        "## Reproducing this\n\n\
         These are from one machine and are not a leaderboard -- run them on yours:\n\n\
         ```sh\n\
         cargo run -p xtask -- bench --release            # oam only\n\
         cargo run -p xtask -- bench --release --compare  # also {compared}, whichever are on PATH\n\
         ```\n\n"
    ));
    md.push_str(concat!(
        "`--release` is load-bearing, and a prior `cargo build --release` does not imply ",
        "it: without the flag the harness builds and measures the DEBUG oam binary against ",
        "the installed release builds of the other runtimes, which is not a comparison. Every run stamps its ",
        "profile on the `Commit ... | <profile> | host ...` line below -- if that reads ",
        "`debug`, discard the numbers and re-run with `--release`.\n\n",
        "The oam binary is copied out of `target/` and exec'd once before timing starts. ",
        "A build directory is not a stable place to measure from: a concurrent `cargo ",
        "build` replaces the binary mid-run, and fresh bytes are cold where the installed ",
        "runtimes it is compared against are warm -- an asymmetry that ",
        "lands entirely on the one binary under test. Staging gives the run a private copy ",
        "nothing else is writing to. It is a file copy, needs no privileges, and changes no ",
        "result when nothing is rebuilding concurrently. If you hand-roll a ",
        "`target/release/oam` invocation while a build is running, that is why yours will ",
        "disagree.\n\n",
    ));
    md.push_str(&sampling_paragraphs());
    md.push_str(concat!(
        "Where another runtime wins, the table says so -- see ",
        "[docs/why-oam.md](docs/why-oam.md) for the workloads oam is and is not aimed ",
        "at.\n\n",
        "`--case <name>` (repeatable) measures only those cases and merges them into the ",
        "committed files instead of rewriting them: the `Commit` line below keeps describing ",
        "the last full run, every re-measured row is stamped with its own commit and listed ",
        "under the table, and the TypeScript section carries its own stamp. It is how one ",
        "case gets re-measured after a change without re-stamping numbers that did not ",
        "move.\n\n",
    ));
    // `hardware_class` is opt-in (BENCH_HARDWARE_CLASS); "unknown" is the
    // unset value and says nothing worth a column.
    let hardware = doc["hardware_class"]
        .as_str()
        .filter(|h| !h.is_empty() && *h != "unknown")
        .map(|h| format!(" | {h}"))
        .unwrap_or_default();
    md.push_str(&format!(
        "Commit `{commit}` | {profile} | host {host}{hardware}\n\n"
    ));

    md.push_str("## Runtimes\n\n");
    for (name, version) in &runtimes {
        md.push_str(&format!("- **{name}** {version}\n"));
    }
    md.push('\n');

    md.push_str("## Results\n\n");
    // Not "all times in milliseconds": mcp-idle-rss is megabytes, and it sat
    // under that sentence unlabelled. Each row's own `unit` decides.
    md.push_str(
        "Milliseconds, except where a row's label names another unit. Lower is better.\n\n",
    );
    // `case` as the table prints it: the bare name for a millisecond row,
    // `name (UNIT)` for any other unit recorded on one of the case's rows.
    let case_label = |case: &str| {
        let unit = results
            .iter()
            .copied()
            .filter(|r| r["case"] == case)
            .find_map(|r| r["unit"].as_str())
            .unwrap_or("ms");
        if unit == "ms" {
            case.to_string()
        } else {
            format!("{case} ({unit})")
        }
    };

    // The `vs` baseline is the first compared runtime after oam -- skipping
    // `oam_sdk`, which is a measurement, not a baseline. `None` on an oam-only
    // run: one runtime keeps the Median/Min/Max shape; oam + oam_sdk prints
    // the column form with no `vs` column (the oam_sdk cell reads `--` for
    // every non-mcp case).
    let rt_names: Vec<&str> = runtimes.iter().map(|(name, _)| name.as_str()).collect();
    let baseline = compare_baseline_index(&rt_names);
    if runtimes.len() == 1 {
        md.push_str("| Case | Median | Min | Max |\n");
        md.push_str("|---|--:|--:|--:|\n");
        for case_name in main_cases() {
            if let Some(r) = find(case_name, &runtimes[0].0) {
                md.push_str(&format!(
                    "| {} | {:.2} | {:.2} | {:.2} |\n",
                    case_label(case_name),
                    num(r, "p50"),
                    num(r, "min"),
                    num(r, "max")
                ));
            }
        }
    } else {
        md.push_str("| Case |");
        for (name, _) in &runtimes {
            md.push_str(&format!(" {name} |"));
        }
        if let Some(b) = baseline {
            md.push_str(&format!(" vs {} |", runtimes[b].0));
        }
        md.push_str("\n|---|");
        for _ in &runtimes {
            md.push_str("--:|");
        }
        if baseline.is_some() {
            md.push_str("--:|");
        }
        md.push('\n');

        for case_name in main_cases() {
            md.push_str(&format!("| {} |", case_label(case_name)));
            let mut medians: Vec<Option<f64>> = Vec::new();
            for (name, _) in &runtimes {
                match find(case_name, name) {
                    Some(r) => {
                        let median = num(r, "p50");
                        md.push_str(&format!(" {median:.2} |"));
                        medians.push(Some(median));
                    }
                    None => {
                        md.push_str(" -- |");
                        medians.push(None);
                    }
                }
            }
            if let Some(b) = baseline {
                if let (Some(oam), Some(base)) = (medians[0], medians[b]) {
                    let ratio = oam / base;
                    md.push_str(&format!(" {ratio:.2}x |"));
                } else {
                    md.push_str(" -- |");
                }
            }
            md.push('\n');
        }
    }

    // Rows a `--case` run replaced describe a different tree than the header
    // line. Say which, or the stamp above silently covers numbers it did not
    // produce.
    let remeasured: Vec<String> = main_cases()
        .flat_map(|case| runtimes.iter().map(move |(name, _)| (case, name)))
        .filter_map(|(case, name)| {
            let row = find(case, name)?;
            let row_commit = row["commit"].as_str()?;
            let version = row["version"]
                .as_str()
                .map(|v| format!(" ({v})"))
                .unwrap_or_default();
            (row_commit != commit).then(|| format!("{case}/{name} at `{row_commit}`{version}"))
        })
        .collect();
    if !remeasured.is_empty() {
        md.push_str(&format!(
            "\nRe-measured by a filtered run (`--case`), so from a different tree than the \
             `Commit` line above: {}.\n",
            remeasured.join(", ")
        ));
    }
    md.push('\n');

    if let Some(ts) = doc.get("ts_cold_start").filter(|v| !v.is_null()) {
        push_ts_markdown(&mut md, ts);
    }

    md.push_str("## Cases\n\n");
    md.push_str("- **cold-start** -- wall-clock time from process spawn to exit (`console.log('ok')`), taken the instant the process's output pipes close. Measured by the harness, not JS.");
    // Keyed on the rows, like the transpile-cache caveat below: only a row
    // without the `clock` stamp is from the old timer.
    let old_clock: Vec<String> = results
        .iter()
        .copied()
        .filter(|r| r["case"] == "cold-start" && r["clock"].is_null())
        .map(|r| text(r, "runtime"))
        .collect();
    if !old_clock.is_empty() {
        md.push_str(&format!(
            " The {} row(s) predate that clock: they were timed around a 50 ms exit poll, \
             which rounds every sample up to the next poll, so their figures and ratios are \
             poll counts; re-measure with `--case cold-start` before quoting them.",
            old_clock.join(", ")
        ));
    }
    md.push('\n');
    md.push_str(
        "- **url-parse** -- 10,000 `new URL()` constructions across 5 representative URLs.\n",
    );
    md.push_str("- **http-throughput** -- node:http server + fetch client, 200 sequential requests on loopback.\n");
    md.push_str("- **http-keepalive-latency** -- milliseconds PER REQUEST of a small fetch on one warm pooled connection: node:http server on loopback, 50 warm-up fetches, then 10 batches of 200 sequential fetches of a 2-byte body; the median batch per run. The transport's per-request work, without connection setup (#183).\n");
    md.push_str("- **fs-read** -- `fs.readFileSync` of a 4KB file, 1,000 iterations.\n");
    md.push_str("- **json-parse** -- `JSON.parse(JSON.stringify(obj))` round-trip on a 100-user payload, 1,000 iterations.\n");
    md.push_str("- **crypto-hash** -- `crypto.createHash('sha256').update(64KB).digest()`, 1,000 iterations.\n");
    // The SDK version, from the rows that recorded one (`mcp_sdk`). Rows
    // measured before the pin carry none, and the legend then claims none.
    let mut sdk_versions: Vec<&str> = results
        .iter()
        .copied()
        .filter_map(|r| r["mcp_sdk"].as_str())
        .collect();
    sdk_versions.sort_unstable();
    sdk_versions.dedup();
    let sdk_note = if sdk_versions.is_empty() {
        String::new()
    } else {
        format!(", version {}", sdk_versions.join(" / "))
    };
    md.push_str(&format!("- **mcp-cold-start** -- wall-clock from process spawn to the first MCP `initialize` response via stdio. oam uses the built-in `oam:mcp` virtual module; other runtimes use `@modelcontextprotocol/sdk` (same noop tool, same transport{sdk_note}).\n"));
    md.push_str("- **mcp-idle-rss** -- resident set size (MB) after `initialize` completes and the server is idle, waiting for the next request. Measures runtime memory overhead of a hosted MCP server.\n");
    md.push_str("- **mcp-first-call-latency** -- wall-clock from sending `tools/call` to receiving the response, on an already-initialized server. Measures warm-path dispatch latency (no cold-start cost).\n");
    // The `oam_sdk` row only when the table actually carries one: a run
    // without it (no SDK install, or a filtered non-mcp run) claims nothing.
    if runtimes.iter().any(|(name, _)| name == OAM_SDK_RUNTIME) {
        md.push_str(&format!(
            "- **{OAM_SDK_RUNTIME}** -- the oam binary running the same \
             `@modelcontextprotocol/sdk` server the node/bun rows use (not the built-in \
             `oam:mcp`). It separates \"oam is fast because of `oam:mcp`\" from \"the oam \
             runtime is fast\"; measured on the mcp-* cases only, so every other case reads \
             `--`.\n"
        ));
    }
    md.push_str(&format!(
        "- **{TS_CASE}** -- wall-clock from process spawn to the first stdout line of a generated \
         {TS_MODULES}-module TypeScript graph, one row per bytecode-cache state for oam with node \
         as the reference. Published in the TypeScript load path section above, which carries \
         its own stamp.\n"
    ));

    md
}

/// The `ts-cold-start` section: its own stamp line, table and legend.
fn push_ts_markdown(md: &mut String, ts: &serde_json::Value) {
    let text = |v: &serde_json::Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let num = |v: &serde_json::Value, k: &str| v[k].as_f64().unwrap_or(f64::NAN);
    let versions: Vec<String> = ts["runtimes"]
        .as_array()
        .map(|a| a.iter().map(|rt| text(rt, "version")).collect())
        .unwrap_or_default();
    let rows = ts["rows"].as_array().cloned().unwrap_or_default();
    let node_flag = ts["node_flag"].as_str();
    let has_node = rows.iter().any(|r| r["runtime"] == "node");

    md.push_str("## TypeScript load path\n\n");
    md.push_str(&format!(
        "Commit `{}` | {} | host {}",
        text(ts, "commit"),
        text(ts, "profile"),
        text(ts, "host")
    ));
    for version in &versions {
        md.push_str(&format!(" | {version}"));
    }
    md.push_str("\n\n");
    md.push_str(&format!(
        "`{TS_CASE}`: wall-clock from process spawn to the first stdout line of `main.ts`, the \
         entry of a generated graph of {} `.ts` modules (interfaces, generics, a const-object \
         `as const` in place of an enum, `import type`, a few inner functions each) that import \
         each other in a chain plus a fan-out from the entry. oam runs it as \
         `oam run main.ts --no-check` in three cache states, one row each; node runs it once, as \
         installed, for reference. Median over {} runs per row, the rows sampled round-robin, one \
         run of each row per round. Milliseconds, lower is better. Each label was checked rather \
         than assumed: a no-cache run that leaves a `.v8c` blob, a cold run that leaves none, a \
         warm run that adds or rewrites one, or a row whose first line disagrees with another \
         row's fails the row instead of publishing. The stamp above is this section's own -- \
         `--case {TS_CASE} --compare` re-measures it alone, without touching the table above \
         (without `--compare` the run is refused rather than drop the node row).\n\n",
        ts["modules"], ts["iterations"]
    ));

    md.push_str("| Row | Median | Min | Max | p95 |\n|---|--:|--:|--:|--:|\n");
    for r in &rows {
        md.push_str(&format!(
            "| {} | {:.2} | {:.2} | {:.2} | {:.2} |\n",
            ts_row_label(&text(r, "runtime"), &text(r, "variant")),
            num(r, "p50"),
            num(r, "min"),
            num(r, "max"),
            num(r, "p95")
        ));
    }
    md.push('\n');

    md.push_str(
        "- **oam no-cache** -- `OAM_CODE_CACHE=0`, fresh `OAM_CACHE_DIR` every run: the `.ts` -> JS \
         transpile (oxc) plus a full V8 compile; no bytecode is produced, written or read. The floor \
         without the cache.\n",
    );
    md.push_str(
        "- **oam cold** -- caches on, fresh `OAM_CACHE_DIR` every run: a project's first run, which \
         also serializes and writes the bytecode. Its gap above no-cache is the price of producing \
         the cache.\n",
    );
    // The committed BENCHMARKS.md carried this text (edited there when the
    // transpile cache shipped) while the generator still wrote the
    // pre-cache one, so a `--case` run reverted it.
    md.push_str(
        "- **oam warm** -- caches on, one `OAM_CACHE_DIR` primed by an untimed run and reused: every \
         run after the first. Its gap below no-cache is what consuming the cache saves. Both \
         caches are warm on this row: the V8 bytecode cache and, since the transpile cache \
         shipped, the oxc output for project files too (`OAM_TRANSPILE_CACHE`, on by default, \
         content-addressed by source text plus transpile settings).",
    );
    // The caveat is about ONE measurement, so it is keyed on that measurement
    // and not printed unconditionally: a section this harness measured records
    // the transpile-cache state it pinned (`ts_cmd`), and only a section
    // without that record is the older one the caveat describes. Printed
    // always, it told the reader to re-measure and then said the same thing
    // about the fresh measurement.
    if ts["transpile_cache"].is_null() {
        md.push_str(
            " The measurement above predates the transpile cache and so still describes a row \
             that re-ran oxc every time; re-measure with `--case ts-cold-start` before quoting \
             this row.",
        );
    }
    md.push('\n');
    match node_flag {
        Some(flag) if has_node && flag == NODE_TS_NATIVE => md.push_str(
            "- **node** -- `node main.ts` as installed, no flag, `NODE_COMPILE_CACHE` unset: the \
             fixture is erasable-only TypeScript (interfaces, `import type`, type aliases and a \
             const-object in place of an enum), which Node 22.18+ / 24 / 25 / 26 strip natively.\n",
        ),
        Some(flag) if has_node => {
            md.push_str(&format!(
                "- **node** -- `node {flag} main.ts` as installed, `NODE_COMPILE_CACHE` unset."
            ));
            if flag == "--experimental-transform-types" {
                md.push_str(
                    " Strip-only mode (`--experimental-strip-types`) rejects the fixture's enums with \
                     `ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX`, so the reference is transform mode.",
                );
            }
            md.push('\n');
        }
        _ => md.push_str(
            "- **node** -- no row: node was not on PATH, `--compare` was not passed, or no \
             TypeScript mode (no flag, `--experimental-strip-types`, \
             `--experimental-transform-types`) ran the fixture; the run's console output says \
             which.\n",
        ),
    }
    md.push('\n');
}

// -------------------------------------------------------- shared helpers

// `repo_root`, `ensure_oam_built`, `capture_version`, `git_short_commit` and
// `run_with_timeout` (with its `Captured`) live in `conformance` and are
// imported at the top of this file rather than
// re-declared here. They used to be copy-pasted into both modules, and the
// copies DIVERGED: on 2026-08-04 conformance's `ensure_oam_built` was fixed to
// always invoke cargo (an existing-but-stale binary was silently measured for
// weeks), and bench's copy kept the `if !exe.is_file()` guard the fix removed.
// A bench run therefore measured whatever binary happened to be sitting in
// target/ and stamped it with today's HEAD -- a plausible number attributed to
// code it did not come from, which is worse than a loud failure. One
// definition means the next fix cannot land in only half the callers.

/// ISO 8601 UTC timestamp of now, from the system clock.
///
/// Computed here rather than by spawning `date`: Windows has no `date.exe`
/// (it is a cmd builtin), so outside a shell with Git's tools on PATH the
/// spawn failed and the results file got an empty timestamp, silently.
fn chrono_utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    utc_timestamp(secs)
}

/// `secs` since the Unix epoch as `YYYY-MM-DDTHH:MM:SSZ` (proleptic Gregorian,
/// no leap seconds -- the same reading `date -u` gives).
fn utc_timestamp(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    // Days since 1970-01-01 to a civil date, counting in 400-year eras that
    // start on 0000-03-01 so the leap day is the last day of a year.
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153; // 0 = March
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod timestamp_tests {
    use super::utc_timestamp;

    #[test]
    fn epoch_seconds_render_as_iso_8601_utc() {
        assert_eq!(utc_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_timestamp(86_399), "1970-01-01T23:59:59Z");
        // A leap day in a century year that IS a leap year, and the day after.
        assert_eq!(utc_timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_timestamp(951_868_800), "2000-03-01T00:00:00Z");
        assert_eq!(utc_timestamp(1_700_000_000), "2023-11-14T22:13:20Z");
        // Year boundary.
        assert_eq!(utc_timestamp(1_704_067_199), "2023-12-31T23:59:59Z");
        assert_eq!(utc_timestamp(1_704_067_200), "2024-01-01T00:00:00Z");
    }
}

/// Every document that quotes the benchmark table must name the run that
/// produced `bench/results.json`.
///
/// `BENCHMARKS.md` is generated from that file, but `docs/why-oam.md` and
/// `docs/blog/why-oam.md` re-state the same numbers in hand-written prose, and
/// nothing forced the three to agree. On 2026-08-10 they carried numbers from
/// three DIFFERENT runs simultaneously: the blog said "the committed table in
/// `BENCHMARKS.md` is generated ... at commit `b078584`" and then printed a
/// table that was not the one in `BENCHMARKS.md` -- which was `f096b5d`, a
/// different oam version, and measured under load (its cold-start was ~2x both
/// neighbouring runs, against a ~10% within-run spread). A reader who checked
/// the cited source found it contradicted the citation.
///
/// Comparing against `results.json` rather than against git HEAD is deliberate.
/// The invariant is "every doc describes the run it quotes", which stays true
/// across later commits that do not re-run the bench; gating on HEAD would go
/// red on the next unrelated commit and train people to ignore it.
#[cfg(test)]
mod bench_doc_stamp {
    use serde_json::Value;

    const RESULTS: &str = include_str!("../../bench/results.json");

    /// Every doc that quotes the table, with its contents baked in so the test
    /// needs no filesystem and no repo-root discovery.
    const DOCS: &[(&str, &str)] = &[
        ("BENCHMARKS.md", include_str!("../../BENCHMARKS.md")),
        ("docs/why-oam.md", include_str!("../../docs/why-oam.md")),
        (
            "docs/blog/why-oam.md",
            include_str!("../../docs/blog/why-oam.md"),
        ),
    ];

    fn results() -> Value {
        serde_json::from_str(RESULTS).expect("bench/results.json parses as JSON")
    }

    #[test]
    fn every_bench_doc_names_the_run_it_quotes() {
        let results = results();
        let commit = results["commit"]
            .as_str()
            .expect("bench/results.json carries a `commit` field");
        assert!(
            !commit.is_empty() && commit != "unknown",
            "bench/results.json records commit `{commit}`, which names no run. \
             Regenerate: cargo run -p xtask -- bench --release --compare",
        );

        let needle = format!("`{commit}`");
        let stale: Vec<&str> = DOCS
            .iter()
            .filter(|(_, body)| !body.contains(&needle))
            .map(|(path, _)| *path)
            .collect();

        assert!(
            stale.is_empty(),
            "bench/results.json is from commit `{commit}`, but these docs do not \
             cite it: {stale:?}.\nThey quote the benchmark table, so each one has to \
             say which run the numbers came from -- otherwise they drift apart \
             silently, which is exactly what happened on 2026-08-10.\nFix by \
             re-running `cargo run -p xtask -- bench --release --compare` (that \
             rewrites BENCHMARKS.md) and hand-updating the prose docs to match.",
        );
    }

    #[test]
    fn quoted_numbers_come_from_a_release_build() {
        let profile = results()["profile"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert_eq!(
            profile, "release",
            "bench/results.json was measured on a `{profile}` build. A debug oam \
             against release builds of the other runtimes is not a comparison, and these \
             numbers are published. Re-run with --release.",
        );
    }
}

#[cfg(all(test, target_os = "windows"))]
mod rss_parse_tests {
    // The production parse itself (`process_rss_bytes` calls it), not a copy:
    // a regression there fails these tests.
    use super::parse_tasklist_rss_kb;

    #[test]
    fn thousands_separator_does_not_scramble_the_value() {
        // Verbatim `tasklist /FO CSV /NH` output. The memory field carries a
        // thousands separator, which the previous splitn-on-',' parse cut in
        // half and rejoined backwards: 22,220 K came out as 22022.
        let real = r#""System","4","Services","0","22,220 K""#;
        assert_eq!(parse_tasklist_rss_kb(real), Some(22220));

        // Bigger values are where the old parse went furthest wrong: this one
        // reported 79284 (77.4 MB) for a process actually holding 82.8 MB.
        let big = r#""oam.exe","31448","Console","1","84,792 K""#;
        assert_eq!(parse_tasklist_rss_kb(big), Some(84792));

        // Millions carry two separators -- the old parse kept only two of the
        // three fragments and dropped the leading digits entirely.
        let huge = r#""chrome.exe","9012","Console","1","1,234,567 K""#;
        assert_eq!(parse_tasklist_rss_kb(huge), Some(1234567));

        // Under 1000 K there is no separator at all, which is the ONLY shape
        // the old parse got right -- hence it looked like it worked.
        let small = r#""tiny.exe","7","Console","1","840 K""#;
        assert_eq!(parse_tasklist_rss_kb(small), Some(840));
    }

    #[test]
    fn a_dead_pid_yields_none_rather_than_a_bogus_number() {
        // tasklist prints this to stdout when the filter matches nothing. It
        // must not parse as a memory figure.
        let gone = "INFO: No tasks are running which match the specified criteria.";
        assert_eq!(parse_tasklist_rss_kb(gone), None);
        assert_eq!(parse_tasklist_rss_kb(""), None);
    }
}

/// Platform-independent checks on what the harness records and accepts.
/// The first two sat in the Windows-only module above although neither
/// touches tasklist, so a results file regenerated and gated on the mac or
/// linux leg was never checked for local paths.
#[cfg(test)]
mod record_tests {
    use super::{RpcLine, classify_rpc_line, installed_sdk_version, is_batch_wrapper};
    use std::path::Path;

    #[test]
    fn runtime_json_records_the_file_name_not_the_local_path() {
        let dir = std::env::temp_dir().join("oam-bench-stage-0");
        let rt = super::Runtime {
            name: "oam".to_string(),
            exe: dir.join("oam-bin"),
            version: "oam 0.0.0".to_string(),
        };
        let json = super::runtime_json(&rt);
        assert_eq!(json["exe"], "oam-bin");
        assert_eq!(json["name"], "oam");
        assert_eq!(json["version"], "oam 0.0.0");
    }

    /// The committed results file must not carry a directory in any `exe`.
    #[test]
    fn committed_results_carry_no_local_paths() {
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../../bench/results.json")).expect("results parse");
        for list in [&doc["runtimes"], &doc["ts_cold_start"]["runtimes"]] {
            for rt in list.as_array().into_iter().flatten() {
                let exe = rt["exe"].as_str().unwrap_or("");
                assert!(
                    !exe.contains('/') && !exe.contains('\\'),
                    "bench/results.json records a path in `exe`: {exe}"
                );
            }
        }
    }

    /// The clock must stop on the successful response to the request that
    /// was sent, and on nothing else. Every non-`Answer` line here used to
    /// count as one.
    #[test]
    fn only_the_matching_successful_response_answers_a_request() {
        let ok = r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"ok"}]}}"#;
        assert_eq!(classify_rpc_line(ok, 2), RpcLine::Answer);
        // The reader thread hands lines over with their newline.
        assert_eq!(classify_rpc_line(&format!("{ok}\r\n"), 2), RpcLine::Answer);
        // An empty result object is still a result (`initialize` aside, a
        // server may answer `{}`).
        let empty = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        assert_eq!(classify_rpc_line(empty, 1), RpcLine::Answer);

        // Not the response: keep waiting.
        for unrelated in [
            // the response to a different request
            ok,
            // a notification
            r#"{"jsonrpc":"2.0","method":"notifications/message","params":{}}"#,
            // a request FROM the server whose id collides with ours
            r#"{"jsonrpc":"2.0","id":1,"method":"roots/list"}"#,
            // a log line on stdout
            "server listening on stdio",
            // a string id is not our numeric one
            r#"{"jsonrpc":"2.0","id":"1","result":{}}"#,
        ] {
            assert_eq!(
                classify_rpc_line(unrelated, 1),
                RpcLine::Unrelated,
                "{unrelated}"
            );
        }

        // The response, reporting a failure: the sample fails.
        let refused = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Unsupported protocol version"}}"#;
        match classify_rpc_line(refused, 1) {
            RpcLine::Failed(why) => {
                assert!(why.contains("Unsupported protocol version"), "{why}");
            }
            other => panic!("an error reply classified as {other:?}"),
        }
        let tool_error = r#"{"jsonrpc":"2.0","id":2,"result":{"isError":true,"content":[{"type":"text","text":"Unknown tool: noop"}]}}"#;
        match classify_rpc_line(tool_error, 2) {
            RpcLine::Failed(why) => assert!(why.contains("Unknown tool"), "{why}"),
            other => panic!("a tool error classified as {other:?}"),
        }
        let neither = r#"{"jsonrpc":"2.0","id":1}"#;
        assert!(matches!(classify_rpc_line(neither, 1), RpcLine::Failed(_)));
    }

    /// `Command` runs these through cmd.exe, so the child is not the runtime.
    #[test]
    fn batch_wrappers_are_recognised_by_extension() {
        assert!(is_batch_wrapper(Path::new("bun.cmd")));
        assert!(is_batch_wrapper(
            Path::new("dir").join("node.BAT").as_path()
        ));
        assert!(!is_batch_wrapper(Path::new("bun.exe")));
        assert!(!is_batch_wrapper(Path::new("bun")));
        // A dotted directory is not an extension of the file.
        assert!(!is_batch_wrapper(
            Path::new("tools.cmd").join("bun").as_path()
        ));
    }

    /// The pin is compared against what is installed, not against "anything
    /// is installed".
    #[test]
    fn installed_sdk_version_reads_the_sdk_manifest() {
        let base = std::env::temp_dir().join(format!("oam-bench-sdk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(installed_sdk_version(&base), None);

        let sdk = base
            .join("node_modules")
            .join("@modelcontextprotocol")
            .join("sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::write(
            sdk.join("package.json"),
            r#"{"name":"@modelcontextprotocol/sdk","version":"9.8.7"}"#,
        )
        .unwrap();
        assert_eq!(installed_sdk_version(&base).as_deref(), Some("9.8.7"));

        // A manifest that does not parse is "not installed", so the harness
        // reinstalls rather than trusting it.
        std::fs::write(sdk.join("package.json"), "{").unwrap();
        assert_eq!(installed_sdk_version(&base), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// `process_rss_bytes` against a live PID (this test process), so each OS leg
/// runs its own arm end to end: tasklist on Windows, /proc VmRSS on Linux,
/// sysinfo on macOS. Plus the Linux arm's pure parse, which compiles under
/// `test` on every host.
#[cfg(test)]
mod rss_live_tests {
    use super::{parse_proc_status_vmrss_kb, process_rss_bytes};

    #[test]
    fn own_pid_reports_a_byte_count_in_a_sane_range() {
        let bytes = process_rss_bytes(std::process::id())
            .expect("RSS of the running test process must be readable");
        // A Rust test binary with std, serde_json and the test harness loaded
        // holds several MiB resident on every OS. The tasklist and VmRSS arms
        // both report kB; a dropped `* 1024` would land this in the kB range
        // (a few thousand to tens of thousands), far under 2 MiB.
        const MIB: u64 = 1024 * 1024;
        assert!(
            bytes >= 2 * MIB,
            "RSS {bytes} bytes is implausibly small for a live process -- kB reported as bytes?"
        );
        // Ceiling: this process holds roughly 7-50 MiB resident, so a `* 1024`
        // applied twice (or to a figure already in bytes) reads as at least
        // 1 GiB -- measured: the double-scaled mutant reported ~7.4 GiB.
        assert!(
            bytes < 1024 * MIB,
            "RSS {bytes} bytes is implausibly large for a test process -- unit scaled twice?"
        );
    }

    #[test]
    fn vmrss_parse_reads_the_kb_field() {
        // Shape of a real /proc/<pid>/status excerpt: VmRSS is not the first
        // Vm* line, and VmHWM (peak) precedes it with a larger value.
        let status = "Name:\tcargo\nUmask:\t0022\nState:\tS (sleeping)\n\
                      VmPeak:\t  123456 kB\nVmSize:\t  120000 kB\n\
                      VmHWM:\t   30000 kB\nVmRSS:\t   12345 kB\nRssAnon:\t    8000 kB\n";
        assert_eq!(parse_proc_status_vmrss_kb(status), Some(12345));
    }

    #[test]
    fn vmrss_parse_without_the_line_yields_none() {
        // Kernel threads (and zombies) carry no VmRSS line at all.
        let kthread = "Name:\tkworker/0:1\nState:\tI (idle)\nThreads:\t1\n";
        assert_eq!(parse_proc_status_vmrss_kb(kthread), None);
        assert_eq!(parse_proc_status_vmrss_kb(""), None);
        // A malformed value must not turn into a number.
        assert_eq!(parse_proc_status_vmrss_kb("VmRSS:\n"), None);
        assert_eq!(parse_proc_status_vmrss_kb("VmRSS:\t abc kB\n"), None);
    }
}

/// The `--case` path and the ts-cold-start fixture, exercised without
/// spawning a runtime. What these protect: a filtered run must never move the
/// header stamp (the doc-stamp test above depends on it), must never keep a
/// stale number under a fresh label, and the fixture must be the graph the
/// section describes.
#[cfg(test)]
mod filtered_runs {
    use super::*;
    use serde_json::{Value, json};

    fn row(case: &str, runtime: &str, p50: f64, commit: Option<&str>) -> Value {
        let mut row = json!({
            "case": case, "runtime": runtime, "unit": "ms", "iterations": 1,
            "warmup_iterations": 0, "samples": [p50], "p50": p50, "p95": p50,
            "p99": p50, "min": p50, "max": p50,
        });
        if let Some(commit) = commit {
            row["commit"] = json!(commit);
        }
        row
    }

    fn existing() -> Value {
        json!({
            "schema": "oam-bench/3", "commit": "acec008", "profile": "release",
            "host": "test-host", "timestamp": "t0",
            "runtimes": [
                {"name": "oam", "version": "oam 0.9.0", "exe": "oam"},
                {"name": "node", "version": "v22", "exe": "node"},
            ],
            "results": [
                row("cold-start", "oam", 59.0, None),
                row("cold-start", "node", 113.0, None),
                row("url-parse", "oam", 6.5, None),
            ],
            "ts_cold_start": {"commit": "acec008", "rows": []},
        })
    }

    fn fresh(results: Vec<Value>, ts: Option<Value>) -> Value {
        let mut doc = json!({
            "schema": "oam-bench/4", "commit": "01bee57+wip", "profile": "release",
            "host": "test-host", "timestamp": "t1",
            "runtimes": [{"name": "oam", "version": "oam 0.13.0", "exe": "oam"}],
            "results": results,
        });
        if let Some(ts) = ts {
            doc["ts_cold_start"] = ts;
        }
        doc
    }

    #[test]
    fn case_filter_rejects_unknown_names_and_keeps_table_order() {
        assert!(select_cases(&["nope".to_string()]).is_err());
        let picked = select_cases(&["mcp-idle-rss".to_string(), "cold-start".to_string()]).unwrap();
        assert_eq!(picked, vec!["cold-start", "mcp-idle-rss"]);
        assert_eq!(select_cases(&[]).unwrap(), CASE_NAMES.to_vec());
    }

    #[test]
    fn merge_replaces_only_what_was_measured_and_keeps_the_header_stamp() {
        let fresh = fresh(
            vec![row("cold-start", "oam", 40.0, Some("01bee57+wip"))],
            Some(json!({"commit": "01bee57+wip", "rows": [{"runtime": "oam"}]})),
        );
        let merged =
            merge_filtered_run(existing(), fresh, &["cold-start", TS_CASE], &["oam"]).unwrap();

        // The header keeps describing the last full run: the doc-stamp test
        // and the prose docs both key off it.
        assert_eq!(merged["commit"], "acec008");
        assert_eq!(merged["schema"], "oam-bench/4");

        let rows = merged["results"].as_array().unwrap();
        let find = |case: &str, rt: &str| {
            rows.iter()
                .find(|r| r["case"] == case && r["runtime"] == rt)
                .unwrap_or_else(|| panic!("{case}/{rt} missing"))
        };
        assert_eq!(find("cold-start", "oam")["p50"], 40.0);
        assert_eq!(find("cold-start", "oam")["commit"], "01bee57+wip");
        assert_eq!(find("cold-start", "oam")["version"], "oam 0.13.0");
        // node was not measured (no --compare), so its row and its lack of a
        // per-row stamp survive untouched.
        assert_eq!(find("cold-start", "node")["p50"], 113.0);
        assert!(find("cold-start", "node")["commit"].is_null());
        assert_eq!(find("url-parse", "oam")["p50"], 6.5);
        assert_eq!(rows.len(), 3);

        // Runtimes: kept as the full run had them -- url-parse/oam is still
        // that run's oam 0.9.0 -- so the columns do not shift and no old row
        // is relabelled; the fresh row says its own version.
        let runtimes = merged["runtimes"].as_array().unwrap();
        assert_eq!(runtimes[0]["version"], "oam 0.9.0");
        assert_eq!(runtimes[1]["name"], "node");
        assert!(find("url-parse", "oam")["version"].is_null());

        assert_eq!(merged["ts_cold_start"]["commit"], "01bee57+wip");
    }

    #[test]
    fn merge_adds_a_runtime_the_full_run_lacked_and_relabels_none() {
        let mut fresh = fresh(
            vec![
                row("cold-start", "oam", 40.0, Some("01bee57")),
                row("cold-start", "bun", 20.0, Some("01bee57")),
            ],
            None,
        );
        fresh["runtimes"] = json!([
            {"name": "oam", "version": "oam 0.13.0", "exe": "oam"},
            {"name": "bun", "version": "1.2", "exe": "bun"},
        ]);
        let merged =
            merge_filtered_run(existing(), fresh, &["cold-start"], &["oam", "bun"]).unwrap();
        let names: Vec<&str> = merged["runtimes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rt| rt["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["oam", "node", "bun"]);
        assert_eq!(merged["runtimes"][0]["version"], "oam 0.9.0");
        let md = build_markdown(&merged);
        assert!(
            md.contains("cold-start/oam at `01bee57` (oam 0.13.0)"),
            "{md}"
        );
        assert!(md.contains("cold-start/bun at `01bee57` (1.2)"), "{md}");
    }

    #[test]
    fn merge_drops_a_measured_row_that_failed_rather_than_keeping_the_old_number() {
        let fresh = fresh(vec![], None);
        let merged = merge_filtered_run(existing(), fresh, &["cold-start"], &["oam"]).unwrap();
        let rows = merged["results"].as_array().unwrap();
        assert!(
            !rows
                .iter()
                .any(|r| r["case"] == "cold-start" && r["runtime"] == "oam"),
            "a failed measurement must show as missing, not as last run's number"
        );
        assert!(
            rows.iter()
                .any(|r| r["case"] == "cold-start" && r["runtime"] == "node")
        );
        // The TypeScript section was not selected, so it is kept as it was.
        assert_eq!(merged["ts_cold_start"]["commit"], "acec008");
        // No fresh main-table row landed, so the runtimes list -- which
        // describes the binaries behind the main table -- stays as it was.
        assert_eq!(merged["runtimes"][0]["version"], "oam 0.9.0");
    }

    #[test]
    fn merge_keeps_the_ts_section_when_its_measurement_failed() {
        let fresh = fresh(vec![], None);
        let merged = merge_filtered_run(existing(), fresh, &[TS_CASE], &["oam"]).unwrap();
        assert_eq!(merged["ts_cold_start"]["commit"], "acec008");
    }

    #[test]
    fn merge_refuses_to_mix_profiles_or_hosts() {
        let mut debug = fresh(vec![], None);
        debug["profile"] = json!("debug");
        assert!(merge_filtered_run(existing(), debug, &["cold-start"], &["oam"]).is_err());
        // `host` is the OS-arch pair, so this is another OS, not another box.
        let mut other_os = fresh(vec![], None);
        other_os["host"] = json!("macos-aarch64");
        assert!(merge_filtered_run(existing(), other_os, &["cold-start"], &["oam"]).is_err());
    }

    /// Two boxes of one OS-arch pass the host check; a recorded hardware
    /// class is what can tell them apart, and only when both sides have one.
    #[test]
    fn merge_refuses_a_different_recorded_hardware_class() {
        let mut was = existing();
        was["hardware_class"] = json!("8-core arm64 laptop");
        let mut now = fresh(vec![], None);
        now["hardware_class"] = json!("16-core x64 desktop");
        assert!(merge_filtered_run(was.clone(), now, &["cold-start"], &["oam"]).is_err());

        for unrecorded in [json!("unknown"), Value::Null] {
            let mut now = fresh(vec![], None);
            now["hardware_class"] = unrecorded;
            assert!(merge_filtered_run(was.clone(), now, &["cold-start"], &["oam"]).is_ok());
        }
        let mut same = fresh(vec![], None);
        same["hardware_class"] = json!("8-core arm64 laptop");
        assert!(merge_filtered_run(was, same, &["cold-start"], &["oam"]).is_ok());
    }

    /// The TypeScript section is replaced whole, so a rerun that would not
    /// measure node must be refused while node has a committed row.
    #[test]
    fn a_ts_rerun_without_node_would_drop_the_reference_row() {
        let mut doc = existing();
        doc["ts_cold_start"]["rows"] = json!([
            {"runtime": "oam", "variant": "no-cache"},
            {"runtime": "oam", "variant": "warm"},
            {"runtime": "node", "variant": "reference"},
        ]);
        assert_eq!(ts_rows_a_rerun_would_drop(&doc, &["oam"]), ["node"]);
        assert!(ts_rows_a_rerun_would_drop(&doc, &["oam", "node"]).is_empty());
        // Nothing committed, nothing to lose.
        assert!(ts_rows_a_rerun_would_drop(&existing(), &["oam"]).is_empty());
    }

    /// A cold-start row from before the pipe-close clock was rounded up to a
    /// 50 ms exit poll; the legend names such rows, and only those.
    #[test]
    fn markdown_flags_cold_start_rows_from_the_poll_timer() {
        let md = build_markdown(&existing());
        assert!(
            md.contains("The oam, node row(s) predate that clock"),
            "{md}"
        );

        let mut doc = existing();
        for r in doc["results"].as_array_mut().unwrap() {
            if r["case"] == "cold-start" {
                r["clock"] = json!(COLD_START_CLOCK);
            }
        }
        assert!(!build_markdown(&doc).contains("predate that clock"));
    }

    /// The fresh rows say which clock they were taken with.
    #[test]
    fn build_json_stamps_the_cold_start_clock() {
        let result = |case: &str| CaseResult {
            runtime: "oam".to_string(),
            name: case.to_string(),
            median: 1.0,
            min: 1.0,
            max: 1.0,
            p50: 1.0,
            p95: 1.0,
            p99: 1.0,
            unit: "ms".to_string(),
            iterations: 1,
            warmup_iterations: 0,
            samples: vec![1.0],
        };
        let doc = build_json(
            &[result("cold-start"), result("url-parse")],
            &[],
            None,
            "abc1234",
            "release",
        );
        assert_eq!(doc["results"][0]["clock"], COLD_START_CLOCK);
        assert!(doc["results"][1]["clock"].is_null());
    }

    /// The published runtime list is the one `--compare` walks.
    #[test]
    fn reproducing_text_names_every_compared_runtime() {
        let md = build_markdown(&existing());
        assert!(
            md.contains("# also node, bun and deno, whichever are on PATH"),
            "{md}"
        );
        // And the oam command the TypeScript section quotes is `ts_cmd`'s.
        assert!(md.contains("`oam run main.ts --no-check`"), "{md}");
    }

    #[test]
    fn markdown_keeps_the_header_stamp_and_flags_remeasured_rows() {
        let fresh = fresh(
            vec![row("cold-start", "oam", 40.0, Some("01bee57+wip"))],
            Some(json!({
                "commit": "01bee57+wip", "profile": "release", "host": "test-host",
                "modules": TS_MODULES, "iterations": 20,
                "node_flag": "native",
                "runtimes": [
                    {"name": "oam", "version": "oam 0.13.0"},
                    {"name": "node", "version": "v22"},
                ],
                "rows": [
                    row(TS_CASE, "oam", 70.0, None).tap(|r| r["variant"] = json!("no-cache")),
                    row(TS_CASE, "oam", 60.0, None).tap(|r| r["variant"] = json!("warm")),
                    row(TS_CASE, "node", 90.0, None).tap(|r| r["variant"] = json!("reference")),
                ],
            })),
        );
        let merged =
            merge_filtered_run(existing(), fresh, &["cold-start", TS_CASE], &["oam"]).unwrap();
        let md = build_markdown(&merged);

        assert!(md.contains("Commit `acec008` | release | host test-host"));
        assert!(md.contains("| cold-start | 40.00 | 113.00 | 0.35x |"));
        assert!(md.contains("cold-start/oam at `01bee57+wip` (oam 0.13.0)"));
        assert!(md.contains("- **oam** oam 0.9.0"), "{md}");
        assert!(md.contains("## TypeScript load path"));
        assert!(md.contains("Commit `01bee57+wip` | release | host test-host | oam 0.13.0 | v22"));
        assert!(md.contains("| oam no-cache | 70.00 |"));
        assert!(md.contains("| oam warm | 60.00 |"));
        assert!(md.contains("| node | 90.00 |"));
        // node_flag "native" renders as the no-flag command.
        assert!(md.contains("`node main.ts` as installed, no flag"), "{md}");
        assert!(!md.contains("--experimental-transform-types main.ts"));
    }

    /// A node_flag of `--experimental-transform-types` (an older node) still
    /// gets the transform-mode sentence, and `--experimental-strip-types` gets
    /// its own command line with no enum claim (the fixture has no enum now).
    #[test]
    fn ts_legend_renders_each_node_mode() {
        let section = |flag: &str| {
            let ts = json!({
                "commit": "c", "profile": "release", "host": "h",
                "modules": TS_MODULES, "iterations": 20, "node_flag": flag,
                "transpile_cache": TS_TRANSPILE_CACHE,
                "runtimes": [{"name": "node", "version": "v22"}],
                "rows": [row(TS_CASE, "node", 90.0, None).tap(|r| r["variant"] = json!("reference"))],
            });
            let mut md = String::new();
            push_ts_markdown(&mut md, &ts);
            md
        };
        let transform = section("--experimental-transform-types");
        assert!(
            transform.contains("`node --experimental-transform-types main.ts`"),
            "{transform}"
        );
        assert!(
            transform.contains("rejects the fixture's enums"),
            "{transform}"
        );
        let strip = section("--experimental-strip-types");
        assert!(
            strip.contains("`node --experimental-strip-types main.ts`"),
            "{strip}"
        );
        assert!(!strip.contains("rejects the fixture's enums"), "{strip}");
        let native = section("native");
        assert!(
            native.contains("`node main.ts` as installed, no flag"),
            "{native}"
        );
        // No row: the legend names all three modes attempted.
        let mut md = String::new();
        push_ts_markdown(
            &mut md,
            &json!({
                "commit": "c", "profile": "release", "host": "h",
                "modules": TS_MODULES, "iterations": 20, "node_flag": null,
                "runtimes": [], "rows": [],
            }),
        );
        assert!(md.contains("no row: node was not on PATH"), "{md}");
        assert!(md.contains("no flag, `--experimental-strip-types`"), "{md}");
    }

    #[test]
    fn markdown_without_a_remeasured_row_has_no_footnote() {
        let md = build_markdown(&existing());
        assert!(!md.contains("Re-measured by a filtered run"));
        assert!(md.contains("| cold-start | 59.00 | 113.00 | 0.52x |"));
    }

    /// mcp-idle-rss is megabytes; the table must say so in the row rather
    /// than sit under a blanket "milliseconds".
    #[test]
    fn markdown_labels_a_non_millisecond_row_with_its_unit() {
        let mut doc = existing();
        let mut rss = row("mcp-idle-rss", "oam", 25.0, None);
        rss["unit"] = json!("MB");
        doc["results"].as_array_mut().unwrap().push(rss);
        let md = build_markdown(&doc);
        assert!(md.contains("| mcp-idle-rss (MB) | 25.00 |"), "{md}");
        assert!(md.contains("| cold-start | 59.00 |"), "{md}");
        assert!(!md.contains("All times in milliseconds"), "{md}");
    }

    /// The "predates the transpile cache" caveat describes one measurement.
    /// A section that records the pinned transpile-cache state is not it.
    #[test]
    fn ts_legend_caveat_follows_the_measurement_not_the_generator() {
        let section = |pinned: bool| {
            let mut ts = json!({
                "commit": "c", "profile": "release", "host": "h",
                "modules": TS_MODULES, "iterations": 20, "node_flag": null,
                "runtimes": [], "rows": [],
            });
            if pinned {
                ts["transpile_cache"] = json!(TS_TRANSPILE_CACHE);
            }
            let mut md = String::new();
            push_ts_markdown(&mut md, &ts);
            md
        };
        assert!(section(false).contains("predates the transpile cache"));
        assert!(!section(true).contains("predates the transpile cache"));
        assert!(section(true).contains("Both caches are warm on this row"));
    }

    /// A row label promises a cache state, so no cache variable may be left
    /// to the caller's environment.
    #[test]
    fn ts_rows_pin_every_cache_variable() {
        let rt = Runtime {
            name: "oam".to_string(),
            exe: PathBuf::from("oam"),
            version: String::new(),
        };
        for state in TsState::OAM {
            let cmd = ts_cmd(&rt, state, Path::new("main.ts"), Path::new("cache"), None);
            let set: Vec<String> = cmd
                .get_envs()
                .filter(|(_, value)| value.is_some())
                .map(|(key, _)| key.to_string_lossy().into_owned())
                .collect();
            for key in ["OAM_CACHE_DIR", "OAM_CODE_CACHE", "OAM_TRANSPILE_CACHE"] {
                assert!(
                    set.iter().any(|k| k == key),
                    "the {} row inherits {key}",
                    state.variant()
                );
            }
        }
    }

    #[test]
    fn results_header_has_a_timestamp_and_no_ci_run_field() {
        let doc = build_json(&[], &[], None, "abc1234", "release");
        assert!(doc["ci_run_id"].is_null());
        let timestamp = doc["timestamp"].as_str().unwrap_or_default();
        assert_eq!(timestamp.len(), "1970-01-01T00:00:00Z".len(), "{timestamp}");
        assert!(timestamp.ends_with('Z'), "{timestamp}");
    }

    /// An npm-installed tool leaves a bare sh shim beside `tool.cmd`; on
    /// Windows the lookup must return the one `Command` can exec.
    #[test]
    fn which_prefers_an_executable_suffix_over_a_bare_name_on_windows() {
        let dir = std::env::temp_dir().join(format!("oam-bench-which-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tool"), "#!/bin/sh\n").unwrap();
        std::fs::write(dir.join("tool.cmd"), "@echo off\n").unwrap();
        let dirs = [dir.clone()];
        assert_eq!(which_in("tool", &dirs, true), Some(dir.join("tool.cmd")));
        assert_eq!(which_in("tool", &dirs, false), Some(dir.join("tool")));
        std::fs::write(dir.join("tool.exe"), "").unwrap();
        assert_eq!(which_in("tool", &dirs, true), Some(dir.join("tool.exe")));
        assert_eq!(which_in("absent", &dirs, true), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.cmd` earlier on PATH must not shadow the runtime's own image
    /// later on it: through the wrapper the harness would hold cmd.exe.
    #[test]
    fn which_prefers_a_real_image_later_on_path_over_an_earlier_wrapper() {
        let base = std::env::temp_dir().join(format!("oam-bench-which2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (shims, install) = (base.join("shims"), base.join("install"));
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&install).unwrap();
        std::fs::write(shims.join("tool.cmd"), "@echo off\n").unwrap();
        let dirs = [shims.clone(), install.clone()];
        // Only the wrapper exists: it is still found, and flagged.
        let only_wrapper = which_in("tool", &dirs, true).unwrap();
        assert_eq!(only_wrapper, shims.join("tool.cmd"));
        assert!(is_batch_wrapper(&only_wrapper));
        std::fs::write(install.join("tool.exe"), "").unwrap();
        assert_eq!(
            which_in("tool", &dirs, true),
            Some(install.join("tool.exe"))
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The note about a passed-over wrapper names it only when it sits in an
    /// EARLIER directory than the image that was chosen: that is the one
    /// case where the lookup and a shell disagree.
    #[test]
    fn a_wrapper_earlier_on_path_than_the_chosen_image_is_reported() {
        let base = std::env::temp_dir().join(format!("oam-bench-which3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (shims, install, late) = (base.join("shims"), base.join("install"), base.join("late"));
        for dir in [&shims, &install, &late] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let dirs = [shims.clone(), install.clone(), late.clone()];
        let found = |dirs: &[PathBuf]| which_in("tool", dirs, true).unwrap();

        // Only a wrapper: it is what was chosen, nothing was passed over.
        std::fs::write(shims.join("tool.bat"), "@echo off\n").unwrap();
        assert_eq!(shadowed_wrapper("tool", &dirs, &found(&dirs), true), None);

        // An image later on PATH: chosen, and the earlier wrapper is named.
        std::fs::write(install.join("tool.exe"), "").unwrap();
        assert_eq!(found(&dirs), install.join("tool.exe"));
        assert_eq!(
            shadowed_wrapper("tool", &dirs, &found(&dirs), true),
            Some(shims.join("tool.bat"))
        );
        // `.cmd` is the one a shell tries first of the two.
        std::fs::write(shims.join("tool.cmd"), "@echo off\n").unwrap();
        assert_eq!(
            shadowed_wrapper("tool", &dirs, &found(&dirs), true),
            Some(shims.join("tool.cmd"))
        );
        // Not a Windows lookup: there is no suffix rule to disagree about.
        assert_eq!(shadowed_wrapper("tool", &dirs, &found(&dirs), false), None);

        // A wrapper beside the image, or after it, was not passed over.
        std::fs::write(install.join("tool.cmd"), "@echo off\n").unwrap();
        std::fs::write(late.join("tool.cmd"), "@echo off\n").unwrap();
        let after = [install.clone(), late.clone(), shims.clone()];
        assert_eq!(found(&after), install.join("tool.exe"));
        assert_eq!(shadowed_wrapper("tool", &after, &found(&after), true), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An unset, empty or blank `BENCH_HARDWARE_CLASS` is "unknown"; anything
    /// else is recorded without the whitespace around it.
    #[test]
    fn an_empty_hardware_class_is_unknown() {
        assert_eq!(hardware_class(None), "unknown");
        assert_eq!(hardware_class(Some("")), "unknown");
        assert_eq!(hardware_class(Some(" \t ")), "unknown");
        assert_eq!(
            hardware_class(Some(" 8-core arm64 laptop\n")),
            "8-core arm64 laptop"
        );
        assert_eq!(hardware_class(Some("unknown")), "unknown");
    }

    /// The published text about run ordering is generated from the lists the
    /// dispatcher uses, names every case on exactly one side, and is what the
    /// committed BENCHMARKS.md says.
    #[test]
    fn sampling_text_names_each_case_once_and_matches_the_committed_file() {
        assert_eq!(code_list(&["a"]), "`a`");
        assert_eq!(code_list(&["a", "b"]), "`a` and `b`");
        assert_eq!(code_list(&["a", "b", "c"]), "`a`, `b` and `c`");

        // The groups partition the case list: the block-sampled one,
        // the script-timed cases, the interleaved mcp trio, and ts-cold-start.
        for case in BLOCK_SAMPLED_CASES {
            assert!(CASE_NAMES.contains(&case), "{case} is not a case");
            assert_ne!(case, TS_CASE);
        }
        let script_timed: Vec<&str> = main_cases()
            .filter(|c| !BLOCK_SAMPLED_CASES.contains(c) && !MCP_CASES.contains(c))
            .collect();
        assert_eq!(
            script_timed.len() + BLOCK_SAMPLED_CASES.len() + MCP_CASES.len() + 1,
            CASE_NAMES.len()
        );
        assert_eq!(
            script_timed,
            SCRIPT_TIMED_CASES.to_vec(),
            "SCRIPT_TIMED_CASES must match the script-timed half of the main table"
        );
        // No mcp case is block-sampled any more.
        for case in MCP_CASES {
            assert!(!BLOCK_SAMPLED_CASES.contains(&case), "{case}");
        }

        let text = sampling_paragraphs();
        let blocked = format!("{} is NOT interleaved: ", code_list(&BLOCK_SAMPLED_CASES));
        assert!(text.contains(&blocked), "{text}");
        let timed = format!("The script-timed cases ({}) time", code_list(&script_timed));
        assert!(text.contains(&timed), "{text}");
        assert!(
            text.contains(
                "The script-timed cases (`url-parse`, `http-throughput`, \
                 `http-keepalive-latency`, `fs-read`, `json-parse` and `crypto-hash`), \
                 `mcp-cold-start`, `mcp-idle-rss` and `mcp-first-call-latency` and \
                 `ts-cold-start` are interleaved: "
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "`cold-start`, `mcp-cold-start` and `mcp-first-call-latency` are the \
                 spawn-bound cases"
            ),
            "{text}"
        );
        assert!(!text.contains("Runtimes are interleaved within a run"));

        // Paragraph by paragraph, so a CRLF checkout of the .md still matches.
        let committed = include_str!("../../BENCHMARKS.md");
        for paragraph in text.trim_end().split("\n\n") {
            assert!(
                committed.contains(paragraph),
                "BENCHMARKS.md does not carry the generated sampling text; regenerate it \
                 (or hand-apply the wording) so the published claim matches the harness:\n\
                 {paragraph}"
            );
        }
        assert!(build_markdown(&existing()).contains(&text));
        assert!(!committed.contains("round-robin like every other case"));
    }

    /// `hardware_class` reaches the stamp line when it was set, and the
    /// unset value adds nothing.
    #[test]
    fn stamp_line_prints_a_recorded_hardware_class() {
        let mut doc = existing();
        assert!(build_markdown(&doc).contains("Commit `acec008` | release | host test-host\n"));
        doc["hardware_class"] = json!("unknown");
        assert!(build_markdown(&doc).contains("Commit `acec008` | release | host test-host\n"));
        doc["hardware_class"] = json!("8-core arm64 laptop");
        assert!(
            build_markdown(&doc)
                .contains("Commit `acec008` | release | host test-host | 8-core arm64 laptop\n")
        );
    }

    /// The SDK rows say which SDK measured them, and the legend repeats it
    /// only when a row does. `oam_sdk` is an SDK row (it runs the SDK server
    /// under the oam binary), so it is stamped like node/bun's; oam's own
    /// rows are not.
    #[test]
    fn sdk_rows_are_stamped_with_the_pinned_version() {
        let result = |runtime: &str, case: &str| CaseResult {
            runtime: runtime.to_string(),
            name: case.to_string(),
            median: 1.0,
            min: 1.0,
            max: 1.0,
            p50: 1.0,
            p95: 1.0,
            p99: 1.0,
            unit: "ms".to_string(),
            iterations: 1,
            warmup_iterations: 0,
            samples: vec![1.0],
        };
        let results = [
            result("oam", "mcp-cold-start"),
            result("oam_sdk", "mcp-cold-start"),
            result("node", "mcp-cold-start"),
            result("oam", "cold-start"),
            result("node", "cold-start"),
        ];
        let runtime = |name: &str| Runtime {
            name: name.to_string(),
            exe: PathBuf::from(name),
            version: String::new(),
        };
        let runtimes = [runtime("oam"), runtime("node"), runtime(OAM_SDK_RUNTIME)];
        let doc = build_json(&results, &runtimes, None, "abc1234", "release");
        let rows = doc["results"].as_array().unwrap();
        assert!(
            rows[0]["mcp_sdk"].is_null(),
            "oam serves oam:mcp, not the SDK"
        );
        assert_eq!(
            rows[1]["mcp_sdk"], MCP_SDK_VERSION,
            "oam_sdk runs the SDK server under the oam binary"
        );
        assert_eq!(rows[2]["mcp_sdk"], MCP_SDK_VERSION);
        assert!(rows[3]["mcp_sdk"].is_null(), "cold-start runs no SDK");
        assert!(rows[4]["mcp_sdk"].is_null(), "cold-start runs no SDK");
        // `uses_sdk_server` directly, so the JSON stamp is pinned to the rule.
        assert!(uses_sdk_server("mcp-cold-start", OAM_SDK_RUNTIME));
        assert!(!uses_sdk_server("cold-start", OAM_SDK_RUNTIME));

        let md = build_markdown(&doc);
        let legend = format!("same transport, version {MCP_SDK_VERSION})");
        assert!(md.contains(&legend), "{md}");
        // The oam_sdk legend sentence and its column are present, its cell
        // reads `--` on every non-mcp case, and the vs baseline stays node.
        assert!(
            md.contains("| Case | oam | node | oam_sdk | vs node |"),
            "{md}"
        );
        assert!(
            md.contains("the oam binary running the same `@modelcontextprotocol/sdk` server"),
            "{md}"
        );
        assert!(
            md.contains("| cold-start | 1.00 | 1.00 | -- | 1.00x |"),
            "{md}"
        );
        assert!(
            md.contains("| mcp-cold-start | 1.00 | 1.00 | 1.00 | 1.00x |"),
            "{md}"
        );
        // Rows measured before the pin carry no version; the legend claims none.
        let md = build_markdown(&existing());
        assert!(md.contains("(same noop tool, same transport)."), "{md}");
        // And with no oam_sdk runtime the legend sentence is not printed.
        assert!(!md.contains("the oam binary running the same"), "{md}");
    }

    /// `uses_sdk_server`: every mcp-* case on a runtime that is not `oam` --
    /// `oam_sdk` included -- and nothing else.
    #[test]
    fn uses_sdk_server_covers_oam_sdk_only_on_mcp_cases() {
        for case in MCP_CASES {
            assert!(!uses_sdk_server(case, "oam"), "{case}/oam");
            assert!(uses_sdk_server(case, "node"), "{case}/node");
            assert!(uses_sdk_server(case, OAM_SDK_RUNTIME), "{case}/oam_sdk");
        }
        for case in ["cold-start", "url-parse", "ts-cold-start"] {
            assert!(!uses_sdk_server(case, "node"), "{case}/node");
            assert!(!uses_sdk_server(case, OAM_SDK_RUNTIME), "{case}/oam_sdk");
        }
    }

    /// The `vs` baseline is the first compared runtime after oam, skipping the
    /// `oam_sdk` measurement row; an oam-only run (with or without oam_sdk)
    /// has none.
    #[test]
    fn the_vs_baseline_is_the_first_compared_runtime_never_oam_sdk() {
        assert_eq!(
            compare_baseline_index(&["oam", "node", "bun", "oam_sdk"]),
            Some(1)
        );
        assert_eq!(compare_baseline_index(&["oam", "oam_sdk", "node"]), Some(2));
        assert_eq!(compare_baseline_index(&["oam", "oam_sdk"]), None);
        assert_eq!(compare_baseline_index(&["oam"]), None);
        assert_eq!(compare_baseline_index(&[]), None);
    }

    /// `mcp_plan`: every runtime takes part (oam on its own fixture, the rest
    /// on the SDK one), `oam_sdk` joins only with oam present and the SDK
    /// fixture built, and a missing SDK script names its skipped row.
    #[test]
    fn mcp_plan_adds_oam_sdk_only_when_oam_and_sdk_are_present() {
        let rt = |name: &str| Runtime {
            name: name.to_string(),
            exe: PathBuf::from(name),
            version: String::new(),
        };
        let scripts = |sdk: bool| Scripts {
            cold_start: PathBuf::new(),
            url_parse: PathBuf::new(),
            http_throughput: PathBuf::new(),
            http_keepalive_latency: PathBuf::new(),
            fs_read: PathBuf::new(),
            json_parse: PathBuf::new(),
            crypto_hash: PathBuf::new(),
            data_file: PathBuf::new(),
            mcp_server: PathBuf::from("mcp_server.mjs"),
            sdk_mcp_server: sdk.then(|| PathBuf::from("sdk_mcp_server.mjs")),
        };
        let runtimes = [rt("oam"), rt("node")];
        let plan = mcp_plan("mcp-cold-start", &runtimes, &scripts(true));
        let rows: Vec<&str> = plan.participants.iter().map(|p| p.row.as_str()).collect();
        assert_eq!(rows, ["oam", "node", OAM_SDK_RUNTIME]);
        assert_eq!(plan.participants[0].script, PathBuf::from("mcp_server.mjs"));
        assert_eq!(
            plan.participants[1].script,
            PathBuf::from("sdk_mcp_server.mjs")
        );
        assert_eq!(
            plan.participants[2].script,
            PathBuf::from("sdk_mcp_server.mjs")
        );
        // oam_sdk spawns the oam executable (the participant carries the oam
        // Runtime), not a node/bun one.
        assert_eq!(plan.participants[2].rt.name, "oam");
        assert!(plan.skipped.is_empty());

        // No SDK fixture: oam still runs; node is skipped by name; no oam_sdk.
        let plan = mcp_plan("mcp-idle-rss", &runtimes, &scripts(false));
        let rows: Vec<&str> = plan.participants.iter().map(|p| p.row.as_str()).collect();
        assert_eq!(rows, ["oam"]);
        assert_eq!(plan.skipped, ["node/mcp-idle-rss"]);
    }

    /// Pinned-version comparison: the `v` prefix is normalised on both sides,
    /// an absent runtime is skipped, a well-formed pin mismatch names both
    /// versions and the fix, and an unparseable pin is an error rather than a
    /// silent pass.
    #[test]
    fn pin_mismatch_compares_versions_ignoring_a_leading_v() {
        // node: prints v26.13.1, pin says 26.13.1.
        assert_eq!(
            pin_mismatch("node", ".node-version", "26.13.1\n", Some("v26.13.1")).unwrap(),
            None
        );
        // bun: prints 1.4.5, pin says 1.4.5.
        assert_eq!(
            pin_mismatch("bun", ".bun-version", "1.4.5\n", Some("1.4.5")).unwrap(),
            None
        );
        // Absent runtime: skipped, never an error.
        assert_eq!(
            pin_mismatch("node", ".node-version", "26.13.1", None).unwrap(),
            None
        );
        // Mismatch: names found, pinned, the pin file and the fix.
        let msg = pin_mismatch("node", ".node-version", "26.13.1\n", Some("v26.15.1"))
            .unwrap()
            .expect("a mismatch must be reported");
        assert!(msg.contains("v26.15.1"), "{msg}");
        assert!(msg.contains("pins 26.13.1"), "{msg}");
        assert!(msg.contains(".node-version"), "{msg}");
        assert!(msg.contains("node-pin.sh"), "{msg}");
        assert!(msg.contains("OAM_ALLOW_VERSION_MISMATCH=1"), "{msg}");
        let msg = pin_mismatch("bun", ".bun-version", "1.4.5", Some("1.3.14"))
            .unwrap()
            .expect("a mismatch must be reported");
        assert!(msg.contains("bun on PATH is 1.3.14"), "{msg}");
        assert!(msg.contains("bun-pin.sh"), "{msg}");
        // An unparseable pin is an error, not a pass.
        assert!(pin_mismatch("node", ".node-version", "lts/jod", Some("v26.13.1")).is_err());
    }

    /// The real pin files parse and the core normaliser handles both spellings.
    #[test]
    fn the_committed_bench_pins_parse() {
        assert_eq!(version_core(" v26.13.1\r\n"), "26.13.1");
        assert_eq!(version_core("1.4.5"), "1.4.5");
        let repo = crate::conformance::repo_root().unwrap();
        for file in [NODE_PIN_FILE, BUN_PIN_FILE] {
            let text = std::fs::read_to_string(repo.join(file)).unwrap();
            assert!(
                crate::node_pin::parse_pin(&text).is_some(),
                "{file} does not parse: {text:?}"
            );
        }
    }

    /// `enforce_runtime_pins` against the real repo pins: an oam-only run has
    /// no pinned runtime to check, a run whose node/bun match the pins passes,
    /// and a mismatched node fails naming the pin.
    #[test]
    fn enforce_runtime_pins_checks_only_present_runtimes() {
        let repo = crate::conformance::repo_root().unwrap();
        assert!(enforce_runtime_pins(&repo, &[]).is_ok());

        let node_pin =
            crate::node_pin::parse_pin(&std::fs::read_to_string(repo.join(NODE_PIN_FILE)).unwrap())
                .unwrap();
        let bun_pin =
            crate::node_pin::parse_pin(&std::fs::read_to_string(repo.join(BUN_PIN_FILE)).unwrap())
                .unwrap();
        let rt = |name: &str, version: &str| Runtime {
            name: name.to_string(),
            exe: PathBuf::from(name),
            version: version.to_string(),
        };
        let ok = [
            rt("oam", "oam 0.0.0"),
            rt("node", &node_pin),
            rt("bun", &format!("v{}", version_core(&bun_pin))),
        ];
        assert!(enforce_runtime_pins(&repo, &ok).is_ok());

        let bad = [rt("oam", "oam 0.0.0"), rt("node", "v1.2.3")];
        let err = enforce_runtime_pins(&repo, &bad).unwrap_err().to_string();
        assert!(err.contains("v1.2.3"), "{err}");
        assert!(err.contains(NODE_PIN_FILE), "{err}");
    }

    trait Tap: Sized {
        fn tap(mut self, f: impl FnOnce(&mut Self)) -> Self {
            f(&mut self);
            self
        }
    }
    impl Tap for Value {}

    #[test]
    fn ts_fixture_is_deterministic_and_shaped_as_documented() {
        let base =
            std::env::temp_dir().join(format!("oam-bench-ts-fixture-{}", std::process::id()));
        let a = write_ts_fixture(&base.join("a")).unwrap();
        let b = write_ts_fixture(&base.join("b")).unwrap();
        let read = |dir: &Path, name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        let dir_a = a.entry.parent().unwrap();
        let dir_b = b.entry.parent().unwrap();

        // Byte-identical across generations: the bytecode cache keys on
        // source text, so a wobble here would silently turn warm into cold.
        for i in 1..=TS_MODULES {
            let name = format!("mod{i:02}.ts");
            assert_eq!(read(dir_a, &name), read(dir_b, &name), "{name} differs");
        }
        assert_eq!(read(dir_a, "main.ts"), read(dir_b, "main.ts"));
        assert_eq!(
            std::fs::read_dir(dir_a).unwrap().count(),
            TS_MODULES + 2,
            "modules + main.ts + package.json"
        );

        // The chain: each module imports the next by value and by type; the
        // last imports nothing.
        let first = read(dir_a, "mod01.ts");
        assert!(first.contains("import { make02, run02 } from './mod02.ts';"));
        assert!(first.contains("import type { Record02 } from './mod02.ts';"));
        // Erasable-only TypeScript: a const object plus a type alias, never a
        // TS `enum` (which Node 26's strip-only mode rejects).
        assert!(
            first.contains(
                "export const Stage01 = { Idle: 0, Parsing: 1, Bound: 2, Emitted: 3 } as const;"
            ),
            "{first}"
        );
        assert!(
            first.contains("export type Stage01 = (typeof Stage01)[keyof typeof Stage01];"),
            "{first}"
        );
        assert!(!first.contains("export enum"), "{first}");
        assert!(first.contains("child?: Record02;"));
        let last = read(dir_a, &format!("mod{TS_MODULES:02}.ts"));
        assert!(!last.contains("import "));
        assert!(!last.contains("child"));

        // The fan-out: the entry imports module 1 and every stride-th one.
        let entry = read(dir_a, "main.ts");
        assert!(entry.contains("import type { Record01 } from './mod01.ts';"));
        for i in ts_fanout() {
            assert!(
                entry.contains(&format!("from './mod{i:02}.ts';")),
                "entry misses mod{i:02}"
            );
            assert!(entry.contains(&format!("run{i:02}({i})")));
        }
        assert!(entry.contains("from './mod01.ts';"));
        assert!(!entry.contains("from './mod02.ts';"));
        assert!(read(dir_a, "package.json").contains("\"type\":\"module\""));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn row_labels_and_error_lines() {
        assert_eq!(ts_row_label("oam", "no-cache"), "oam no-cache");
        assert_eq!(ts_row_label("node", "reference"), "node");
        // Node prints the offending source and a caret before the error line;
        // the error line is the one worth quoting.
        let node_stderr = "C:\\x\\main.ts:2\nenum Color { Red = 1 }\n^^^^\n\nSyntaxError [ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX]: TypeScript enum is not supported in strip-only mode\n    at parseTypeScript";
        assert!(
            error_line(node_stderr).starts_with("SyntaxError [ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX]")
        );
        assert_eq!(error_line("\n  plain failure\n"), "plain failure");
        assert_eq!(error_line(""), "");
    }

    #[test]
    fn stale_oam_stamps_names_only_older_minors() {
        let doc = serde_json::json!({
            "runtimes": [
                {"name": "oam", "version": "oam 0.9.0"},
                {"name": "node", "version": "v0.1.0"}
            ],
            "results": [
                {"case": "cold-start", "runtime": "oam", "version": "oam 0.21.0"},
                {"case": "url-parse", "runtime": "oam", "version": "oam 0.17.1"},
                {"case": "url-parse", "runtime": "oam", "version": "oam 0.17.1"}
            ],
            "ts_cold_start": {"runtimes": [{"name": "oam", "version": "oam 0.13.0"}]}
        });
        assert_eq!(
            stale_oam_stamps(&doc, "0.21.1"),
            vec!["oam 0.13.0", "oam 0.17.1", "oam 0.9.0"]
        );
        assert!(stale_oam_stamps(&doc, "0.9.5").is_empty());
        assert!(stale_oam_stamps(&doc, "not-a-version").is_empty());
        assert_eq!(major_minor("v22.23.5"), Some((22, 23)));
        assert_eq!(major_minor("0.21.1-rc.1"), Some((0, 21)));
    }
}
