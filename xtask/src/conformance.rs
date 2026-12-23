//! `cargo run -p xtask -- conformance`: the reliability-with-receipts
//! harness. Four suites, one scorecard:
//!
//! 1. wpt-url — the OFFICIAL web-platform-tests URL data (vendored
//!    snapshot under conformance/vendor/wpt/url) run against oam's URL.
//! 2. node-differential — every conformance/cases/*.mjs executed under
//!    BOTH oam and the installed Node; a case passes when stdout and exit
//!    code are byte-identical.
//! 3. surface — which Node builtin modules load, which globals exist, and
//!    (the gating part) whether every EXPORT NAME Node's builtins carry is
//!    present on oam's. A builtin's ESM named exports are its module
//!    object's own enumerable keys, so a missing name is a link-time
//!    SyntaxError that kills the importing program outright rather than a
//!    lazy failure at the call site — the failure mode that shipped
//!    `import { statfsSync } from "node:fs"` as a crash. Known gaps live in
//!    conformance/surface-gaps.json and may only shrink.
//! 4. oam-module-types — the other direction: every name oam's own modules
//!    (`oam:mcp`, `oam:test`, `oam:ai`, `oam:permissions`, the `oam` global)
//!    export must be declared in crates/oam_ts/types/oam.d.ts, and every
//!    name declared there must be exported. Deliberate exceptions live in
//!    conformance/oam-module-types.json. The oracle is the runtime itself.
//!
//! Outputs: conformance/scorecard.json (machine) and CONFORMANCE.md
//! (humans), both COMMITTED — the receipt is in the repo. There is no
//! hosted CI: the gate runs from `scripts/ci-local.sh` and on each release
//! leg (`scripts/build-remote.sh`), and rewrites the receipts only when the
//! results changed (see `write_receipts`).

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long ONE side of a differential pair may run before the harness kills
/// it.
///
/// It must stay above the longest watchdog a case arms for itself, or the
/// harness races the case: on a host where a case really reaches its own
/// watchdog, this ceiling fires first and the case is recorded `TIMEOUT`
/// instead of being read. That is what happened to
/// `121-http-request-lookup-and-agents` and `122-http-client-socket-addresses`
/// on macOS, whose 60 s watchdog equalled a 60 s ceiling: resolving the host
/// spellings Node's resolver refuses takes long enough there to reach it --
/// under Node too, so both sides were killed and the case was scored on the
/// harness's clock rather than on what the two runtimes printed.
/// `a_case_watchdog_fires_before_the_harness_gives_up` keeps the margin.
///
/// A case that really hangs still ends here; its own watchdog just gets to
/// speak first.
const CASE_CEILING: Duration = Duration::from_secs(150);

/// One differential pair's outcome, as its worker filed it into the pair's
/// slot. Module-level so the pool's helpers can name it.
enum Outcome {
    /// The scorecard row, including which side timed out and its output.
    Timeout(Value),
    /// Both sides cut short by the case's own watchdog -- the only shape
    /// `verdict` returns Watchdog for; a one-sided cut is a Fail. The row
    /// also records any descendant-held pipes that delayed its collection.
    Watchdog(Value),
    Pass,
    /// The scorecard row, already shaped.
    Fail(Value),
    /// A spawn failure -- about the harness, not the case. Fails the run
    /// after the pool drains, as the serial loop's `?` did.
    Harness(String),
}

pub fn run(release: bool) -> Result<()> {
    let release = release
        || std::env::var("CONFORMANCE_RELEASE")
            .map(|v| v == "1")
            .unwrap_or(false);
    let repo = repo_root()?;

    // The oracle is checked BEFORE the build: a wrong node should fail in a
    // second, not after a cold cargo build. See node_pin for why the
    // differential must run against exactly the pinned Node.
    let pinned_node = crate::node_pin::pinned_node_version(&repo)?;
    let node = which_node();
    let found_node_version = node
        .as_deref()
        .map(|node| capture_version(Path::new(node), &["--version"]));
    let oracle_warning = crate::node_pin::enforce(
        &pinned_node,
        found_node_version.as_deref(),
        crate::node_pin::mismatch_allowed(),
    )?;
    if let Some(warning) = &oracle_warning {
        println!("WARNING: {warning}");
    }
    let node_version = found_node_version.unwrap_or_else(|| "absent".to_string());

    let oam = ensure_oam_built(&repo, release)?;
    // Each case gets its own cache subdirectory (created in run_case, named
    // after the case), so a case can be re-run in isolation with its cache
    // intact. Default root is per-pid and thrown away -- `_scratch` removes it
    // when this function returns, on the error paths too (it used to be left
    // behind: runners plus one bytecode subdirectory per case, every run on
    // every leg). Set OAM_CONFORMANCE_CACHE_DIR to a fixed path to reuse the
    // warmed V8 bytecode cache across runs; a root named that way is the
    // caller's and is never removed. A relative value resolves against the
    // repo root, the cwd every oam child runs in, so the directories created
    // here are the ones those children write to whatever directory xtask was
    // invoked from. Blobs are written temp-file + rename (code_cache.rs), so a
    // reader never observes a torn file.
    let (cache_root, _scratch) = match std::env::var_os("OAM_CONFORMANCE_CACHE_DIR") {
        Some(dir) if !dir.is_empty() => (repo.join(dir), None),
        _ => {
            let dir = std::env::temp_dir().join(format!("oam-conformance-{}", std::process::id()));
            (dir.clone(), Some(ScratchDir(dir)))
        }
    };
    // The three runner suites (wpt-url, surface, oam-modules) share one
    // subdirectory -- they are single oam invocations, not one of N cases.
    let cache = cache_root.join("runners");
    std::fs::create_dir_all(&cache)?;

    let oam_version = capture_version(&oam, &["--version"]);

    // oam_version already carries the "oam " program-name prefix from
    // `oam --version`; don't prepend another (was "oam oam 0.0.1"). The node
    // PATH is printed because "which node" is the question every leg's log has
    // to answer -- the version alone cannot tell a provisioned pin from a
    // same-numbered binary somewhere else.
    let node_path = node
        .as_deref()
        .map(|node| capture_version(Path::new(node), &["-p", "process.execPath"]))
        .unwrap_or_else(|| "-".to_string());
    println!(
        "{oam_version} vs node {node_version} ({node_path}); pinned {pinned_node} ({})",
        if oracle_warning.is_none() {
            "matches"
        } else {
            "MISMATCH, allowed"
        }
    );

    // ------------------------------------------------------------ wpt-url
    println!("suite: wpt-url");
    let vendor = repo.join("conformance/vendor/wpt/url");
    let runner = repo.join("conformance/runners/wpt_url.mjs");
    let output = run_with_timeout(
        Command::new(&oam)
            .arg("run")
            .arg(&runner)
            .arg("--no-check")
            .arg("--")
            .arg(&vendor)
            .env("OAM_CACHE_DIR", &cache)
            .current_dir(&repo),
        Duration::from_secs(120),
    )?;
    let wpt: Value = serde_json::from_str(output.stdout.trim()).with_context(|| {
        format!(
            "wpt_url runner produced unparseable output; stderr: {}",
            output.stderr
        )
    })?;

    // ------------------------------------------------------------ surface
    println!("suite: surface");
    let surface_runner = repo.join("conformance/runners/surface.mjs");
    let output = run_with_timeout(
        Command::new(&oam)
            .arg("run")
            .arg(&surface_runner)
            .arg("--no-check")
            .env("OAM_CACHE_DIR", &cache)
            .current_dir(&repo),
        Duration::from_secs(60),
    )?;
    let surface: Value = serde_json::from_str(output.stdout.trim())
        .with_context(|| format!("surface runner failed; stderr: {}", output.stderr))?;
    let module_count = |v: &Value| {
        let map = v.as_object().cloned().unwrap_or_default();
        let total = map.len();
        let have = map.values().filter(|x| x.as_bool() == Some(true)).count();
        (have, total)
    };
    let (modules_have, modules_total) = module_count(&surface["modules"]);
    let (globals_have, globals_total) = module_count(&surface["globals"]);

    // ------------------------------------------------------ export parity
    // The same runner under NODE, so the oracle is the installed Node on this
    // host rather than a checked-in list: platform-conditional exports (the
    // WSA* errnos on Windows, the SIG* set on POSIX) are then correct by
    // construction instead of needing a manifest per platform.
    let node_surface: Option<Value> = match node.as_deref() {
        Some(node) => {
            let output = run_with_timeout(
                Command::new(node).arg(&surface_runner).current_dir(&repo),
                Duration::from_secs(60),
            )?;
            Some(serde_json::from_str(output.stdout.trim()).with_context(|| {
                format!(
                    "surface runner under node failed; stderr: {}",
                    output.stderr
                )
            })?)
        }
        None => None,
    };
    let gaps = load_surface_gaps(&repo)?;
    // Each section records the Node it was measured against. A different Node
    // here publishes a different set of export names, so gaps can appear or
    // vanish for reasons that have nothing to do with oam -- say so rather
    // than let a version bump read as a regression. The recorded string is
    // "<version> on <platform>-<arch>"; its first token is compared exactly,
    // since a prefix match would call v22.23.50 the same release as v22.23.5.
    if let Some(section) = gaps.as_ref()
        && let Some(recorded) = section["generatedAgainst"].as_str()
        && recorded.split_whitespace().next() != Some(node_version.trim())
    {
        println!(
            "note: surface-gaps \"{}\" section was recorded against {recorded}, this host runs \
             {node_version}. Export-name differences may be Node's, not oam's. If this host \
             runs the pinned Node, the section is stale: re-measure it with \
             scripts/gen-surface-gaps.mjs on this platform (build-platforms-tailnet.sh / \
             build-platforms-mac-linux.sh --mode=surface-gaps for darwin / linux).",
            node_platform()
        );
    }
    let exports = compare_exports(gaps.as_ref(), &surface, node_surface.as_ref());

    // ------------------------------------------- oam module declarations
    // The other direction of the same contract: not "does oam have Node's
    // exports" but "does oam's own TYPE surface have oam's own exports".
    // crates/oam_ts injects crates/oam_ts/types/oam.d.ts into every check, so
    // a name js/mcp.js exports and that file does not declare is a TS2305 on
    // a program that runs -- the runtime rejecting its own module -- and a
    // name declared there that the JS does not export is an API promise
    // nothing implements. Both fail below. Node takes no part: these modules
    // are oam's, so the oracle is the runtime itself.
    println!("suite: oam-module-types");
    let modules_runner = repo.join("conformance/runners/oam_modules.mjs");
    let output = run_with_timeout(
        Command::new(&oam)
            .arg("run")
            .arg(&modules_runner)
            .arg("--no-check")
            .env("OAM_CACHE_DIR", &cache)
            .current_dir(&repo),
        Duration::from_secs(60),
    )?;
    let live_modules: Value = serde_json::from_str(output.stdout.trim())
        .with_context(|| format!("oam_modules runner failed; stderr: {}", output.stderr))?;
    let declarations_path = repo.join("crates/oam_ts/types/oam.d.ts");
    let declarations = std::fs::read_to_string(&declarations_path).with_context(|| {
        format!(
            "{} is missing. oam_ts compiles it in, so without it every `oam check` \
             is back to TS2307 on `oam:` imports; restore it from git.",
            declarations_path.display()
        )
    })?;
    let declared = declared_names(&declarations)?;
    let types_ratchet_path = repo.join("conformance/oam-module-types.json");
    let types_ratchet: Value = serde_json::from_str(
        &std::fs::read_to_string(&types_ratchet_path)
            .with_context(|| format!("{} is a committed artifact and this gate cannot run without it; restore it from git", types_ratchet_path.display()))?,
    )
    .with_context(|| format!("parsing {}", types_ratchet_path.display()))?;
    let module_types = compare_declarations(&types_ratchet, &live_modules, &declared);

    // --------------------------------------------------- node-differential
    println!("suite: node-differential");
    let cases_dir = repo.join("conformance/cases");
    let mut cases: Vec<PathBuf> = std::fs::read_dir(&cases_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("mjs"))
        .collect();
    cases.sort();

    let mut diff_results = Vec::new();
    let mut diff_pass = 0usize;
    // Cases both runtimes cut short with their own watchdog, agreeing up to
    // the shorter cut: compared no further, not counted as identical, and
    // named in a warning of their own.
    let mut diff_watchdog = Vec::new();

    // The pairs run on a worker pool: every case binds its own ephemeral
    // ports and carries no cross-case state, so the only shared resource is
    // the box. Results are collected per slot and reported in the sorted
    // case order, whatever order the workers finish in -- the scorecard's
    // rows and the gate's arithmetic must not depend on scheduling.
    //
    // Worker count: half the cores, 2-8. Full-core parallelism is the load
    // that made the knife-edge TLS cases miss their own watchdogs (below);
    // the ceiling keeps a many-core box from doing the same.
    let workers = worker_count();
    println!("  ({workers} worker(s); OAM_CONFORMANCE_JOBS to change)");

    if node.as_deref().is_none() {
        for case in &cases {
            let name = case
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            diff_results
                .push(json!({ "case": name, "status": "skipped", "reason": "node absent" }));
        }
    }
    if let Some(oracle) = node.as_deref() {
        let slots: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
        let run_case = |slot: usize| -> Result<()> {
            let case = &cases[slot];
            let name = case
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            // One cache subdirectory per case, keyed by the file stem: with
            // the root on OAM_CONFORMANCE_CACHE_DIR this is what survives
            // the run and warms the next one. A stem is unique -- the cases
            // live in one flat directory.
            let cache = cache_root.join(
                case.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            std::fs::create_dir_all(&cache)?;
            // Hermetic color env: Node honors FORCE_COLOR/COLORTERM even when
            // piped, so a terminal that force-enables color (Yaw sets
            // FORCE_COLOR=3) makes every differential line "diverge" on invisible
            // ANSI escapes. Strip the forcing vars and set NO_COLOR for BOTH
            // sides so the diff never depends on the invoking terminal.
            let oam_out = run_with_timeout(
                Command::new(&oam)
                    .arg("run")
                    .arg(case)
                    .arg("--no-check")
                    .env("OAM_CACHE_DIR", &cache)
                    .env_remove("FORCE_COLOR")
                    .env_remove("COLORTERM")
                    .env_remove("CLICOLOR_FORCE")
                    .env("NO_COLOR", "1")
                    .current_dir(&repo),
                CASE_CEILING,
            )?;
            let node_out = run_with_timeout(
                Command::new(oracle)
                    .arg(case)
                    .env_remove("FORCE_COLOR")
                    .env_remove("COLORTERM")
                    .env_remove("CLICOLOR_FORCE")
                    .env("NO_COLOR", "1")
                    .current_dir(&repo),
                CASE_CEILING,
            )?;
            let fired = watchdog_sides(&oam_out, &node_out);
            let outcome = if differential_timed_out(&oam_out, &node_out) {
                let row = timeout_row(&name, &oam_out, &node_out);
                print!("{}", timeout_block(&row, fired));
                Outcome::Timeout(row)
            } else {
                let verdict = verdict(&oam_out, &node_out);
                if verdict == Verdict::Watchdog {
                    let row = watchdog_row(&name, &oam_out, &node_out);
                    let pipes = pipe_held_note(&oam_out, &node_out);
                    println!(
                        "  WATCHDOG {name} (both runtimes cut it short; compared up to the shorter cut){pipes}"
                    );
                    Outcome::Watchdog(row)
                } else if verdict == Verdict::Pass {
                    println!("  pass {name}");
                    Outcome::Pass
                } else {
                    let detail =
                        first_difference(&normalize(&oam_out.stdout), &normalize(&node_out.stdout));
                    // Print the divergence to stdout, not just the scorecard JSON: the
                    // scorecard is a file on the box that ran the gate, and a release
                    // leg's is on a remote host, so a platform-specific FAIL (e.g. a
                    // case that only diverges on Linux) was undiagnosable from the
                    // leg's log alone.
                    //
                    // The whole block goes out in ONE print: with several workers
                    // printing at once, separate println!s interleave and only the
                    // header line carries the case name.
                    print!("{}", fail_block(&name, fired, &oam_out, &node_out, &detail));
                    Outcome::Fail(json!({
                        "case": name,
                        "status": "fail",
                        "watchdog": fired,
                        "exit": { "oam": oam_out.code, "node": node_out.code },
                        "firstDifference": detail,
                        "oamStderr": oam_out.stderr.lines().take(3).collect::<Vec<_>>().join(" | "),
                    }))
                }
            };
            *slots[slot].lock().unwrap() = Some(outcome);
            Ok(())
        };
        let stray = run_pool(&cases, workers, &run_case, &slots);
        let (rows, pass, watchdog) = reassemble(&slots, &cases);
        // The receipts must not be rewritten off a broken harness: a
        // harness-error row -- or a panic that landed between cases -- fails
        // the run here, before write_receipts.
        if let Some(problems) = harness_problems(stray, &rows) {
            bail!(
                "node-differential harness error(s): {problems}
The receipts were NOT rewritten; fix the harness and re-run."
            );
        }
        diff_pass += pass;
        diff_watchdog.extend(watchdog);
        diff_results.extend(rows);
    }
    let diff_total = cases.len();

    // ---------------------------------------------------------- scorecard
    let commit = git_short_commit(&repo);
    let scorecard = json!({
        "schema": "oam-conformance/1",
        "commit": commit,
        "oamVersion": oam_version,
        "nodeVersion": node_version,
        "host": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        "suites": {
            "wptUrl": {
                "constructor": wpt["constructor"],
                "setters": wpt["setters"],
                "failureCount": wpt["failureCount"],
                "failureSample": wpt["failureSample"],
                "source": "web-platform-tests url/resources (vendored snapshot; see conformance/vendor/wpt/url/README.md)",
            },
            "nodeDifferential": {
                "pass": diff_pass,
                "total": diff_total,
                "cases": diff_results,
            },
            "surface": {
                "modules": { "have": modules_have, "total": modules_total, "detail": surface["modules"] },
                "globals": { "have": globals_have, "total": globals_total, "detail": surface["globals"] },
                "exports": {
                    "skipped": exports.skipped,
                    "platform": node_platform(),
                    "noBaseline": exports.no_baseline,
                    "nodeTotal": exports.node_total,
                    "nodeGlobalTotal": exports.node_global_total,
                    "globalMissing": exports.global_missing,
                    "knownMissing": exports.known_missing,
                    "unknownRatchet": exports.unknown_listed.iter()
                        .map(|(m, k)| json!({ "module": m, "names": k }))
                        .collect::<Vec<_>>(),
                    "newMissing": exports.new_missing.iter()
                        .map(|(m, k)| json!({ "module": m, "names": k }))
                        .collect::<Vec<_>>(),
                    "staleRatchet": exports.stale.iter()
                        .map(|(m, k)| json!({ "module": m, "names": k }))
                        .collect::<Vec<_>>(),
                    "absentModules": exports.new_absent_modules.clone(),
                    "staleAbsentModules": exports.stale_absent_modules.clone(),
                    "extra": exports.extra.iter()
                        .map(|(m, k)| json!({ "module": m, "names": k }))
                        .collect::<Vec<_>>(),
                },
            },
            "oamModuleTypes": {
                "liveTotal": module_types.live_total,
                "deliberatelyUndeclared": module_types.allowed,
                "missing": module_types.missing.iter()
                    .map(|(m, k)| json!({ "module": m, "names": k }))
                    .collect::<Vec<_>>(),
                "extra": module_types.extra.iter()
                    .map(|(m, k)| json!({ "module": m, "names": k }))
                    .collect::<Vec<_>>(),
                "staleRatchet": module_types.stale.iter()
                    .map(|(m, k)| json!({ "module": m, "names": k }))
                    .collect::<Vec<_>>(),
                "unprobedModules": module_types.unprobed.clone(),
                "detail": live_modules["exportNames"].clone(),
            },
        },
    });
    let scorecard_path = repo.join("conformance/scorecard.json");
    // Held, not written yet: the receipts are compared and written as a GROUP
    // at the end of this function. See write_receipts.
    let scorecard_json = serde_json::to_string_pretty(&scorecard)?;

    // ---------------------------------------------------------- dashboard
    let ctor_pass = wpt["constructor"]["pass"].as_u64().unwrap_or(0);
    let ctor_total = wpt["constructor"]["total"].as_u64().unwrap_or(0);
    let set_pass = wpt["setters"]["pass"].as_u64().unwrap_or(0);
    let set_total = wpt["setters"]["total"].as_u64().unwrap_or(0);
    let pct = |p: u64, t: u64| {
        if t == 0 {
            0.0
        } else {
            (p as f64) * 100.0 / (t as f64)
        }
    };

    let mut md = String::new();
    md.push_str("# oam conformance scorecard\n\n");
    md.push_str("Generated by `cargo run -p xtask -- conformance` — do not edit by hand.\n");
    md.push_str(
        "Machine-readable twin: [`conformance/scorecard.json`](conformance/scorecard.json).\n\n",
    );
    md.push_str(&format!(
        "Commit `{commit}` | {oam_version} | node {node_version} | host {}-{}\n\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    md.push_str(STAMP_NOTE);
    // Its own line, NOT folded into the Commit stamp above: write_receipts
    // ignores that line when deciding whether results changed, and a receipt
    // produced against the wrong Node must never compare equal to one
    // produced against the pin.
    if oracle_warning.is_some() {
        md.push_str(&format!(
            "> **Not a parity receipt:** the oracle was node {node_version}, not the {pinned_node} \
             pinned in `.node-version` (run with `OAM_ALLOW_NODE_MISMATCH=1`).\n\n"
        ));
    }
    md.push_str("## WPT: URL (official web-platform-tests data)\n\n");
    md.push_str("| suite | pass | total | % |\n|---|---|---|---|\n");
    md.push_str(&format!(
        "| URL constructor | {ctor_pass} | {ctor_total} | {:.1}% |\n",
        pct(ctor_pass, ctor_total)
    ));
    md.push_str(&format!(
        "| URL setters | {set_pass} | {set_total} | {:.1}% |\n\n",
        pct(set_pass, set_total)
    ));
    md.push_str("## Node differential (same script, both runtimes, byte-identical stdout)\n\n");
    md.push_str(&format!(
        "**{diff_pass} / {diff_total} cases identical to Node {node_version}.**\n\n"
    ));
    // A `watchdog` row is never counted as identical. Say so beside the
    // headline, and name which rows are the harness's own deliberate
    // self-test rather than a host too slow for the case's budget.
    if !diff_watchdog.is_empty() {
        let (deliberate, accidental): (Vec<&String>, Vec<&String>) = diff_watchdog
            .iter()
            .partition(|name| is_deliberate_watchdog(&cases_dir.join(name)));
        md.push_str(&format!(
            "{} case(s) scored `watchdog`: both runtimes were cut short by the case's own \
             watchdog, output was compared only up to the cut, and the case is not counted \
             as identical.",
            diff_watchdog.len()
        ));
        if !deliberate.is_empty() {
            md.push_str(&format!(
                " Deliberate harness self-test (cuts itself on purpose to pin this scoring): {}.",
                join_names(&deliberate)
            ));
        }
        if !accidental.is_empty() {
            md.push_str(&format!(
                " Cut short on this host, not compared past the cut: {}.",
                join_names(&accidental)
            ));
        }
        md.push_str("\n\n");
    }
    md.push_str("| case | status |\n|---|---|\n");
    for result in &diff_results {
        md.push_str(&format!(
            "| {} | {} |\n",
            result["case"].as_str().unwrap_or("?"),
            result["status"].as_str().unwrap_or("?")
        ));
    }
    md.push_str("\n## Builtin surface\n\n");
    md.push_str(&format!(
        "- Node builtin modules loading: **{modules_have} / {modules_total}**\n"
    ));
    md.push_str(&format!(
        "- Runtime globals present: **{globals_have} / {globals_total}**\n\n"
    ));
    md.push_str("Surface is breadth, not depth — the differential and WPT suites measure depth.\n");
    md.push_str("Per-name detail lives in the JSON scorecard.\n\n");

    md.push_str("### Builtin export parity\n\n");
    if exports.skipped {
        md.push_str("Skipped — Node absent on this host.\n");
    } else if exports.no_baseline {
        md.push_str(&format!(
            "Measured but **not gated**: `conformance/surface-gaps.json` has no `{}` section. \
             Record one with `node scripts/gen-surface-gaps.mjs` on this host.\n",
            node_platform()
        ));
    } else {
        let implemented = exports.present();
        // The headline total is two kinds of name, and it used to be
        // published as if it were one: the runner folds the own-property
        // names of the probed globals and their prototypes into the same map
        // (`global:` keys), so `length` / `name` / `prototype` were being
        // counted as "builtin export names". Say the split.
        md.push_str(&format!(
            "**{implemented} / {} Node builtin surface names present** ({} known-missing, tracked \
             in [`conformance/surface-gaps.json`](conformance/surface-gaps.json)): \
             {} / {} export names of `node:` builtin modules, and {} / {} own-property names of \
             the probed globals and their prototypes (the `global:` keys).\n\n",
            exports.node_total,
            exports.known_missing,
            exports.modules_present(),
            exports.module_total(),
            exports.globals_present(),
            exports.node_global_total
        ));
        md.push_str(
            "A builtin's ESM named exports are its module object's own enumerable keys, so a \
             missing export name is a link-time `SyntaxError` that kills the importing program \
             outright — not a lazy failure at the call site. A missing property of a global is \
             not a link error (it reads as `undefined`), but it is diffed and ratcheted the same \
             way. The ratchet gates on NEW gaps and forces the known list to shrink.\n",
        );
    }
    md.push_str("\n### oam's own modules\n\n");
    md.push_str(&format!(
        "**{} export names across `oam:mcp`, `oam:test`, `oam:ai`, `oam:permissions` and the \
         `oam` global**, every one of them declared in \
         [`crates/oam_ts/types/oam.d.ts`](crates/oam_ts/types/oam.d.ts){}.\n\n",
        module_types.live_total,
        if module_types.allowed == 0 {
            String::new()
        } else {
            format!(
                " except {} deliberately left undeclared (with reasons, in \
                 [`conformance/oam-module-types.json`](conformance/oam-module-types.json))",
                module_types.allowed
            )
        }
    ));
    md.push_str(
        "oam_ts injects those declarations into every check, so an undeclared export is a \
         TS2305 on a program that runs and a declared name the module does not export is an \
         API promise nothing implements. The gate fails on both.\n",
    );

    let rewrote = write_receipts(&[
        (scorecard_path, scorecard_json),
        (repo.join("CONFORMANCE.md"), md),
    ])?;

    println!();
    println!(
        "wpt-url: constructor {ctor_pass}/{ctor_total} ({:.1}%), setters {set_pass}/{set_total} ({:.1}%)",
        pct(ctor_pass, ctor_total),
        pct(set_pass, set_total)
    );
    if diff_watchdog.is_empty() {
        println!("node-differential: {diff_pass}/{diff_total}");
    } else {
        println!(
            "node-differential: {diff_pass}/{diff_total} ({} cut short by their own watchdog, \
             compared only up to the cut)",
            diff_watchdog.len()
        );
    }
    println!(
        "surface: modules {modules_have}/{modules_total}, globals {globals_have}/{globals_total}"
    );
    if exports.skipped {
        println!("surface-exports: skipped (node absent)");
    } else {
        println!(
            "surface-exports: {}/{} node surface names present (module exports {}/{}, global \
             properties {}/{}; {} known-missing, {} new, {} stale)",
            exports.present(),
            exports.node_total,
            exports.modules_present(),
            exports.module_total(),
            exports.globals_present(),
            exports.node_global_total,
            exports.known_missing,
            exports
                .new_missing
                .iter()
                .map(|(_, n)| n.len())
                .sum::<usize>()
                + exports.new_absent_modules.len(),
            exports.stale.iter().map(|(_, n)| n.len()).sum::<usize>()
                + exports.stale_absent_modules.len(),
        );
    }
    println!(
        "oam-module-types: {} export name(s) declared ({} deliberately undeclared, {} missing, \
         {} declared-but-absent)",
        module_types.live_total - module_types.allowed,
        module_types.allowed,
        module_types
            .missing
            .iter()
            .map(|(_, n)| n.len())
            .sum::<usize>(),
        module_types
            .extra
            .iter()
            .map(|(_, n)| n.len())
            .sum::<usize>(),
    );
    println!(
        "{}",
        if rewrote {
            "wrote CONFORMANCE.md + conformance/scorecard.json (results changed)"
        } else {
            "CONFORMANCE.md + conformance/scorecard.json unchanged (tree left clean)"
        }
    );

    // Gate: the hand-curated node-differential cases are the deterministic
    // node-compat guard (byte-identical stdout+exit vs Node). Any divergence
    // fails the run (non-zero exit), which is what makes the conformance step
    // of scripts/ci-local.sh and of each release leg a gate rather than an
    // advisory. The scorecard receipts above are still written first.
    //
    // A case BOTH runtimes cut short with their own watchdog, agreeing on
    // everything both printed and on the exit code, is the host's clock, not
    // a divergence: it does not fail the run, but it is never counted as
    // identical either, and it is named here so the number above is never
    // read as covering what came after the cut.
    //
    // OAM_CONFORMANCE_DIFFERENTIAL_ADVISORY=1 (set by the release legs, via
    // scripts/build-remote.sh) turns this one gate into a report: each case
    // that did not match Node prints a `FOLLOW-UP node-differential:` line the
    // release orchestrators collect, and the run goes on to the remaining
    // gates, which still fail it. ci-local.sh leaves it unset, so a divergence
    // still blocks a merge.
    if diff_pass + diff_watchdog.len() < diff_total {
        let shortfall = differential_shortfall(&diff_results, diff_pass, diff_total);
        if std::env::var("OAM_CONFORMANCE_DIFFERENTIAL_ADVISORY").as_deref() == Ok("1") {
            println!("\nWARNING: {shortfall} -- advisory on this run, recorded as follow-ups:");
            for line in differential_follow_ups(&diff_results) {
                println!("{line}");
            }
        } else {
            bail!("{shortfall}");
        }
    }
    //
    // A case that cuts itself ON PURPOSE (384 pins the scoring) is still
    // scored `watchdog` and still counted above, but it is not a slow host,
    // so it never raises the warning on its own.
    let (deliberate, accidental): (Vec<&String>, Vec<&String>) = diff_watchdog
        .iter()
        .partition(|name| is_deliberate_watchdog(&cases_dir.join(name)));
    if !accidental.is_empty() {
        println!(
            "\nWARNING: {} node-differential case(s) fired their own watchdog under BOTH \
             runtimes, so what they cover past that point was NOT COMPARED on this host:",
            accidental.len()
        );
        for name in &accidental {
            println!("         {name}");
        }
        println!(
            "         They are scored `watchdog`, not `pass`. A host this slow needs the \
             cases to fit their budget, not a higher score."
        );
        if !deliberate.is_empty() {
            println!(
                "         Cut short on purpose (by design, not the host): {}",
                join_names(&deliberate)
            );
        }
    } else if !deliberate.is_empty() {
        println!(
            "\nnote: {} node-differential case(s) cut short by their own watchdog on purpose \
             (scored `watchdog` by design): {}",
            deliberate.len(),
            join_names(&deliberate)
        );
    }

    // Gate: builtin export parity. A name Node exports and oam does not is a
    // link-time SyntaxError in any program that imports it, so an UNRECORDED
    // gap fails the run. Recorded gaps (conformance/surface-gaps.json) pass
    // but must shrink: a listed name oam now has fails too, which is what
    // keeps the list from silently covering the next regression.
    if exports.no_baseline && !exports.skipped {
        println!(
            "\nWARNING: conformance/surface-gaps.json has no \"{}\" section, so builtin \
             export parity was MEASURED BUT NOT GATED on this host.\n         \
             {} name(s) and {} module(s) are missing here. Record them with \
             `node scripts/gen-surface-gaps.mjs` and commit the result.",
            node_platform(),
            exports
                .new_missing
                .iter()
                .map(|(_, n)| n.len())
                .sum::<usize>(),
            exports.new_absent_modules.len(),
        );
    }
    if !exports.skipped && !exports.no_baseline {
        let mut problems = Vec::new();
        for (module, names) in &exports.new_missing {
            problems.push(format!(
                "  {} is missing {} {} not in surface-gaps.json: {}",
                surface_label(module),
                names.len(),
                surface_noun(module),
                names.join(", ")
            ));
        }
        // absentModules holds both kinds of key; say which is which.
        let (absent_globals, absent_modules): (Vec<&String>, Vec<&String>) = exports
            .new_absent_modules
            .iter()
            .partition(|key| is_global_shape(key));
        if !absent_modules.is_empty() {
            problems.push(format!(
                "  modules absent from oam and not in surface-gaps.json: {}",
                join_names(&absent_modules)
            ));
        }
        if !absent_globals.is_empty() {
            problems.push(format!(
                "  global shapes oam does not have at all, not in surface-gaps.json \
                 absentModules: {}",
                join_names(&absent_globals)
            ));
        }
        for (module, names) in &exports.stale {
            problems.push(format!(
                "  {} now HAS {} -- remove from surface-gaps.json (ratchet down)",
                surface_label(module),
                names.join(", ")
            ));
        }
        if !exports.stale_absent_modules.is_empty() {
            problems.push(format!(
                "  now present -- remove from surface-gaps.json absentModules: {}",
                exports.stale_absent_modules.join(", ")
            ));
        }
        if !problems.is_empty() {
            bail!(
                "builtin export parity:\n{}\n\nA missing module export is a link-time \
                 SyntaxError for any program that imports it; a missing property of a global \
                 is `undefined` where Node has a value. Implement it, or record it in \
                 conformance/surface-gaps.json with a reason.",
                problems.join("\n")
            );
        }
        // Advisory, after the gate: entries the diff cannot place.
        if !exports.unknown_listed.is_empty() {
            println!(
                "\nWARNING: conformance/surface-gaps.json \"{}\" lists name(s) Node {node_version} \
                 does not export here, and oam does not either. They are neither known gaps nor \
                 stale ones, so nothing will ever remove them -- a typo, or a name a Node bump \
                 dropped. Delete them (or regenerate with `node scripts/gen-surface-gaps.mjs`):",
                node_platform()
            );
            for (module, names) in &exports.unknown_listed {
                println!("         {}: {}", surface_label(module), names.join(", "));
            }
        }
    }

    // Gate: oam's own declarations. Hand-written types rot within a release,
    // and the failure is silent -- the runtime keeps working while its own
    // checker rejects it -- so drift fails the run in both directions.
    let mut problems = Vec::new();
    for (module, names) in &module_types.missing {
        problems.push(format!(
            "  {module} exports {} name(s) crates/oam_ts/types/oam.d.ts does not declare: {}",
            names.len(),
            names.join(", ")
        ));
    }
    for (module, names) in &module_types.extra {
        problems.push(format!(
            "  crates/oam_ts/types/oam.d.ts declares {} for {module}, which does not export it",
            names.join(", ")
        ));
    }
    for (module, names) in &module_types.stale {
        problems.push(format!(
            "  {module}: {} is recorded in conformance/oam-module-types.json but is now declared \
             (or no longer exported) -- remove the entry (ratchet down)",
            names.join(", ")
        ));
    }
    for module in &module_types.unprobed {
        problems.push(format!(
            "  crates/oam_ts/types/oam.d.ts declares `{module}`, which \
             conformance/runners/oam_modules.mjs did not report on, so its names were never \
             compared -- add the specifier to the runner's MODULES list, or remove the \
             declaration if no such module exists"
        ));
    }
    if !problems.is_empty() {
        bail!(
            "oam module declarations:\n{}\n\nThose declarations are injected into every \
             `oam check`, so an undeclared export type-errors code that runs and a declared \
             name nothing exports type-checks code that cannot. Fix the declarations, or -- \
             for a name that is deliberately not API -- record it in \
             conformance/oam-module-types.json with a reason.",
            problems.join("\n")
        );
    }
    Ok(())
}

/// Outcome of diffing oam's per-builtin export names against Node's.
#[derive(Default)]
struct ExportParity {
    /// Node absent -- nothing was compared.
    skipped: bool,
    /// No ratchet section for this platform. The diff below is still real and
    /// worth reporting, but there is no baseline to gate against, so every
    /// gap lands in `new_missing` and the gate must stay quiet.
    no_baseline: bool,
    /// Export names Node has that oam does not, and that the ratchet already
    /// records. Not a failure; the number is the debt still to pay off.
    known_missing: usize,
    /// Export names missing from oam that the ratchet does NOT record. Each
    /// one is a program that dies at link time with "does not provide an
    /// export named X". GATING.
    new_missing: Vec<(String, Vec<String>)>,
    /// Ratchet entries oam now satisfies. GATING, so the list can only
    /// shrink: a closed gap that stays listed lets the next regression hide
    /// behind it.
    stale: Vec<(String, Vec<String>)>,
    /// Modules Node has that oam does not register at all.
    new_absent_modules: Vec<String>,
    stale_absent_modules: Vec<String>,
    /// Names oam exports that Node does not. Advisory: an extra key cannot
    /// break an import, but it is still a fidelity divergence.
    extra: Vec<(String, Vec<String>)>,
    /// Ratchet `missingExports` names that Node does not export on this host
    /// and oam does not either -- so they are neither `known_missing` nor
    /// `stale`, and would otherwise sit in the list forever (a typo, or a
    /// name a Node bump dropped). Advisory: reported as a warning, because a
    /// run against a non-pinned Node can produce them legitimately.
    unknown_listed: Vec<(String, Vec<String>)>,
    /// Node's total names across every compared key: module export names
    /// PLUS the own-property names under the runner's `global:` keys.
    node_total: usize,
    /// The part of `node_total` that is own-property names of globals and
    /// their prototypes (`global:X`, `global:X.prototype`), not module
    /// exports.
    node_global_total: usize,
    /// Names under `global:` keys that oam lacks, whichever bucket they
    /// landed in (known, new, or a wholly absent shape).
    global_missing: usize,
    /// Node export names belonging to modules oam does not register AT ALL.
    /// Counted separately because the per-name diff never sees them: an
    /// absent module is reported at module granularity and its keys are
    /// skipped, so without this they would silently score as present.
    absent_module_names: usize,
}

impl ExportParity {
    /// Names oam actually has.
    ///
    /// Subtracts all three buckets. `known_missing` + `new_missing` are the
    /// per-name gaps; `absent_module_names` is the 99 names (on
    /// windows-aarch64) living in the 12 modules oam does not register --
    /// `sys` alone is 49 of them. Counting only the first two reported
    /// 1037/1386 where the honest figure is 938/1386, and that number is
    /// published in CONFORMANCE.md.
    fn present(&self) -> usize {
        let missing: usize = self.known_missing
            + self.new_missing.iter().map(|(_, n)| n.len()).sum::<usize>()
            + self.absent_module_names;
        self.node_total.saturating_sub(missing)
    }

    /// Own-property names of the probed globals that oam has.
    fn globals_present(&self) -> usize {
        self.node_global_total.saturating_sub(self.global_missing)
    }

    /// Node's `node:` module export names (the total without the globals).
    fn module_total(&self) -> usize {
        self.node_total.saturating_sub(self.node_global_total)
    }

    /// `node:` module export names oam has.
    fn modules_present(&self) -> usize {
        self.present().saturating_sub(self.globals_present())
    }
}

/// True for the surface runner's `global:X` / `global:X.prototype` keys, which
/// carry a global object's own-property names rather than a module's exports.
fn is_global_shape(key: &str) -> bool {
    key.starts_with("global:")
}

/// A key of the runner's `exportNames` map as a reader should see it. The map
/// holds both builtin modules and global shapes; printing every key as
/// `node:<key>` named a module called `node:global:Buffer.prototype`.
fn surface_label(key: &str) -> String {
    match key.strip_prefix("global:") {
        Some(global) => format!("global {global}"),
        None => format!("node:{key}"),
    }
}

/// What the names under a surface key are: exports of a module, or own
/// properties of a global.
fn surface_noun(key: &str) -> &'static str {
    if is_global_shape(key) {
        "own property name(s)"
    } else {
        "export(s)"
    }
}

/// This host's key in surface-gaps.json, spelled the way node's
/// `process.platform` spells it (the generator is JS and writes those keys).
fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// Read THIS PLATFORM's section of the checked-in ratchet.
///
/// Sections are per-platform because Node's own builtin surface is: the WSA*
/// errnos exist only on Windows, `process.getuid`/`setgid` only on POSIX. A
/// single flat list measured on one host would report the other hosts'
/// platform-only exports as brand-new gaps and redden a release leg that
/// changed nothing.
///
/// `None` means "no baseline for this platform" -- the caller SKIPS rather
/// than gating, the same as when Node is absent. Failing closed here would
/// block every release on a platform until someone generated a file, and
/// passing silently would claim a verification that never happened.
fn load_surface_gaps(repo: &Path) -> Result<Option<Value>> {
    let path = repo.join("conformance/surface-gaps.json");
    // A MISSING FILE is not a missing baseline -- it is a committed artifact
    // that someone deleted, and treating it as "nothing recorded here yet"
    // would silently turn the gate off on every platform at once. Only the
    // per-platform section may be absent.
    if !path.exists() {
        bail!(
            "{} is missing. It is a committed artifact and the export-parity gate \
             cannot run without it; restore it from git, or regenerate with \
             `node scripts/gen-surface-gaps.mjs`.",
            path.display()
        );
    }
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)
        .with_context(|| format!("parsing {}", path.display()))?;
    Ok(doc["platforms"].get(node_platform()).cloned())
}

/// Diff oam's builtin export names against Node's, filtered through the
/// ratchet (conformance/surface-gaps.json, loaded by the caller).
///
/// Pure by design -- no IO -- so the gating decisions are unit-testable the
/// way node_suite::ratchet_violation is. This is the guard for every other
/// export in the runtime; it needs its own tests more than most code does.
fn compare_exports(ratchet: Option<&Value>, oam: &Value, node: Option<&Value>) -> ExportParity {
    let Some(node) = node else {
        return ExportParity {
            skipped: true,
            ..Default::default()
        };
    };
    // No section for this platform: diff against an empty baseline so the
    // numbers are still reported, and flag it so the gate does not fire on
    // gaps nobody has had a chance to record yet.
    let no_baseline = ratchet.is_none();
    let empty_ratchet = json!({ "absentModules": [], "missingExports": {} });
    let ratchet = ratchet.unwrap_or(&empty_ratchet);

    let allowed_absent: Vec<&str> = ratchet["absentModules"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let empty = serde_json::Map::new();
    let node_map = node["exportNames"].as_object().unwrap_or(&empty);
    let oam_map = oam["exportNames"].as_object().unwrap_or(&empty);

    let mut out = ExportParity {
        no_baseline,
        ..Default::default()
    };
    let mut seen_absent = Vec::new();

    for (module, node_entry) in node_map {
        // Only Node's own answer defines the target. A module Node does not
        // have (or whose exports are a primitive) has no named exports to
        // miss.
        let Some(node_keys) = node_entry.as_array() else {
            continue;
        };
        let node_keys: Vec<&str> = node_keys.iter().filter_map(Value::as_str).collect();
        out.node_total += node_keys.len();
        // A `global:` key is a global's own-property names, not a module's
        // exports. Diffed and ratcheted the same way, counted apart so the
        // published figure can say which is which.
        let is_global = is_global_shape(module);
        if is_global {
            out.node_global_total += node_keys.len();
        }

        let oam_entry = oam_map.get(module).unwrap_or(&Value::Bool(false));
        // Module absent in oam entirely: report at module granularity rather
        // than spraying every one of its export names into the diff.
        //
        // Absent is `false` (the runner's require threw) or no entry at all.
        // `null` is NOT absent: the runner writes it for a module that loads
        // but whose exports are a primitive, and keeps it distinct on
        // purpose. Such a module has no named exports, so it falls through
        // with an empty key list and every Node name is diffed per name --
        // which is what an importer of that name would hit.
        if oam_entry.as_bool() == Some(false) {
            seen_absent.push(module.clone());
            out.absent_module_names += node_keys.len();
            if is_global {
                out.global_missing += node_keys.len();
            }
            if !allowed_absent.contains(&module.as_str()) {
                out.new_absent_modules.push(module.clone());
            }
            continue;
        }
        let oam_keys: Vec<&str> = oam_entry
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let listed: Vec<&str> = ratchet["missingExports"][module]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let mut new_missing = Vec::new();
        for key in &node_keys {
            if oam_keys.contains(key) {
                continue;
            }
            if is_global {
                out.global_missing += 1;
            }
            if listed.contains(key) {
                out.known_missing += 1;
            } else {
                new_missing.push((*key).to_string());
            }
        }
        if !new_missing.is_empty() {
            out.new_missing.push((module.clone(), new_missing));
        }

        // Ratchet-down: a listed name oam now HAS must leave the list.
        let stale: Vec<String> = listed
            .iter()
            .filter(|key| oam_keys.contains(key))
            .map(|key| (*key).to_string())
            .collect();
        if !stale.is_empty() {
            out.stale.push((module.clone(), stale));
        }

        // A listed name Node does not export here is covered by neither
        // bucket above: it is not "known" (Node lacks it) and not "stale" (oam
        // lacks it too). A typo, or a name a Node bump dropped.
        let unknown: Vec<String> = listed
            .iter()
            .filter(|key| !node_keys.contains(key) && !oam_keys.contains(key))
            .map(|key| (*key).to_string())
            .collect();
        if !unknown.is_empty() {
            out.unknown_listed.push((module.clone(), unknown));
        }

        let extra: Vec<String> = oam_keys
            .iter()
            .filter(|key| !node_keys.contains(key))
            .map(|key| (*key).to_string())
            .collect();
        if !extra.is_empty() {
            out.extra.push((module.clone(), extra));
        }
    }

    // Listed under a module Node does not have here at all (or whose exports
    // are not an object): the loop above never reaches that module, so every
    // name listed for it is unaccounted for.
    if let Some(listed_modules) = ratchet["missingExports"].as_object() {
        for (module, names) in listed_modules {
            if node_map.get(module).and_then(Value::as_array).is_some() {
                continue;
            }
            let names: Vec<String> = names
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if !names.is_empty() {
                out.unknown_listed.push((module.clone(), names));
            }
        }
    }
    out.unknown_listed.sort();

    // Ratchet-down for modules too.
    out.stale_absent_modules = allowed_absent
        .iter()
        .filter(|m| !seen_absent.contains(&(**m).to_string()))
        // Only claim staleness for modules Node actually has; a name Node
        // dropped in a later release is not oam's to implement.
        .filter(|m| node_map.get(**m).and_then(Value::as_array).is_some())
        .map(|m| (*m).to_string())
        .collect();

    out
}

// ------------------------------------------ oam's own module declarations

/// `crates/oam_ts/types/oam.d.ts` with comments blanked out, plus a
/// per-byte "this is inside a string literal" mask.
///
/// Comments become spaces rather than disappearing so every offset still
/// matches the original file, and the mask is what keeps a brace or a
/// semicolon inside a string from being read as structure.
struct Declarations {
    text: String,
    in_string: Vec<bool>,
}

/// Blank the comments and mark the string literals of a .d.ts.
///
/// ASCII-only by construction (the repo's rule for source and docs), and
/// enforced here because everything below indexes by BYTE: a multi-byte
/// character would make those indices land mid-character and panic.
fn scan_declarations(raw: &str) -> Result<Declarations> {
    if !raw.is_ascii() {
        bail!("oam.d.ts must be ASCII (see the repo's terminal-output rule)");
    }
    let bytes = raw.as_bytes();
    let mut text = String::with_capacity(raw.len());
    let mut in_string = vec![false; raw.len()];
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        // Comments: blanked, newlines kept so line numbers survive.
        if c == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                text.push(' ');
                i += 1;
            }
            continue;
        }
        if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let end = raw[i + 2..]
                .find("*/")
                .map(|at| i + 2 + at + 2)
                .unwrap_or(bytes.len());
            for byte in &bytes[i..end] {
                text.push(if *byte == b'\n' { '\n' } else { ' ' });
            }
            i = end;
            continue;
        }
        if c == b'"' || c == b'\'' || c == b'`' {
            text.push(c as char);
            i += 1;
            while i < bytes.len() && bytes[i] != c {
                // A backslash escapes the next byte, closing quote included.
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    in_string[i] = true;
                    text.push(bytes[i] as char);
                    i += 1;
                }
                in_string[i] = true;
                text.push(bytes[i] as char);
                i += 1;
            }
            if i < bytes.len() {
                text.push(c as char);
                i += 1;
            }
            continue;
        }
        text.push(c as char);
        i += 1;
    }
    Ok(Declarations { text, in_string })
}

impl Declarations {
    /// Is `word` present at `at` as a whole token (not the tail of an
    /// identifier, not inside a string)?
    fn word_at(&self, at: usize, word: &str) -> bool {
        if self.in_string.get(at).copied().unwrap_or(true) {
            return false;
        }
        if !self.text[at..].starts_with(word) {
            return false;
        }
        let before_ok = at == 0 || !is_ident_byte(self.text.as_bytes()[at - 1]);
        let after = self.text.as_bytes().get(at + word.len()).copied();
        before_ok && !after.is_some_and(is_ident_byte)
    }

    /// The identifier starting at `at`, and the offset just past it.
    fn ident_at(&self, at: usize) -> Option<(String, usize)> {
        let bytes = self.text.as_bytes();
        let mut end = at;
        while end < bytes.len() && is_ident_byte(bytes[end]) {
            end += 1;
        }
        (end > at).then(|| (self.text[at..end].to_string(), end))
    }

    /// Skip whitespace forward from `at`.
    fn skip_space(&self, mut at: usize) -> usize {
        let bytes = self.text.as_bytes();
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        at
    }

    /// The body of the block whose `{` is at `open`: (first byte, byte after
    /// the last). None = unbalanced.
    fn body(&self, open: usize) -> Option<(usize, usize)> {
        let bytes = self.text.as_bytes();
        let mut depth = 0usize;
        let mut i = open;
        while i < bytes.len() {
            if !self.in_string[i] {
                match bytes[i] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some((open + 1, i));
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        None
    }

    /// The next code (non-string) occurrence of `needle` at or after `at`.
    fn find_code(&self, at: usize, needle: char) -> Option<usize> {
        let bytes = self.text.as_bytes();
        (at..bytes.len()).find(|i| !self.in_string[*i] && bytes[*i] == needle as u8)
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// The VALUE names a `declare module` block exports.
///
/// Types are excluded deliberately: an `interface` or `type` has no key on
/// the module object at runtime, so counting it would report every exported
/// type as a name the JS is missing.
fn module_value_names(decls: &Declarations, start: usize, end: usize) -> Result<Vec<String>> {
    let bytes = decls.text.as_bytes();
    let mut exported: Vec<String> = Vec::new();
    let mut types: Vec<String> = Vec::new();
    let mut depth = 0i32;
    let mut i = start;
    while i < end {
        if decls.in_string[i] {
            i += 1;
            continue;
        }
        match bytes[i] {
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' => depth -= 1,
            _ => {}
        }
        if depth != 0 {
            i += 1;
            continue;
        }
        // A nested `export` is not legal TypeScript, so only the block's own
        // top level can carry one.
        for keyword in ["interface", "type"] {
            if decls.word_at(i, keyword)
                && let Some((name, _)) = decls.ident_at(decls.skip_space(i + keyword.len()))
            {
                types.push(name);
            }
        }
        if !decls.word_at(i, "export") {
            i += 1;
            continue;
        }
        let after = decls.skip_space(i + "export".len());
        if decls.word_at(after, "default") {
            exported.push("default".to_string());
            i = decls.find_code(after, ';').map_or(end, |at| at + 1);
            continue;
        }
        if bytes.get(after) == Some(&b'{') {
            let (list_start, list_end) = decls
                .body(after)
                .context("unbalanced export list in oam.d.ts")?;
            for entry in decls.text[list_start..list_end].split(',') {
                let entry = entry.trim();
                if entry.is_empty() {
                    continue;
                }
                // `export { a as b }` would make the declared name differ
                // from the local one; nothing in this file needs it, and
                // guessing which side the module object publishes is exactly
                // the kind of drift this gate exists to catch.
                if entry.split_whitespace().count() != 1 {
                    bail!("oam.d.ts export entry {entry:?} is not a bare name");
                }
                exported.push(entry.to_string());
            }
            i = list_end + 1;
            continue;
        }
        // `export <kind> <name>`: the name is the identifier after the kind.
        let Some((kind, kind_end)) = decls.ident_at(after) else {
            bail!("oam.d.ts has an `export` this gate cannot read");
        };
        if !matches!(
            kind.as_str(),
            "const" | "let" | "var" | "function" | "class" | "interface" | "type" | "enum"
        ) {
            bail!("oam.d.ts has an unsupported `export {kind}` -- teach the gate about it");
        }
        let Some((name, name_end)) = decls.ident_at(decls.skip_space(kind_end)) else {
            bail!("oam.d.ts has an `export {kind}` with no name");
        };
        if matches!(kind.as_str(), "interface" | "type") {
            types.push(name.clone());
        }
        exported.push(name);
        i = name_end;
    }
    let mut values: Vec<String> = exported
        .into_iter()
        .filter(|name| !types.contains(name))
        .collect();
    values.sort();
    values.dedup();
    Ok(values)
}

/// The member names of an interface body -- the `oam` global's surface.
fn interface_member_names(decls: &Declarations, start: usize, end: usize) -> Result<Vec<String>> {
    let bytes = decls.text.as_bytes();
    let mut names = Vec::new();
    let mut depth = 0i32;
    let mut member_start = start;
    let mut i = start;
    while i <= end {
        let terminator = i == end || (!decls.in_string[i] && bytes[i] == b';' && depth == 0);
        if i < end && !decls.in_string[i] {
            // Angle brackets are deliberately NOT counted: `=>` in a member
            // type would close a group that never opened, and a `;` can only
            // reach depth 0 inside a generic argument through a braces group
            // that IS counted.
            match bytes[i] {
                b'{' | b'(' | b'[' => depth += 1,
                b'}' | b')' | b']' => depth -= 1,
                _ => {}
            }
        }
        if terminator {
            let mut at = decls.skip_space(member_start);
            if decls.word_at(at, "readonly") {
                at = decls.skip_space(at + "readonly".len());
            }
            if at < i.min(end) {
                let Some((name, _)) = decls.ident_at(at) else {
                    bail!(
                        "oam.d.ts interface member {:?} does not start with a name",
                        decls.text[member_start..i.min(end)].trim()
                    );
                };
                names.push(name);
            }
            member_start = i + 1;
        }
        i += 1;
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Value names `crates/oam_ts/types/oam.d.ts` declares, keyed by the
/// specifier they belong to (`oam:mcp`, ..., and `oam` for the global).
///
/// A hand-rolled scan rather than a TypeScript parse. tsgo could answer this
/// exactly, but it is an OPTIONAL external toolchain -- a gate that skips
/// itself when it is absent is not a gate -- and no TS parser exists in this
/// workspace. The scan is narrow on purpose: every `export` form it does not
/// recognize is an error, so a future edit in another style fails loudly
/// here instead of quietly reporting its names as undeclared.
fn declared_names(source: &str) -> Result<BTreeMap<String, Vec<String>>> {
    let decls = scan_declarations(source)?;
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut i = 0;
    while i < decls.text.len() {
        if decls.word_at(i, "declare") {
            let after = decls.skip_space(i + "declare".len());
            if decls.word_at(after, "module") {
                let quote = decls
                    .find_code(after, '"')
                    .context("declare module with no specifier in oam.d.ts")?;
                let name_end = decls.text[quote + 1..]
                    .find('"')
                    .map(|at| quote + 1 + at)
                    .context("unterminated specifier in oam.d.ts")?;
                let name = decls.text[quote + 1..name_end].to_string();
                let open = decls
                    .find_code(name_end, '{')
                    .context("declare module with no body in oam.d.ts")?;
                let (start, end) = decls.body(open).context("unbalanced module body")?;
                out.insert(name, module_value_names(&decls, start, end)?);
                i = end + 1;
                continue;
            }
        }
        // The global's surface is the OamGlobal interface `declare const oam`
        // is typed with; `oam` keys the map so it lines up with the runner's
        // own name for it.
        if decls.word_at(i, "interface") {
            let after = decls.skip_space(i + "interface".len());
            if decls.word_at(after, "OamGlobal") {
                let open = decls
                    .find_code(after, '{')
                    .context("interface OamGlobal with no body")?;
                let (start, end) = decls.body(open).context("unbalanced OamGlobal body")?;
                out.insert(
                    "oam".to_string(),
                    interface_member_names(&decls, start, end)?,
                );
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    if !out.contains_key("oam") {
        bail!("oam.d.ts declares no `interface OamGlobal` -- the global is ungated");
    }
    Ok(out)
}

/// Outcome of diffing the declarations against the modules oam publishes.
#[derive(Default)]
struct DeclParity {
    /// Exported at runtime, declared nowhere, not recorded as deliberate.
    /// Each one is a TS2305 (or TS2339 for the global) on code that RUNS.
    /// GATING.
    missing: Vec<(String, Vec<String>)>,
    /// Declared but not exported: an API promise nothing implements, which
    /// type-checks and then fails at runtime. GATING.
    extra: Vec<(String, Vec<String>)>,
    /// Recorded-as-deliberate entries that are now declared, or that the
    /// module no longer exports. GATING, so the list can only shrink.
    stale: Vec<(String, Vec<String>)>,
    /// Specifiers oam.d.ts declares that the runner did not report on, so
    /// nothing compared them: a real module missing from
    /// conformance/runners/oam_modules.mjs, or a declaration for a module
    /// that does not exist. GATING.
    unprobed: Vec<String>,
    /// Names deliberately left undeclared and still exported.
    allowed: usize,
    /// Export names compared across every module.
    live_total: usize,
}

/// Diff the runtime's own export names against what oam.d.ts declares,
/// filtered through conformance/oam-module-types.json.
///
/// Pure, like `compare_exports`, so the gating decisions are unit-testable
/// without a runtime or a checker.
fn compare_declarations(
    ratchet: &Value,
    live: &Value,
    declared: &BTreeMap<String, Vec<String>>,
) -> DeclParity {
    let empty = serde_json::Map::new();
    let live_map = live["exportNames"].as_object().unwrap_or(&empty);
    let mut out = DeclParity::default();

    for (module, names) in live_map {
        let live_names: Vec<&str> = names
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.live_total += live_names.len();
        let declared_names: Vec<&str> = declared
            .get(module)
            .map(|names| names.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let deliberate: Vec<&str> = ratchet["undeclared"][module]
            .as_object()
            .map(|entries| entries.keys().map(String::as_str).collect())
            .unwrap_or_default();

        let mut missing = Vec::new();
        for name in &live_names {
            if declared_names.contains(name) {
                continue;
            }
            if deliberate.contains(name) {
                out.allowed += 1;
            } else {
                missing.push((*name).to_string());
            }
        }
        if !missing.is_empty() {
            out.missing.push((module.clone(), missing));
        }

        let extra: Vec<String> = declared_names
            .iter()
            .filter(|name| !live_names.contains(name))
            .map(|name| (*name).to_string())
            .collect();
        if !extra.is_empty() {
            out.extra.push((module.clone(), extra));
        }

        let stale: Vec<String> = deliberate
            .iter()
            .filter(|name| declared_names.contains(name) || !live_names.contains(name))
            .map(|name| (*name).to_string())
            .collect();
        if !stale.is_empty() {
            out.stale.push((module.clone(), stale));
        }
    }

    // A recorded module the runtime no longer publishes at all: the entry
    // outlived its module and would otherwise excuse a future name silently.
    if let Some(entries) = ratchet["undeclared"].as_object() {
        for (module, names) in entries {
            if live_map.contains_key(module) {
                continue;
            }
            out.stale.push((
                module.clone(),
                names
                    .as_object()
                    .map(|n| n.keys().cloned().collect())
                    .unwrap_or_default(),
            ));
        }
    }

    // The other blind side: the loop above walks only what the RUNNER
    // reported, and the runner probes a hardcoded specifier list. A
    // `declare module` block for a specifier outside that list was never
    // compared in either direction -- whether the module is real (the runner
    // is missing it) or not (the declarations promise a module nothing
    // publishes).
    out.unprobed = declared
        .keys()
        .filter(|module| !live_map.contains_key(module.as_str()))
        .cloned()
        .collect();

    out
}

/// Write generated receipt files, but ONLY when something other than the
/// provenance stamp changed. Returns whether anything was written.
///
/// The stamp (commit sha + oam version) moves on EVERY run, so writing
/// unconditionally meant a pure VERIFICATION run rewrote four committed files
/// with six lines of metadata and no result change -- leaving a dirty tree for
/// a human to inspect and discard. `release-local.sh` grew restore_gate_artifacts
/// for exactly that, but it only covers the release path: an ad-hoc
/// `xtask conformance` still dirtied the repo, and a dirty file that means
/// nothing trains you to discard dirty files that mean something.
///
/// Now a dirty receipt means the RESULTS moved, which is worth looking at.
///
/// Compared and written as a GROUP so a markdown file and its JSON twin can
/// never disagree about which run produced them -- the JSON carries `host` and
/// `nodeVersion` as their own fields, so a same-results run on a different host
/// still rewrites both.
pub(crate) fn write_receipts(files: &[(PathBuf, String)]) -> Result<bool> {
    let changed = files
        .iter()
        .any(|(path, next)| match std::fs::read_to_string(path) {
            Ok(prev) => strip_stamp(&prev) != strip_stamp(next),
            Err(_) => true,
        });
    if !changed {
        return Ok(false);
    }
    for (path, contents) in files {
        std::fs::write(path, contents)?;
    }
    Ok(true)
}

/// Printed under a receipt's `Commit` stamp (CONFORMANCE.md and
/// CONFORMANCE-NODE.md). [`write_receipts`] leaves a receipt alone when only
/// the stamp would change, so the stamp names the tree whose run last CHANGED
/// the results -- which can be releases behind HEAD, and can be a `+wip` tree
/// nobody can check out. A reader otherwise takes it for the build the numbers
/// describe.
pub(crate) const STAMP_NOTE: &str = "The stamp above names the tree whose run last *changed* \
     these results, not the latest tree they were checked on: a run with identical results \
     leaves this file untouched, stamp included. A `+wip` suffix means that tree had \
     uncommitted changes.\n\n";

/// Drop the provenance lines -- the markdown header and the JSON twin's
/// `commit` / `oamVersion`. Everything else, results included, stays
/// significant.
fn strip_stamp(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let t = line.trim_start();
            !(t.starts_with("Commit `")
                || t.starts_with("\"commit\":")
                || t.starts_with("\"oamVersion\":"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A per-run scratch directory, removed (best effort) when this drops -- so
/// every return from the owning function cleans up, an early `?` included.
/// Only for directories the harness itself named under the temp dir; a
/// caller-supplied cache root is never wrapped in one.
pub(crate) struct ScratchDir(pub(crate) PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn repo_root() -> Result<PathBuf> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    Ok(manifest
        .parent()
        .context("xtask manifest has a parent")?
        .to_path_buf())
}

pub(crate) fn ensure_oam_built(repo: &Path, release: bool) -> Result<PathBuf> {
    let profile = if release { "release" } else { "debug" };
    // cargo honours CARGO_TARGET_DIR, so hard-coding `repo/target` looks in the
    // wrong place the moment it is set: the build lands elsewhere and we probe
    // a path holding either nothing or a stale binary from a previous layout.
    // Relative values resolve against the repo, matching cargo's own rule.
    let target_root = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) if !dir.is_empty() => {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() {
                dir
            } else {
                repo.join(dir)
            }
        }
        _ => repo.join("target"),
    };
    let exe = target_root
        .join(profile)
        .join(format!("oam{}", std::env::consts::EXE_SUFFIX));
    // ALWAYS build, never gate on the binary existing: cargo's own freshness
    // check makes this a ~1s no-op when current, and an existing-but-STALE
    // binary silently measures month-old code. Bit for real on 2026-08-04:
    // the mac measure leg preserved target/ across source syncs, xtask saw
    // target/debug/oam from July 22 and ran the whole node-suite against it
    // -- 140 phantom failures against today's corpus.
    println!("building oam ({profile})...");
    // The JSON messages go to stdout and are read below; the human-readable
    // progress and diagnostics still render on the inherited stderr.
    let mut args = vec![
        "build",
        "-p",
        "oam_cli",
        "--message-format=json-render-diagnostics",
    ];
    if release {
        args.push("--release");
    }
    let built = Command::new("cargo")
        .args(&args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .context("running cargo build -p oam_cli")?;
    if !built.status.success() {
        bail!("cargo build -p oam_cli failed");
    }
    // Take the path from cargo itself where it reports one. CARGO_TARGET_DIR
    // is only one of the things that move the artifact: CARGO_BUILD_TARGET, or
    // a `build.target` / `build.target-dir` in a cargo config, put it under a
    // directory the guess above does not name, and the guess then points at
    // nothing -- or at a stale binary an earlier layout left behind.
    let exe =
        oam_executable_from_cargo_messages(&String::from_utf8_lossy(&built.stdout)).unwrap_or(exe);
    // Every suite spawns this path once per test. If it is not there, each
    // spawn fails the same way and the run would be scored as if the tests
    // had failed, so stop here, before anything is measured or written.
    if !exe.is_file() {
        bail!(
            "cargo build -p oam_cli succeeded but {} is not a file; \
             the build wrote the binary somewhere this harness did not find",
            exe.display()
        );
    }
    Ok(exe)
}

/// The `oam` executable a `cargo build --message-format=json*` run reported:
/// the `executable` of the `compiler-artifact` message for the `oam` bin
/// target. `None` when no such message is present.
fn oam_executable_from_cargo_messages(stdout: &str) -> Option<PathBuf> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|msg| msg["reason"] == "compiler-artifact" && msg["target"]["name"] == "oam")
        .filter(|msg| {
            msg["target"]["kind"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|k| k == "bin"))
        })
        .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
        .next_back()
}

fn which_node() -> Option<String> {
    let probe = Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match probe {
        Ok(status) if status.success() => Some("node".to_string()),
        _ => None,
    }
}

pub(crate) fn capture_version(exe: &Path, args: &[&str]) -> String {
    Command::new(exe)
        .args(args)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

/// The commit these receipts were measured against.
///
/// Receipts are regenerated and committed in the SAME commit as the code they
/// describe, so at generation time HEAD is still the PARENT -- a reader
/// following `node_compat.js@<commit>:<line>` from an unqualified stamp lands
/// on the previous tree's line numbers. A dirty tree therefore gets a `+wip`
/// suffix, which says plainly that the numbers describe the tree ON TOP of
/// that commit rather than the commit itself.
pub(crate) fn git_short_commit(repo: &Path) -> String {
    let short = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(repo)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(short) = short else {
        // No git answer (a remote leg runs in a tarball with no `.git`, or
        // git is missing): fall back to the stamp `scripts/lib/src-sync.sh`
        // writes into the archive root, so the receipts still name the tree
        // they describe instead of saying "unknown".
        return commit_stamp_or_unknown(
            std::fs::read_to_string(repo.join(COMMIT_STAMP_FILE))
                .ok()
                .as_deref(),
        );
    };
    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(repo)
        .output()
        .ok()
        .is_some_and(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty());
    if dirty { format!("{short}+wip") } else { short }
}

/// The generated file `scripts/lib/src-sync.sh` injects into a synced tarball
/// root: one line, `<short-sha>` or `<short-sha>+wip` when the local tree was
/// dirty. Never a file in the working tree of a git checkout -- it exists only
/// inside the archive a remote builder unpacks.
pub(crate) const COMMIT_STAMP_FILE: &str = ".oam-build-commit";

/// Pure half of [`git_short_commit`]'s fallback: the stamp file's text
/// (trimmed) when it names a commit, else "unknown". An absent or blank file
/// says nothing, so it must not be published as a commit.
fn commit_stamp_or_unknown(file_text: Option<&str>) -> String {
    file_text
        .and_then(|t| {
            let trimmed = t.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .unwrap_or_else(|| "unknown".to_string())
}

pub(crate) struct Captured {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) code: i32,
    pub(crate) timed_out: bool,
    /// Whether an unfinished collection was caused only by a descendant-held
    /// pipe after the direct child exited by itself, rather than by the
    /// harness killing it at the deadline.
    pub(crate) pipe_held: bool,
}

/// How long the output readers get to reach end-of-file once the child has
/// been killed at its deadline. Normally they are there already; the wait
/// only runs out when something else still holds the pipe.
const READER_GRACE: Duration = Duration::from_secs(2);

/// One output pipe being drained on its own thread into a shared buffer.
///
/// Shared, not returned from the thread, because the thread only returns at
/// end-of-file and end-of-file needs EVERY holder of the pipe to close it. A
/// process the child started with inherited stdio is such a holder and
/// outlives `Child::kill`, which ends the direct child alone. Joining the
/// reader unconditionally therefore parked the harness on exactly the hang
/// the deadline exists to end.
struct PipeReader {
    bytes: std::sync::Arc<Mutex<Vec<u8>>>,
    thread: std::thread::JoinHandle<()>,
}

impl PipeReader {
    fn spawn(mut pipe: impl std::io::Read + Send + 'static) -> Self {
        let bytes = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&bytes);
        let thread = std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => match sink.lock() {
                        Ok(mut all) => all.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Self { bytes, thread }
    }

    /// Wait until `until` for end-of-file. `None` when the pipe is still
    /// open then; the reader is left behind and ends with the last holder.
    fn finish(self, until: Instant) -> Option<String> {
        while !self.thread.is_finished() {
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = self.thread.join();
        let bytes = self
            .bytes
            .lock()
            .map(|mut all| std::mem::take(&mut *all))
            .unwrap_or_default();
        // What `read_to_string` gave: the whole text, or nothing at all when
        // it is not UTF-8.
        Some(String::from_utf8(bytes).unwrap_or_default())
    }

    /// What has arrived so far, for a pipe that never reached end-of-file.
    fn so_far(bytes: &Mutex<Vec<u8>>) -> String {
        bytes
            .lock()
            .map(|all| String::from_utf8_lossy(&all).into_owned())
            .unwrap_or_default()
    }
}

/// Spawn with piped output and a hard deadline (the oam_mcp try_wait
/// pattern): a hung case must fail the suite, not the harness.
///
/// The deadline covers the output too. A child that leaves a process behind
/// holding its stdout or stderr never delivers end-of-file, so once the
/// deadline (plus `READER_GRACE` after a kill) has passed the run is reported
/// as timed out with whatever had been written by then. Only the direct
/// child is killed; a process it left behind is not.
pub(crate) fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Captured> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning {cmd:?}"))?;

    let stdout_reader = PipeReader::spawn(child.stdout.take().context("stdout piped")?);
    let stderr_reader = PipeReader::spawn(child.stderr.take().context("stderr piped")?);

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(-1);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break -2; // timeout sentinel
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // A child that exited by itself gets only the reader grace period to
    // drain its output.  A descendant that inherited the pipe keeps it open;
    // if EOF does not arrive within READER_GRACE we flag pipe_held so the
    // harness can tell a self-exited watchdog from a harness kill.
    let until = Instant::now() + READER_GRACE;
    let (stdout_bytes, stderr_bytes) = (
        std::sync::Arc::clone(&stdout_reader.bytes),
        std::sync::Arc::clone(&stderr_reader.bytes),
    );
    let stdout = stdout_reader.finish(until);
    let stderr = stderr_reader.finish(until);
    if stdout.is_none() || stderr.is_none() {
        // A pipe outlived the deadline: the run did not finish in time,
        // whatever the direct child's exit status said. Keep that status:
        // a watchdog that already exited 9 is not a killed child, and the
        // distinction is what makes the eventual report self-explaining.
        return Ok(Captured {
            stdout: stdout.unwrap_or_else(|| PipeReader::so_far(&stdout_bytes)),
            stderr: stderr.unwrap_or_else(|| PipeReader::so_far(&stderr_bytes)),
            code,
            timed_out: true,
            pipe_held: !timed_out,
        });
    }
    Ok(Captured {
        stdout: stdout.unwrap_or_default(),
        stderr: stderr.unwrap_or_default(),
        code,
        timed_out,
        pipe_held: false,
    })
}

pub(crate) fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").trim_end().to_string()
}

/// True when a case's run ended on its own watchdog: the cases that arm
/// one print `WATCHDOG` (or `WATCHDOG <section>`) and exit, so it is the
/// last line of their stdout.
fn fired_watchdog(stdout: &str) -> bool {
    normalize(stdout)
        .lines()
        .next_back()
        .is_some_and(|last| last == "WATCHDOG" || last.starts_with("WATCHDOG "))
}

/// Which side(s) of a differential pair ended on the case's own watchdog.
fn watchdog_sides(oam: &Captured, node: &Captured) -> Option<&'static str> {
    match (fired_watchdog(&oam.stdout), fired_watchdog(&node.stdout)) {
        (true, true) => Some("both"),
        (true, false) => Some("oam"),
        (false, true) => Some("node"),
        (false, false) => None,
    }
}

/// Last non-empty lines of one captured stream. A timeout's final output is
/// the evidence the leg otherwise loses when its remote scorecard is gone.
const OUTPUT_TAIL_LINES: usize = 8;

fn output_tail(text: &str) -> String {
    let normalized = normalize(text);
    let mut lines: Vec<&str> = normalized.lines().collect();
    let omitted = lines.len().saturating_sub(OUTPUT_TAIL_LINES);
    if omitted > 0 {
        lines.drain(..omitted);
        lines.insert(0, "... output truncated ...");
    }
    lines.join(" | ")
}

fn capture_tail(out: &Captured) -> Value {
    json!({
        "code": out.code,
        "timedOut": out.timed_out,
        "pipeHeld": out.pipe_held,
        "watchdog": fired_watchdog(&out.stdout),
        "stdoutTail": output_tail(&out.stdout),
        "stderrTail": output_tail(&out.stderr),
    })
}

/// A self-exited watchdog whose descendant kept a pipe open is a case cut,
/// not a side that hit the harness's deadline.  Only applies when the child
/// exited on its own (code != -2); a harness kill with code -2 is always a
/// timeout regardless of pipe state or watchdog output.
fn pipe_held_watchdog(out: &Captured) -> bool {
    out.code != -2 && out.pipe_held && fired_watchdog(&out.stdout)
}

fn harness_timed_out(out: &Captured) -> bool {
    out.timed_out && !pipe_held_watchdog(out)
}

fn timed_out_sides(oam: &Captured, node: &Captured) -> &'static str {
    match (harness_timed_out(oam), harness_timed_out(node)) {
        (true, true) => "both",
        (true, false) => "oam",
        (false, true) => "node",
        (false, false) => "neither",
    }
}

/// A watchdog on either side belongs in the usual watchdog verdict when only
/// its descendant's pipe delayed collection: one side is a divergence, two
/// agreeing sides are a watchdog cut.
fn differential_timed_out(oam: &Captured, node: &Captured) -> bool {
    harness_timed_out(oam) || harness_timed_out(node)
}

fn pipe_held_sides(oam: &Captured, node: &Captured) -> Option<&'static str> {
    match (oam.pipe_held, node.pipe_held) {
        (true, true) => Some("both"),
        (true, false) => Some("oam"),
        (false, true) => Some("node"),
        (false, false) => None,
    }
}

fn pipe_held_note(oam: &Captured, node: &Captured) -> String {
    pipe_held_sides(oam, node)
        .map(|sides| format!("; {sides} output pipe(s) held by a descendant"))
        .unwrap_or_default()
}

/// Timeout rows retain both sides, including the side that finished. The
/// per-side flags separate a self-exited watchdog with a held pipe from a
/// child the harness killed at its ceiling, even when both printed WATCHDOG.
fn timeout_row(name: &str, oam: &Captured, node: &Captured) -> Value {
    json!({
        "case": name,
        "status": "timeout",
        "sides": timed_out_sides(oam, node),
        "pipeHeld": pipe_held_sides(oam, node),
        "exit": { "oam": oam.code, "node": node.code },
        "oam": capture_tail(oam),
        "node": capture_tail(node),
    })
}

fn timeout_block(row: &Value, fired: Option<&str>) -> String {
    let mut block = format!(
        "  TIMEOUT {} (sides: {}; exit: oam={} node={})\n",
        row["case"].as_str().unwrap_or("<unknown>"),
        row["sides"].as_str().unwrap_or("unknown"),
        row["exit"]["oam"],
        row["exit"]["node"]
    );
    if let Some(sides) = row["pipeHeld"].as_str() {
        block.push_str(&format!("    descendant held output pipe(s): {sides}\n"));
    }
    if let Some(side) = fired {
        block.push_str(&format!(
            "    watchdog: {side} printed its final watchdog line\n"
        ));
    }
    for side in ["oam", "node"] {
        for stream in ["stdoutTail", "stderrTail"] {
            if let Some(tail) = row[side][stream].as_str().filter(|tail| !tail.is_empty()) {
                block.push_str(&format!("    {side} {stream}: {tail}\n"));
            }
        }
    }
    block
}

/// A pipe-held watchdog is still a watchdog, not a harness timeout. The old
/// timeout-first branch hid its exit code and final line behind `TIMEOUT`.
fn watchdog_row(name: &str, oam: &Captured, node: &Captured) -> Value {
    json!({
        "case": name,
        "status": "watchdog",
        "sides": "both",
        "pipeHeld": pipe_held_sides(oam, node),
        "exit": { "oam": oam.code, "node": node.code },
    })
}

#[derive(Debug, PartialEq)]
enum Verdict {
    /// Byte-identical stdout and the same exit code, and both ran to the end.
    Pass,
    /// Both runtimes cut the case short with its own watchdog, agreeing on
    /// everything both of them printed before the cut and on the exit code.
    /// How far each got is decided by the host's clock, so the case is
    /// neither a pass (the rest was never run) nor a divergence (whichever
    /// side got further is not a behaviour).
    Watchdog,
    Fail,
}

/// The node-differential verdict for one case (#211). A watchdog on only
/// one side stays a failure: Node finished and oam did not (or the other
/// way round), which is a real difference. When both sides were cut short,
/// what both of them did print is still compared: a different exit code,
/// or a line that differs before the shorter run's cut, is a failure.
fn verdict(oam: &Captured, node: &Captured) -> Verdict {
    if watchdog_sides(oam, node) == Some("both") {
        if oam.code == node.code && cut_runs_agree(&oam.stdout, &node.stdout) {
            Verdict::Watchdog
        } else {
            Verdict::Fail
        }
    } else if normalize(&oam.stdout) == normalize(&node.stdout) && oam.code == node.code {
        Verdict::Pass
    } else {
        Verdict::Fail
    }
}

/// For two runs that both ended on their watchdog line: whether the lines
/// before it agree as far as the shorter run goes. Each side's trailing
/// `WATCHDOG` line is dropped, and the shorter run's lines are compared with
/// as many leading lines of the longer one.
fn cut_runs_agree(oam: &str, node: &str) -> bool {
    let (oam, node) = (normalize(oam), normalize(node));
    let before_cut = |text: &str| {
        let mut lines: Vec<&str> = text.lines().collect();
        lines.pop();
        lines.into_iter().map(str::to_string).collect::<Vec<_>>()
    };
    let (oam, node) = (before_cut(&oam), before_cut(&node));
    let common = oam.len().min(node.len());
    oam[..common] == node[..common]
}

fn first_difference(a: &str, b: &str) -> Value {
    for (index, (left, right)) in a.lines().zip(b.lines()).enumerate() {
        if left != right {
            return json!({ "line": index + 1, "oam": left, "node": right });
        }
    }
    let (al, bl) = (a.lines().count(), b.lines().count());
    if al != bl {
        return json!({ "line": al.min(bl) + 1, "oam": format!("<{al} lines>"), "node": format!("<{bl} lines>") });
    }
    json!(null)
}

/// The one-print FAIL block for a divergent differential pair: the header,
/// then only the segments that apply -- a watchdog cut, differing exit
/// codes, the first differing line (oam vs node), and oam's stderr head.
/// Every line is newline-terminated so the block ends on exactly one.
/// Assembled as one String so the caller can `print!` it once; with several
/// workers printing at once, separate println!s interleave and only the
/// header line would carry the case name.
fn fail_block(
    name: &str,
    fired: Option<&str>,
    oam: &Captured,
    node: &Captured,
    detail: &Value,
) -> String {
    let mut block = format!("  FAIL {name}\n");
    if let Some(side) = fired {
        block.push_str(&format!(
            "    watchdog: {side} cut the case short with its own\n"
        ));
    }
    if oam.code != node.code {
        block.push_str(&format!("    exit: oam={} node={}\n", oam.code, node.code));
    }
    if let Some(line) = detail.get("line").and_then(Value::as_u64) {
        let oam_line = detail.get("oam").and_then(Value::as_str).unwrap_or("");
        let node_line = detail.get("node").and_then(Value::as_str).unwrap_or("");
        block.push_str(&format!("    first diff at line {line}:\n"));
        block.push_str(&format!("      oam:  {oam_line}\n"));
        block.push_str(&format!("      node: {node_line}\n"));
    }
    let stderr_head = oam.stderr.lines().take(3).collect::<Vec<_>>().join(" | ");
    if !stderr_head.is_empty() {
        block.push_str(&format!("    oam stderr: {stderr_head}\n"));
    }
    block
}

/// A worker between cases, per the per-worker in-flight cell.
const SENTINEL: usize = usize::MAX;

/// How many differential pairs run at once: `OAM_CONFORMANCE_JOBS` when it is
/// a sane count, else half the cores clamped to 2-8.
fn worker_count() -> usize {
    worker_count_from(
        std::env::var("OAM_CONFORMANCE_JOBS").ok().as_deref(),
        std::thread::available_parallelism().ok().map(|n| n.get()),
    )
}

/// The pure core of [`worker_count`]: the env value (when set) and the core
/// count (when knowable) are inputs, so every branch is table-testable.
fn worker_count_from(jobs: Option<&str>, cores: Option<usize>) -> usize {
    jobs.and_then(|v| v.parse::<usize>().ok())
        .filter(|v| (1..=16).contains(v))
        .unwrap_or_else(|| cores.map_or(4, |n| (n / 2).clamp(2, 8)))
}

/// Run `run_case` over the case slots on `workers` threads, filing each
/// outcome into its slot. Returns the panic reports that could NOT be tied
/// to a case (a worker that unwound between cases); a panic WHILE a case is
/// in flight is recorded in that case's slot as a Harness outcome instead,
/// so the caller's bail names the case.
fn run_pool(
    cases: &[PathBuf],
    workers: usize,
    run_case: &(impl Fn(usize) -> Result<()> + Sync),
    slots: &[Mutex<Option<Outcome>>],
) -> Vec<String> {
    let mut stray = Vec::new();
    // Declared OUTSIDE the scope: a spawned worker's closure must satisfy
    // `F: 'scope`, so it may only borrow locals that outlive the whole
    // scope() call -- body locals drop before it and are rejected.
    let in_flight: Vec<AtomicUsize> = (0..workers).map(|_| AtomicUsize::new(SENTINEL)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for cell in &in_flight {
            let next = &next;
            handles.push(scope.spawn(move || {
                loop {
                    let slot = next.fetch_add(1, Ordering::Relaxed);
                    cell.store(slot, Ordering::Relaxed);
                    if slot >= cases.len() {
                        return;
                    }
                    if let Err(e) = run_case(slot) {
                        // A worker stops pulling on a harness error; the run
                        // fails below, after the pool drains.
                        *slots[slot].lock().unwrap() = Some(Outcome::Harness(format!("{e:#}")));
                        cell.store(SENTINEL, Ordering::Relaxed);
                        return;
                    }
                    cell.store(SENTINEL, Ordering::Relaxed);
                }
            }));
        }
        for (worker, handle) in handles.into_iter().enumerate() {
            if let Err(panic) = handle.join() {
                let text = panic
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "non-text panic payload".to_string());
                let slot = in_flight[worker].load(Ordering::Relaxed);
                if slot < cases.len() {
                    let name = cases[slot]
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let mut recorded = slots[slot].lock().unwrap();
                    if recorded.is_none() {
                        *recorded = Some(Outcome::Harness(format!(
                            "worker {worker} panicked running {name}: {text}"
                        )));
                    }
                } else {
                    // Panicked between cases: nothing to blame but the
                    // worker itself.
                    stray.push(format!("worker {worker} panicked between cases: {text}"));
                }
            }
        }
    });
    stray
}

/// The error text `reassemble` files for a case no worker ever pulled. The
/// caller's bail counts these rather than listing them: when every worker
/// stops on the same spawn failure, hundreds of cases are left this way and
/// the one real error must not be buried under them.
const NOT_RUN: &str = "not run (a worker stopped on an earlier harness error)";

/// Fan the filled slots back into the scorecard's shapes, in sorted case
/// order whatever order the workers finished in. An EMPTY slot means NO
/// worker ever pulled the case: a worker stops pulling on a harness error,
/// and `run_pool` has already filed a panic WHILE a case was in flight into
/// that case's slot, so what is still empty here was never reached. The row
/// is a harness error naming the case (status `harness-error`, the same shape
/// as a real harness error, so the JSON consumers see one kind), and the
/// caller fails the run on those before any receipt is written.
fn reassemble(
    slots: &[Mutex<Option<Outcome>>],
    cases: &[PathBuf],
) -> (Vec<Value>, usize, Vec<String>) {
    let mut rows = Vec::new();
    let mut pass = 0usize;
    let mut watchdog = Vec::new();
    for (slot, result) in slots.iter().enumerate() {
        let name = cases[slot]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match result.lock().unwrap().take() {
            Some(Outcome::Pass) => {
                pass += 1;
                rows.push(json!({ "case": name, "status": "pass" }));
            }
            Some(Outcome::Watchdog(row)) => {
                rows.push(row);
                watchdog.push(name);
            }
            Some(Outcome::Timeout(row)) => rows.push(row),
            Some(Outcome::Fail(detail)) => rows.push(detail),
            Some(Outcome::Harness(error)) => rows.push(json!({
                "case": name,
                "status": "harness-error",
                "error": error,
            })),
            None => rows.push(json!({
                "case": name,
                "status": "harness-error",
                "error": format!("{name}: {NOT_RUN}"),
            })),
        }
    }
    (rows, pass, watchdog)
}

/// The bail text for a run with harness trouble, or None when there was
/// none: the stray panics and the real harness-error rows first, each in
/// full, then the never-pulled cases as ONE count -- they are a consequence
/// of the real error, not more of it.
fn harness_problems(stray: Vec<String>, rows: &[Value]) -> Option<String> {
    let mut problems = stray;
    let mut not_run = 0usize;
    for row in rows {
        if row["status"] != "harness-error" {
            continue;
        }
        let error = row["error"].as_str().unwrap_or("harness error");
        if error.ends_with(NOT_RUN) {
            not_run += 1;
        } else {
            problems.push(error.to_string());
        }
    }
    if not_run > 0 {
        problems.push(format!("{not_run} case(s) not run"));
    }
    (!problems.is_empty()).then(|| problems.join("; "))
}

/// The node-differential gate's bail text: how many cases did not match
/// Node, split by row status. Only a `fail` row is a divergence; a `timeout`
/// was cut by the harness's clock, and a `skipped` row (node absent, under
/// OAM_ALLOW_NODE_MISMATCH=1) was never compared at all. Folding them into
/// one "diverge" count misreported both. Statuses are listed in name order.
fn differential_shortfall(rows: &[Value], pass: usize, total: usize) -> String {
    let mut by_status: BTreeMap<&str, usize> = BTreeMap::new();
    for row in rows {
        let status = row["status"].as_str().unwrap_or("?");
        if status != "pass" && status != "watchdog" {
            *by_status.entry(status).or_default() += 1;
        }
    }
    let unmatched: usize = by_status.values().sum();
    let split = by_status
        .iter()
        .map(|(status, n)| format!("{n} {status}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("node-differential: {pass}/{total} -- {unmatched} case(s) did not match Node ({split})")
}

/// One `FOLLOW-UP node-differential: <case> (<status>)` line per case that
/// did not match Node, in case order. The prefix is what the release
/// orchestrators grep for, so it is fixed text.
fn differential_follow_ups(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| {
            let status = row["status"].as_str().unwrap_or("?");
            (status != "pass" && status != "watchdog").then(|| {
                format!(
                    "FOLLOW-UP node-differential: {} ({status})",
                    row["case"].as_str().unwrap_or("?")
                )
            })
        })
        .collect()
}

/// The phrase case 384's header carries: it fires its watchdog on purpose,
/// on both runtimes, so the scorecard has a `watchdog` row that is a receipt
/// of the scoring rather than a slow host's accident.
const DELIBERATE_WATCHDOG_MARKER: &str = "fires it ON PURPOSE";

/// Whether a case cuts itself short BY DESIGN, per the marker phrase in its
/// source. Such a case is scored `watchdog` like any other, but it is not a
/// slow host, so the end-of-run warning leaves it out. An unreadable case
/// is not deliberate: the warning is the safe side.
fn is_deliberate_watchdog(case: &Path) -> bool {
    std::fs::read_to_string(case).is_ok_and(|src| src.contains(DELIBERATE_WATCHDOG_MARKER))
}

fn join_names(names: &[&String]) -> String {
    names
        .iter()
        .map(|n| n.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    /// A file path in its own per-pid directory under the temp dir. The
    /// returned guard removes that directory when the test ends, so a test
    /// run leaves no oam-receipt-* directories behind.
    fn tmp(name: &str) -> (ScratchDir, PathBuf) {
        let dir = std::env::temp_dir().join(format!("oam-receipt-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let file = dir.join(name);
        (ScratchDir(dir), file)
    }

    #[test]
    fn a_stamp_only_change_does_not_rewrite() {
        // The whole point: a verification run that found no drift must leave
        // the working tree untouched, so a dirty receipt always means the
        // RESULTS moved.
        let (_md_dir, md) = tmp("CONFORMANCE.md");
        let (_json_dir, json) = tmp("scorecard.json");
        std::fs::write(
            &md,
            "Commit `aaaaaaa` | oam 0.9.0 | host x\n\n**79 / 79 cases.**\n",
        )
        .unwrap();
        std::fs::write(
            &json,
            "{\n  \"commit\": \"aaaaaaa\",\n  \"oamVersion\": \"oam 0.9.0\",\n  \"pass\": 79\n}",
        )
        .unwrap();

        let wrote = write_receipts(&[
            (md.clone(), "Commit `bbbbbbb` | oam 0.9.1 | host x\n\n**79 / 79 cases.**\n".into()),
            (json.clone(), "{\n  \"commit\": \"bbbbbbb\",\n  \"oamVersion\": \"oam 0.9.1\",\n  \"pass\": 79\n}".into()),
        ])
        .unwrap();

        assert!(!wrote, "stamp-only drift must not rewrite");
        assert!(std::fs::read_to_string(&md).unwrap().contains("aaaaaaa"));
    }

    #[test]
    fn a_result_change_rewrites_both_twins() {
        // And when a result DOES move, the markdown and its JSON twin are
        // written together -- they must never disagree about which run
        // produced them, even though only one of them changed.
        let (_md_dir, md) = tmp("CONFORMANCE2.md");
        let (_json_dir, json) = tmp("scorecard2.json");
        std::fs::write(&md, "Commit `aaaaaaa` | oam 0.9.0\n\n**79 / 79 cases.**\n").unwrap();
        std::fs::write(&json, "{\n  \"commit\": \"aaaaaaa\",\n  \"pass\": 79\n}").unwrap();

        let wrote = write_receipts(&[
            (
                md.clone(),
                "Commit `bbbbbbb` | oam 0.9.0\n\n**78 / 79 cases.**\n".into(),
            ),
            (
                json.clone(),
                "{\n  \"commit\": \"bbbbbbb\",\n  \"pass\": 78\n}".into(),
            ),
        ])
        .unwrap();

        assert!(wrote, "a result change must rewrite");
        assert!(std::fs::read_to_string(&md).unwrap().contains("78 / 79"));
        // The twin had no non-stamp change of its own in the md-only case, but
        // both are rewritten so the stamps stay in step.
        assert!(std::fs::read_to_string(&json).unwrap().contains("bbbbbbb"));
    }

    #[test]
    fn a_missing_receipt_is_written() {
        let (_md_dir, md) = tmp("CONFORMANCE3.md");
        let _ = std::fs::remove_file(&md);
        assert!(write_receipts(&[(md.clone(), "Commit `x`\n\nbody\n".into())]).unwrap());
        assert!(md.exists());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `.oam-build-commit` fallback: a stamp names the commit, and an
    /// absent or blank one says "unknown" rather than an empty stamp.
    #[test]
    fn a_build_commit_stamp_names_the_commit_or_falls_back_to_unknown() {
        // The file src-sync.sh injects is one line with a trailing newline.
        assert_eq!(commit_stamp_or_unknown(Some("089e2fe3\n")), "089e2fe3");
        assert_eq!(
            commit_stamp_or_unknown(Some("  089e2fe3+wip\r\n")),
            "089e2fe3+wip"
        );
        assert_eq!(commit_stamp_or_unknown(Some("089e2fe3")), "089e2fe3");
        // Blank / missing -> no claim about a commit.
        assert_eq!(commit_stamp_or_unknown(Some("")), "unknown");
        assert_eq!(commit_stamp_or_unknown(Some(" \n\t")), "unknown");
        assert_eq!(commit_stamp_or_unknown(None), "unknown");
    }

    /// The fallback is only consulted when git yields nothing; when git
    /// answers, a stray stamp file must not override it. Runs the real git in
    /// the repo root (a git checkout in this test environment).
    #[test]
    fn git_answer_wins_over_a_stray_commit_stamp() {
        let repo = repo_root().unwrap();
        let from_git = git_short_commit(&repo);
        if from_git == "unknown" {
            return; // not a git checkout here; nothing to compare against
        }
        // Writing a file into the repo root makes the tree dirty, so the
        // second call can legitimately gain a `+wip` suffix. What must not
        // change is the commit: the stray stamp's "deadbee" must never win.
        let strip_wip = |s: &str| s.strip_suffix("+wip").unwrap_or(s).to_string();
        // A stamp file at the repo root must not win when git answered.
        let stamp = repo.join(COMMIT_STAMP_FILE);
        let existed = stamp.is_file();
        if !existed {
            let _ = std::fs::write(&stamp, "deadbee\n");
        }
        let with_stamp = git_short_commit(&repo);
        if !existed {
            let _ = std::fs::remove_file(&stamp);
        }
        assert_eq!(
            strip_wip(&with_stamp),
            strip_wip(&from_git),
            "a stray .oam-build-commit must not override git's answer"
        );
        assert!(
            !with_stamp.contains("deadbee"),
            "the stamp file's content leaked into the commit: {with_stamp}"
        );
    }

    /// The longest watchdog delay a case source arms, in ms.
    ///
    /// The shape every case uses is `setTimeout(() => { ... }, N)` around a
    /// WATCHDOG line, so the delay is the first `}, N)` after a mention. A
    /// mention can be prose (a header comment naming the marker) with no
    /// timer after it before the next one, so every mention is tried and the
    /// largest delay found wins. `None` when no mention yields a literal.
    fn watchdog_delay_ms(src: &str) -> Option<u64> {
        src.split("WATCHDOG")
            .skip(1)
            .filter_map(|after| {
                let (_, rest) = after.split_once("}, ")?;
                rest.split(')')
                    .next()?
                    .trim()
                    .replace('_', "")
                    .parse::<u64>()
                    .ok()
            })
            .max()
    }

    #[test]
    fn the_watchdog_delay_parser_reads_the_shapes_cases_use() {
        let armed = "setTimeout(() => {\n  console.log(\"WATCHDOG\");\n  process.exit(9);\n}, 60000).unref();";
        assert_eq!(watchdog_delay_ms(armed), Some(60000));
        assert_eq!(
            watchdog_delay_ms(&armed.replace("60000", "60_000")),
            Some(60000)
        );
        // A prose mention first: the armed one after it still counts.
        assert_eq!(
            watchdog_delay_ms(&format!("// prints `WATCHDOG` on a hang\n{armed}")),
            Some(60000)
        );
        // Two watchdogs: the longer is the one the ceiling must clear.
        assert_eq!(
            watchdog_delay_ms(&format!("{armed}\n{}", armed.replace("60000", "120000"))),
            Some(120000)
        );
        // A named delay cannot be read, and must not read as "no watchdog".
        assert_eq!(
            watchdog_delay_ms(&armed.replace("60000", "WATCHDOG_MS")),
            None
        );
        assert_eq!(watchdog_delay_ms("console.log('no marker');"), None);
    }

    /// How far below `CASE_CEILING` every case watchdog must sit. The
    /// watchdog's clock starts after process startup and module load, the
    /// ceiling's at spawn, so a watchdog just under the ceiling still loses
    /// the race on a slow or loaded host. 30 s is the margin the 150 s
    /// ceiling holds over the longest case watchdog today (154's 120 s).
    const WATCHDOG_HEADROOM: Duration = Duration::from_secs(30);

    /// Every case that arms its own watchdog must be able to fire it before
    /// `CASE_CEILING` kills it, or the harness records `TIMEOUT` and the case
    /// is scored on the clock instead of on what the two runtimes printed.
    /// Cases 121 and 122 reached exactly that on macOS with a 60 s watchdog
    /// under a 60 s ceiling. Strictly below is not enough, so the check keeps
    /// `WATCHDOG_HEADROOM` between the two.
    #[test]
    fn a_case_watchdog_fires_before_the_harness_gives_up() {
        let dir = repo_root()
            .expect("repo root")
            .join("conformance")
            .join("cases");
        let mut seen = 0usize;
        let mut worst: Option<(String, u64)> = None;
        let mut unparsed: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("read cases").flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("mjs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).expect("read case");
            if !src.contains("WATCHDOG") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            // A case that mentions WATCHDOG and yields no delay is a case
            // this test cannot vouch for, so it fails rather than dropping
            // out: skipping it would let the next 150 s watchdog through.
            let Some(ms) = watchdog_delay_ms(&src) else {
                unparsed.push(name);
                continue;
            };
            seen += 1;
            if worst.as_ref().is_none_or(|(_, w)| ms > *w) {
                worst = Some((name, ms));
            }
        }
        unparsed.sort();
        assert!(
            unparsed.is_empty(),
            "these cases mention WATCHDOG but arm it in a shape this test cannot read \
             (it wants a literal delay: `}}, 60000)` after the WATCHDOG line), so their \
             margin under CASE_CEILING is unchecked: {unparsed:?}"
        );
        assert!(seen > 0, "no case watchdogs found in {}", dir.display());
        let (name, ms) = worst.expect("a watchdog");
        assert!(
            Duration::from_millis(ms) + WATCHDOG_HEADROOM <= CASE_CEILING,
            "{name} arms a {ms} ms watchdog, but the harness gives up at {} ms -- less \
             than {} ms of headroom, so on a loaded host the ceiling can fire before the \
             case prints its own verdict",
            CASE_CEILING.as_millis(),
            WATCHDOG_HEADROOM.as_millis()
        );
    }

    #[test]
    fn the_differential_bail_splits_what_did_not_match_by_status() {
        // A timeout or a node-absent skip is not a divergence, and the bail
        // text must not call it one.
        let rows = vec![
            json!({ "case": "a.mjs", "status": "pass" }),
            json!({ "case": "b.mjs", "status": "watchdog", "sides": "both" }),
            json!({ "case": "c.mjs", "status": "fail" }),
            json!({ "case": "d.mjs", "status": "timeout" }),
            json!({ "case": "e.mjs", "status": "fail" }),
        ];
        assert_eq!(
            differential_shortfall(&rows, 1, 5),
            "node-differential: 1/5 -- 3 case(s) did not match Node (2 fail, 1 timeout)"
        );
        let skipped: Vec<Value> = (0..3)
            .map(|i| json!({ "case": format!("{i}.mjs"), "status": "skipped", "reason": "node absent" }))
            .collect();
        assert_eq!(
            differential_shortfall(&skipped, 0, 3),
            "node-differential: 0/3 -- 3 case(s) did not match Node (3 skipped)"
        );
    }

    #[test]
    fn the_advisory_differential_names_each_unmatched_case_once() {
        // The release orchestrators grep this exact prefix; pass and watchdog
        // rows are not follow-ups.
        let rows = vec![
            json!({ "case": "a.mjs", "status": "pass" }),
            json!({ "case": "b.mjs", "status": "watchdog", "sides": "both" }),
            json!({ "case": "c.mjs", "status": "fail" }),
            json!({ "case": "d.mjs", "status": "timeout" }),
        ];
        assert_eq!(
            differential_follow_ups(&rows),
            [
                "FOLLOW-UP node-differential: c.mjs (fail)",
                "FOLLOW-UP node-differential: d.mjs (timeout)"
            ]
        );
    }

    /// A command whose direct child starts another process on the same
    /// stdout/stderr and then waits on it: the shell is the child the
    /// harness kills, the sleeper keeps the pipes open afterwards.
    fn shell_with_a_lingering_descendant() -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo started; sleep 20 & wait"]);
        cmd
    }

    #[test]
    fn a_timed_out_run_returns_even_when_a_descendant_holds_the_pipes() {
        let started = Instant::now();
        let out = run_with_timeout(
            &mut shell_with_a_lingering_descendant(),
            Duration::from_millis(1500),
        )
        .expect("the shell spawns");
        let took = started.elapsed();
        assert!(out.timed_out, "the run outlived its deadline");
        assert!(!out.pipe_held, "the harness killed the direct child");
        assert_eq!(out.code, -2);
        // The descendant holds the pipes for ~20 s. Returning well inside
        // that is the property: deadline + READER_GRACE, with slack for a
        // loaded host.
        assert!(
            took < Duration::from_secs(12),
            "run_with_timeout took {took:?}; it waited on the pipes instead of the deadline"
        );
        // What was written before the deadline is still reported.
        assert!(out.stdout.contains("started"), "stdout: {:?}", out.stdout);
    }

    /// A watchdog that exits while leaving another process on its output
    /// pipes. The descendant ends on its own after the harness's full reader
    /// window, independent of the watchdog parent's exit.
    ///
    /// Both arms use the same POSIX-style shell because on Windows a cmd
    /// descendant does not keep the harness's pipe open once the direct
    /// child is gone: neither cmd's `start /B` nor a node grandchild with
    /// 'inherit' stdio held the pipe past the parent's exit when probed
    /// (end-of-file arrived with the parent), while an MSYS sh background
    /// child does hold it -- Git for Windows ships sh with the tools xtask
    /// and the release gate already require.
    fn watchdog_with_a_held_pipe() -> Command {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            // Detach the cleaner's stdio so it does not itself hold the
            // harness's pipes. Its 5 s delay exceeds READER_GRACE even when
            // the direct child exits immediately; the 20 s sleeper cannot
            // finish early enough to change the assertion.
            "sleep 20 & child=$!; \
             (sleep 5; kill \"$child\" 2>/dev/null) </dev/null >/dev/null 2>&1 & \
             echo WATCHDOG; exit 9",
        ]);
        cmd
    }

    #[test]
    fn a_watchdog_exit_with_a_held_pipe_keeps_its_code_and_output() {
        let out = run_with_timeout(&mut watchdog_with_a_held_pipe(), Duration::from_secs(10))
            .expect("the watchdog shell spawns");
        assert!(out.timed_out, "a held pipe still bounds the collection");
        assert!(out.pipe_held);
        assert_eq!(out.code, 9, "the watchdog was not killed by the harness");
        assert!(fired_watchdog(&out.stdout), "stdout: {:?}", out.stdout);
        assert!(!differential_timed_out(&out, &out));
        assert_eq!(watchdog_sides(&out, &out), Some("both"));
        assert_eq!(verdict(&out, &out), Verdict::Watchdog);
        assert!(pipe_held_note(&out, &out).contains("both"));
    }

    #[test]
    fn a_self_exit_with_a_held_pipe_keeps_its_code_and_partial_output() {
        // One fixture for every host: the cmd `start /B` variant never held
        // the harness's pipes on Windows (probe: end-of-file arrived with the
        // direct child), while an MSYS sh background child does. See
        // watchdog_with_a_held_pipe.
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "sleep 20 & child=$!; \
             (sleep 5; kill \"$child\" 2>/dev/null) </dev/null >/dev/null 2>&1 & \
             echo partial; exit 7",
        ]);
        let out = run_with_timeout(&mut cmd, Duration::from_secs(10)).expect("the shell spawns");
        assert!(out.timed_out);
        assert!(out.pipe_held);
        assert_eq!(out.code, 7);
        assert_eq!(normalize(&out.stdout), "partial");
        assert!(!fired_watchdog(&out.stdout));
        assert!(differential_timed_out(&out, &captured("", 0)));
    }

    #[test]
    fn a_descendant_holding_only_stderr_preserves_partial_stderr() {
        // Same sh-only fixture rationale as watchdog_with_a_held_pipe: the
        // cmd `start /B` variant did not hold the harness's stderr on
        // Windows (probe: end-of-file arrived with the direct child).
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "sleep 20 >/dev/null & child=$!; \
             (sleep 5; kill \"$child\" 2>/dev/null) </dev/null >/dev/null 2>&1 & \
             echo server failed >&2; exit 7",
        ]);
        let out = run_with_timeout(&mut cmd, Duration::from_secs(10)).expect("the shell spawns");
        assert!(out.timed_out);
        assert!(out.pipe_held);
        assert_eq!(out.code, 7);
        assert!(out.stdout.is_empty(), "stdout was redirected to null");
        assert_eq!(normalize(&out.stderr), "server failed");
    }

    #[test]
    fn goaway_cases_kill_their_server_when_the_watchdog_fires() {
        for name in [
            "352-http2-connect-goaway.mjs",
            "353-http2-connect-goaway-held-open.mjs",
        ] {
            let case = repo_root()
                .expect("repo root")
                .join("conformance/cases")
                .join(name);
            // Instrument the real startServer child, then stall the first
            // request so the watchdog runs with that child still registered.
            // The probe line reports each kill's synchronous return value as
            // it happens: a probe fired from a ChildProcess 'exit' event can
            // never print, because the case's watchdog calls process.exit(9)
            // right after the kills and the event loop never turns again
            // (probed: the exit-event line never appeared on any run). A
            // final WATCHDOG ends stdout so the case still reads as a
            // watchdog cut to fired_watchdog's last-line check, and keeps
            // the buffered probe line alive past process.exit on a Windows
            // pipe, which otherwise discards writes still in flight.
            let source = std::fs::read_to_string(&case).expect("read case");
            let source = source
                .replace("}, 50000).unref();", "}, 500).unref();")
                .replace(
                    "for (const server of servers) server.kill();",
                    concat!(
                        "for (const server of servers) {\n",
                        "    console.log(\"probe server killed \" + server.kill());\n",
                        "  }\n",
                        "  console.log(\"WATCHDOG\");"
                    ),
                )
                .replace(
                    "const session = http2.connect(",
                    "await new Promise(() => {});\n  const session = http2.connect(",
                );
            let dir = std::env::temp_dir()
                .join(format!("oam-watchdog-case-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("watchdog probe directory");
            let _scratch = ScratchDir(dir.clone());
            let path = dir.join(name);
            std::fs::write(&path, source).expect("write watchdog probe");
            let out = run_with_timeout(Command::new("node").arg(&path), Duration::from_secs(10))
                .expect("node runs the watchdog probe");
            assert!(fired_watchdog(&out.stdout), "{name}: {:?}", out.stdout);
            assert_eq!(out.code, 9, "{name}: the case watchdog fired");
            assert!(
                out.stdout.contains("probe server killed true"),
                "{name}: the watchdog killed the tracked server: {:?}",
                out.stdout
            );
            assert!(
                !out.timed_out && !out.pipe_held,
                "{name}: the watchdog killed the inherited-stderr server"
            );
        }
    }

    #[test]
    fn a_finished_run_keeps_its_whole_output_and_exit_code() {
        let mut cmd = if cfg!(windows) {
            let mut cmd = Command::new("cmd");
            cmd.args(["/C", "echo out& echo err 1>&2& exit /B 3"]);
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "echo out; echo err 1>&2; exit 3"]);
            cmd
        };
        let out = run_with_timeout(&mut cmd, Duration::from_secs(30)).expect("the shell spawns");
        assert!(!out.timed_out);
        assert_eq!(out.code, 3);
        assert_eq!(normalize(&out.stdout), "out");
        assert_eq!(normalize(&out.stderr), "err");
    }

    #[test]
    fn the_built_binary_is_located_from_cargos_own_report() {
        let messages = concat!(
            r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"oam_core"},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"kind":["custom-build"],"name":"build-script-build"},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"oam"},"executable":"/t/x86_64-unknown-linux-gnu/debug/oam"}"#,
            "\n",
            "not json at all\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );
        assert_eq!(
            oam_executable_from_cargo_messages(messages),
            Some(PathBuf::from("/t/x86_64-unknown-linux-gnu/debug/oam"))
        );
        // Nothing reported: the caller falls back to its own guess.
        assert_eq!(
            oam_executable_from_cargo_messages(r#"{"reason":"build-finished","success":true}"#),
            None
        );
        // A same-named target that is not the binary does not count.
        assert_eq!(
            oam_executable_from_cargo_messages(
                r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"oam"},"executable":null}"#
            ),
            None
        );
    }

    fn captured(stdout: &str, code: i32) -> Captured {
        Captured {
            stdout: stdout.to_string(),
            stderr: String::new(),
            code,
            timed_out: false,
            pipe_held: false,
        }
    }

    #[test]
    fn a_watchdog_is_the_last_line_a_case_printed() {
        assert!(fired_watchdog("a\nb\nWATCHDOG\n"));
        assert!(fired_watchdog("a\r\nWATCHDOG\r\n"));
        assert!(fired_watchdog("a\nWATCHDOG lookups\n"));
        assert!(!fired_watchdog("a\nb\n"));
        assert!(!fired_watchdog(""));
        // Only the line a case ends on: a case that names its watchdog
        // earlier, or prints a word that merely starts with it, ran on.
        assert!(!fired_watchdog("WATCHDOG\nthen more\n"));
        assert!(!fired_watchdog("a\nWATCHDOGS\n"));
    }

    /// #211: a case both runtimes cut short at the same line used to be
    /// scored `pass` on the prefix it printed, and at different lines `fail`
    /// on whichever side got further.
    #[test]
    fn a_case_both_runtimes_cut_short_is_neither_a_pass_nor_a_divergence() {
        let same = captured("one\ntwo\nWATCHDOG\n", 9);
        assert_eq!(verdict(&same, &same), Verdict::Watchdog);
        let further = captured("one\ntwo\nthree\nWATCHDOG\n", 9);
        assert_eq!(verdict(&further, &same), Verdict::Watchdog);
        assert_eq!(watchdog_sides(&further, &same), Some("both"));
        // The section names on the watchdog lines are where each was cut,
        // not output to compare.
        let named = captured("one\nWATCHDOG lookups\n", 9);
        assert_eq!(verdict(&named, &same), Verdict::Watchdog);
    }

    /// What both runtimes printed before the cut is still compared: a case
    /// both cut short that differs inside that common part, or exits
    /// differently, is a divergence, not a watchdog.
    #[test]
    fn a_case_both_runtimes_cut_short_still_fails_on_what_both_printed() {
        let node = captured("one\ntwo\nWATCHDOG\n", 9);
        assert_eq!(
            verdict(&captured("one\nWRONG\nWATCHDOG\n", 9), &node),
            Verdict::Fail
        );
        // Shorter on one side: its lines are compared with the other's
        // first lines, in either direction.
        assert_eq!(
            verdict(&captured("WRONG\nWATCHDOG\n", 9), &node),
            Verdict::Fail
        );
        assert_eq!(
            verdict(&node, &captured("WRONG\nWATCHDOG\n", 9)),
            Verdict::Fail
        );
        assert_eq!(
            verdict(
                &captured("one\ntwo\nthree\nWATCHDOG\n", 9),
                &captured("one\nTWO\nWATCHDOG\n", 9)
            ),
            Verdict::Fail
        );
        // Line endings are normalized before the comparison.
        assert_eq!(
            verdict(&captured("one\r\nWATCHDOG\r\n", 9), &node),
            Verdict::Watchdog
        );
        // The same prefix with a different exit code.
        assert_eq!(
            verdict(&captured("one\ntwo\nWATCHDOG\n", 1), &node),
            Verdict::Fail
        );
    }

    #[test]
    fn worker_count_table() {
        // Sane values pass through.
        assert_eq!(worker_count_from(Some("1"), Some(16)), 1);
        assert_eq!(worker_count_from(Some("16"), Some(16)), 16);
        // 0, 17 and garbage fall back to the core-derived default.
        assert_eq!(worker_count_from(Some("0"), Some(16)), 8);
        assert_eq!(worker_count_from(Some("17"), Some(16)), 8);
        assert_eq!(worker_count_from(Some("abc"), Some(16)), 8);
        // Half the cores, clamped to 2-8; a 1-core box still gets 2.
        assert_eq!(worker_count_from(None, Some(4)), 2);
        assert_eq!(worker_count_from(None, Some(8)), 4);
        assert_eq!(worker_count_from(None, Some(32)), 8);
        assert_eq!(worker_count_from(None, Some(1)), 2);
        // Cores unknowable: 4.
        assert_eq!(worker_count_from(None, None), 4);
    }

    /// Rows come back in sorted case order whatever order the slots were
    /// filled in, and an empty slot (a worker that recorded nothing) is a
    /// harness error naming its case -- not a silent drop.
    #[test]
    fn reassemble_is_order_independent_and_names_an_empty_slot() {
        let names = ["aaa.mjs", "bbb.mjs", "ccc.mjs"];
        let cases: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        let slots: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
        // Filled out of order; slot 1 (bbb) left empty, as a panicking
        // worker leaves it.
        *slots[2].lock().unwrap() = Some(Outcome::Watchdog(
            json!({ "case": "ccc.mjs", "status": "watchdog", "sides": "both" }),
        ));
        *slots[0].lock().unwrap() = Some(Outcome::Fail(
            json!({ "case": "aaa.mjs", "status": "fail" }),
        ));
        let (rows, pass, watchdog) = reassemble(&slots, &cases);
        let order: Vec<&str> = rows.iter().map(|r| r["case"].as_str().unwrap()).collect();
        assert_eq!(order, vec!["aaa.mjs", "bbb.mjs", "ccc.mjs"]);
        assert_eq!(rows[0]["status"], "fail");
        assert_eq!(rows[1]["status"], "harness-error");
        let error = rows[1]["error"].as_str().unwrap();
        assert!(error.contains("bbb.mjs"));
        assert!(
            error.ends_with(NOT_RUN),
            "an empty slot is a never-pulled case, not a panic: {error}"
        );
        assert_eq!(rows[2]["status"], "watchdog");
        assert_eq!(pass, 0);
        assert_eq!(watchdog, vec!["ccc.mjs".to_string()]);
    }

    /// A case the harness's own clock killed is a `timeout` row and nothing
    /// else: it is not a pass, and it is not a watchdog (the case never got
    /// to fire its own), so the slow-host WARNING list leaves it out.
    #[test]
    fn reassemble_scores_a_timeout_as_its_own_status() {
        let names = ["aaa.mjs", "bbb.mjs", "ccc.mjs"];
        let cases: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        let slots: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
        *slots[0].lock().unwrap() = Some(Outcome::Pass);
        *slots[1].lock().unwrap() = Some(Outcome::Timeout(timeout_row(
            "bbb.mjs",
            &Captured {
                code: -2,
                timed_out: true,
                pipe_held: false,
                ..captured("", 0)
            },
            &captured("done\n", 0),
        )));
        *slots[2].lock().unwrap() = Some(Outcome::Watchdog(json!({
            "case": "ccc.mjs", "status": "watchdog", "sides": "both"
        })));
        let (rows, pass, watchdog) = reassemble(&slots, &cases);
        assert_eq!(rows[1]["status"], "timeout");
        assert_eq!(rows[1]["sides"], "oam");
        assert_eq!(rows[1]["exit"], json!({ "oam": -2, "node": 0 }));
        assert_eq!(pass, 1, "a timeout is not a pass");
        assert_eq!(
            watchdog,
            vec!["ccc.mjs".to_string()],
            "a timeout is not a watchdog"
        );
        assert_eq!(harness_problems(Vec::new(), &rows), None);
    }

    /// When every worker stops on the same spawn failure, the cases nobody
    /// pulled are a COUNT in the bail, after the real errors; they are not
    /// hundreds of rows ahead of the one line that says what broke.
    #[test]
    fn the_bail_lists_real_errors_and_counts_the_not_run() {
        let names = ["aaa.mjs", "bbb.mjs", "ccc.mjs", "ddd.mjs"];
        let cases: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        let slots: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
        *slots[0].lock().unwrap() = Some(Outcome::Pass);
        *slots[1].lock().unwrap() = Some(Outcome::Harness("bbb.mjs: spawn failed".into()));
        // ccc and ddd never pulled.
        let (rows, _, _) = reassemble(&slots, &cases);
        // Every kind keeps the one row shape the JSON consumers read.
        assert_eq!(rows[1]["status"], "harness-error");
        assert_eq!(rows[2]["status"], "harness-error");
        assert_eq!(rows[3]["status"], "harness-error");
        let problems =
            harness_problems(vec!["worker 3 panicked between cases: boom".into()], &rows)
                .expect("a harness error fails the run");
        assert_eq!(
            problems,
            "worker 3 panicked between cases: boom; bbb.mjs: spawn failed; 2 case(s) not run"
        );
        assert!(
            !problems.contains("ccc.mjs"),
            "not-run cases are counted, not listed"
        );
        // A clean run has nothing to say.
        let clean = vec![json!({ "case": "aaa.mjs", "status": "pass" })];
        assert_eq!(harness_problems(Vec::new(), &clean), None);
    }

    /// A case is referred to by its number alone ("case 378") in docs, code
    /// comments and the changelog, so the numeric prefix must name exactly one
    /// file. Two pairs once shared 68 and 69; this keeps a third from landing.
    #[test]
    fn no_two_cases_share_a_number() {
        let dir = repo_root()
            .expect("repo root")
            .join("conformance")
            .join("cases");
        let mut by_number: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        let mut unnumbered: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("read cases").flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("mjs") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            match name
                .split_once('-')
                .and_then(|(prefix, _)| prefix.parse::<u64>().ok())
            {
                Some(number) => by_number.entry(number).or_default().push(name),
                None => unnumbered.push(name),
            }
        }
        assert!(!by_number.is_empty(), "no cases found in {}", dir.display());
        assert!(
            unnumbered.is_empty(),
            "cases must be named NN-topic.mjs: {unnumbered:?}"
        );
        let shared: Vec<(u64, Vec<String>)> = by_number
            .into_iter()
            .filter(|(_, names)| names.len() > 1)
            .collect();
        assert!(
            shared.is_empty(),
            "a case number must name one file; renumber one of each: {shared:?}"
        );
    }

    /// Case 384 cuts itself on purpose, so it is left out of the slow-host
    /// WARNING; any other watchdog case is not. The marker is the phrase in
    /// 384's header, so this also pins that the header still carries it.
    #[test]
    fn the_deliberate_watchdog_case_is_marked_and_the_others_are_not() {
        let dir = repo_root()
            .expect("repo root")
            .join("conformance")
            .join("cases");
        let deliberate = dir.join("384-harness-pins-a-deliberate-watchdog.mjs");
        assert!(
            is_deliberate_watchdog(&deliberate),
            "{} must carry {DELIBERATE_WATCHDOG_MARKER:?} in its header",
            deliberate.display()
        );
        let marked: Vec<String> = std::fs::read_dir(&dir)
            .expect("read cases")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("mjs"))
            .filter(|p| is_deliberate_watchdog(p))
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            marked,
            vec!["384-harness-pins-a-deliberate-watchdog.mjs".to_string()]
        );
        // Unreadable is not deliberate: the warning is the safe side.
        assert!(!is_deliberate_watchdog(&dir.join("no-such-case.mjs")));
    }

    /// The pool traces a PANICKING worker to the case it was running and
    /// records a Harness outcome naming it; the caller's bail filters on
    /// exactly these rows, so the run fails before any receipt is written.
    /// (A panic BETWEEN cases is unreachable from real inputs -- the worker
    /// loop's only code outside run_case is two atomic stores -- so
    /// run_pool's stray report stays defensive and untested.)
    #[test]
    fn a_panicking_worker_names_its_case() {
        let names = ["aaa.mjs", "bbb.mjs"];
        let cases: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        let slots: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
        let stray = run_pool(
            &cases,
            2,
            &|slot: usize| {
                if slot == 1 {
                    panic!("boom");
                }
                *slots[slot].lock().unwrap() = Some(Outcome::Pass);
                Ok(())
            },
            &slots,
        );
        assert!(stray.is_empty(), "a mid-case panic is not stray: {stray:?}");
        let (rows, pass, watchdog) = reassemble(&slots, &cases);
        assert_eq!(rows[0]["status"], "pass");
        assert_eq!(rows[1]["status"], "harness-error");
        let error = rows[1]["error"].as_str().unwrap();
        assert!(
            error.contains("bbb.mjs") && error.contains("boom"),
            "the error names the case and the panic: {error}"
        );
        assert_eq!(pass, 1);
        assert!(watchdog.is_empty());
    }

    /// `panic!("... {slot}")` carries a String payload, not a `&str`; the
    /// pool's join arm must downcast both, or a formatted panic is reported
    /// as "non-text panic payload" and the row stops saying what broke.
    #[test]
    fn a_formatted_panic_payload_is_quoted_in_the_row() {
        let names = ["aaa.mjs", "bbb.mjs"];
        let cases: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        let slots: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
        let stray = run_pool(
            &cases,
            2,
            &|slot: usize| {
                if slot == 1 {
                    panic!("boom in slot {slot}");
                }
                *slots[slot].lock().unwrap() = Some(Outcome::Pass);
                Ok(())
            },
            &slots,
        );
        assert!(stray.is_empty(), "a mid-case panic is not stray: {stray:?}");
        let (rows, pass, _) = reassemble(&slots, &cases);
        assert_eq!(pass, 1);
        assert_eq!(rows[1]["status"], "harness-error");
        let error = rows[1]["error"].as_str().unwrap();
        assert!(
            error.contains("bbb.mjs") && error.contains("boom in slot 1"),
            "a String payload is quoted like a &str one: {error}"
        );
    }

    /// A `run_case` Err is a harness error (a spawn failure, not a case
    /// verdict): the pool files the FULL `{e:#}` context chain into the
    /// case's slot and that worker stops pulling, so with one worker the
    /// rest of the queue is never reached and the bail counts it. The
    /// bail's text is the chain as filed -- the real spawn error names the
    /// case through its `Command` debug, and the row's `case` field names
    /// it in the JSON.
    #[test]
    fn a_run_case_error_fills_its_slot_and_stops_the_worker() {
        let names = ["aaa.mjs", "bbb.mjs", "ccc.mjs"];
        let cases: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        let slots: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
        let stray = run_pool(
            &cases,
            1,
            &|slot: usize| {
                if slot == 0 {
                    return Err(anyhow::anyhow!("spawn failed").context("spawning node"));
                }
                *slots[slot].lock().unwrap() = Some(Outcome::Pass);
                Ok(())
            },
            &slots,
        );
        assert!(stray.is_empty(), "an Err is not a panic: {stray:?}");
        match slots[0].lock().unwrap().as_ref() {
            Some(Outcome::Harness(error)) => assert!(
                error.contains("spawning node") && error.contains("spawn failed"),
                "the slot carries the whole context chain: {error}"
            ),
            _ => panic!("slot 0 is a Harness outcome"),
        }
        assert!(slots[1].lock().unwrap().is_none(), "the one worker stopped");
        assert!(slots[2].lock().unwrap().is_none(), "the one worker stopped");
        let (rows, pass, _) = reassemble(&slots, &cases);
        assert_eq!(pass, 0);
        assert_eq!(rows[0]["case"], "aaa.mjs");
        assert_eq!(
            harness_problems(stray, &rows),
            Some("spawning node: spawn failed; 2 case(s) not run".to_string())
        );
    }

    /// Only the worker that hit the Err stops: with two workers, the other
    /// one drains the queue, so the cases after the failure are still run
    /// and scored, and the bail names just the one real error.
    #[test]
    fn a_run_case_error_stops_only_its_own_worker() {
        let names = ["aaa.mjs", "bbb.mjs", "ccc.mjs"];
        let cases: Vec<PathBuf> = names.iter().map(PathBuf::from).collect();
        let slots: Vec<Mutex<Option<Outcome>>> = cases.iter().map(|_| Mutex::new(None)).collect();
        let stray = run_pool(
            &cases,
            2,
            &|slot: usize| {
                if slot == 0 {
                    return Err(anyhow::anyhow!("spawn failed").context("spawning node"));
                }
                *slots[slot].lock().unwrap() = Some(Outcome::Pass);
                Ok(())
            },
            &slots,
        );
        assert!(stray.is_empty());
        assert!(matches!(
            slots[0].lock().unwrap().as_ref(),
            Some(Outcome::Harness(_))
        ));
        assert!(matches!(
            slots[1].lock().unwrap().as_ref(),
            Some(Outcome::Pass)
        ));
        assert!(matches!(
            slots[2].lock().unwrap().as_ref(),
            Some(Outcome::Pass)
        ));
        let (rows, pass, _) = reassemble(&slots, &cases);
        assert_eq!(pass, 2);
        assert_eq!(
            harness_problems(stray, &rows),
            Some("spawning node: spawn failed".to_string())
        );
    }

    #[test]
    fn a_watchdog_on_one_side_is_still_a_failure() {
        let finished = captured("one\ntwo\nthree\n", 0);
        let cut = captured("one\nWATCHDOG\n", 9);
        assert_eq!(verdict(&cut, &finished), Verdict::Fail);
        assert_eq!(watchdog_sides(&cut, &finished), Some("oam"));
        assert_eq!(verdict(&finished, &cut), Verdict::Fail);
        assert_eq!(watchdog_sides(&finished, &cut), Some("node"));
    }

    /// The FAIL block carries every segment that applies, in the order the
    /// log reader expects -- watchdog, exit, first diff, stderr -- with
    /// every line newline-terminated and exactly one trailing newline, so
    /// the one `print!` neither runs into the next worker's header nor
    /// leaves a blank line.
    #[test]
    fn the_fail_block_carries_every_segment_in_order() {
        let oam = Captured {
            stdout: "one\nWATCHDOG\n".to_string(),
            stderr: "err one\nerr two\n".to_string(),
            code: 9,
            timed_out: false,
            pipe_held: false,
        };
        let node = captured("one\ntwo\nthree\n", 0);
        let fired = watchdog_sides(&oam, &node);
        assert_eq!(fired, Some("oam"));
        let detail = first_difference(&normalize(&oam.stdout), &normalize(&node.stdout));
        let block = fail_block("001-x.mjs", fired, &oam, &node, &detail);
        assert_eq!(
            block,
            "  FAIL 001-x.mjs\n\
             \x20   watchdog: oam cut the case short with its own\n\
             \x20   exit: oam=9 node=0\n\
             \x20   first diff at line 2:\n\
             \x20     oam:  WATCHDOG\n\
             \x20     node: two\n\
             \x20   oam stderr: err one | err two\n"
        );
        let segments = ["watchdog:", "exit:", "first diff at line", "oam stderr:"];
        let positions: Vec<usize> = segments
            .iter()
            .map(|s| {
                block
                    .find(s)
                    .unwrap_or_else(|| panic!("{s} is in the block"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "segments in order"
        );
        assert!(block.ends_with('\n') && !block.ends_with("\n\n"));
        assert_eq!(block.lines().count(), block.matches('\n').count());
    }

    /// Only the segments that apply are printed: identical stdout has no
    /// first-diff lines, and empty stderr has no stderr line, so the block
    /// is the header and the exit line and nothing else.
    #[test]
    fn the_fail_block_omits_the_segments_that_do_not_apply() {
        let oam = captured("one\ntwo\n", 1);
        let node = captured("one\ntwo\n", 0);
        let fired = watchdog_sides(&oam, &node);
        assert_eq!(fired, None);
        let detail = first_difference(&normalize(&oam.stdout), &normalize(&node.stdout));
        assert_eq!(detail, json!(null));
        let block = fail_block("002-y.mjs", fired, &oam, &node, &detail);
        assert_eq!(block, "  FAIL 002-y.mjs\n    exit: oam=1 node=0\n");
    }

    #[test]
    fn a_timeout_row_names_the_side_exit_codes_and_output_tails() {
        let mut oam = captured("before\nWATCHDOG server\n", -2);
        oam.stderr = "server failed\n".to_string();
        oam.timed_out = true;
        oam.pipe_held = false;
        let node = captured("finished\n", 0);
        let row = timeout_row("352-http2-connect-goaway.mjs", &oam, &node);
        assert_eq!(row["sides"], "oam");
        assert_eq!(row["pipeHeld"], Value::Null);
        assert_eq!(row["exit"], json!({ "oam": -2, "node": 0 }));
        assert_eq!(row["oam"]["watchdog"], true);
        assert_eq!(row["node"]["watchdog"], false);
        assert_eq!(row["node"]["timedOut"], false);
        let block = timeout_block(&row, watchdog_sides(&oam, &node));
        assert_eq!(
            block,
            "  TIMEOUT 352-http2-connect-goaway.mjs (sides: oam; exit: oam=-2 node=0)\n\
             \x20   watchdog: oam printed its final watchdog line\n\
             \x20   oam stdoutTail: before | WATCHDOG server\n\
             \x20   oam stderrTail: server failed\n\
             \x20   node stdoutTail: finished\n"
        );
    }

    #[test]
    fn a_silent_timeout_has_no_empty_output_or_trailing_blank_line() {
        let mut oam = captured("", -2);
        oam.timed_out = true;
        let node = captured("", 0);
        let row = timeout_row("silent.mjs", &oam, &node);
        let block = timeout_block(&row, watchdog_sides(&oam, &node));
        assert_eq!(
            block,
            "  TIMEOUT silent.mjs (sides: oam; exit: oam=-2 node=0)\n"
        );
        assert!(!block.contains("Tail"));
        assert!(!block.ends_with("\n\n"));
    }

    #[test]
    fn an_output_tail_is_bounded_and_keeps_the_end() {
        let text = (1..=20).map(|n| format!("line {n}\n")).collect::<String>();
        let tail = output_tail(&text);
        assert!(tail.starts_with("... output truncated ... | line 13"));
        assert!(tail.ends_with("line 20"));
        assert!(!tail.contains("line 12"));
        assert_eq!(output_tail("\r\n"), "");
    }

    #[test]
    fn a_pipe_held_watchdog_row_is_not_a_timeout() {
        let mut cut = captured("one\nWATCHDOG\n", 9);
        cut.pipe_held = true;
        cut.timed_out = true;
        let row = watchdog_row("352-http2-connect-goaway.mjs", &cut, &cut);
        assert_eq!(row["status"], "watchdog");
        assert_eq!(row["sides"], "both");
        assert_eq!(row["pipeHeld"], "both");
        assert_eq!(row["exit"], json!({ "oam": 9, "node": 9 }));
        assert_eq!(verdict(&cut, &cut), Verdict::Watchdog);
        assert!(!differential_timed_out(&cut, &cut));

        // The killed side is a harness kill: run_with_timeout never sets
        // pipe_held on that path (the flag means a self-exited child's
        // descendant held the pipe), and a code -2 side is always a timeout
        // regardless of its output.
        let mut killed = captured("WATCHDOG\n", -2);
        killed.timed_out = true;
        assert!(
            differential_timed_out(&killed, &cut),
            "a kill after a printed watchdog is still a timeout"
        );

        let row = timeout_row("352-http2-connect-goaway.mjs", &cut, &killed);
        assert_eq!(
            row["sides"], "node",
            "the self-exited watchdog did not hit the harness deadline"
        );
        assert_eq!(row["pipeHeld"], "oam");
        assert!(differential_timed_out(&cut, &killed));
    }

    #[test]
    fn a_one_sided_pipe_held_watchdog_is_a_divergence() {
        let mut cut = captured("one\nWATCHDOG\n", 9);
        cut.pipe_held = true;
        cut.timed_out = true;
        let finished = captured("one\ntwo\n", 0);
        assert!(!differential_timed_out(&cut, &finished));
        assert_eq!(watchdog_sides(&cut, &finished), Some("oam"));
        assert_eq!(verdict(&cut, &finished), Verdict::Fail);

        let lingering = Captured {
            timed_out: true,
            pipe_held: true,
            ..captured("partial\n", 0)
        };
        assert!(
            differential_timed_out(&lingering, &finished),
            "a self-exited process with no watchdog and a held pipe is still a timeout"
        );
    }

    #[test]
    fn identical_finished_runs_pass_and_any_difference_fails() {
        let run = captured("one\ntwo\n", 0);
        assert_eq!(verdict(&run, &captured("one\r\ntwo\r\n", 0)), Verdict::Pass);
        assert_eq!(verdict(&run, &captured("one\ntwo\n", 1)), Verdict::Fail);
        assert_eq!(verdict(&run, &captured("one\nTWO\n", 0)), Verdict::Fail);
        assert_eq!(watchdog_sides(&run, &run), None);
    }

    /// A surface-runner document with one module's export names.
    fn surface(entries: &[(&str, Option<&[&str]>)]) -> Value {
        let mut map = serde_json::Map::new();
        for (name, keys) in entries {
            map.insert(
                (*name).to_string(),
                match keys {
                    // None models "module absent" -- what the runner emits
                    // when require() throws.
                    None => json!(false),
                    Some(keys) => json!(keys),
                },
            );
        }
        json!({ "exportNames": map })
    }

    fn ratchet(absent: &[&str], missing: &[(&str, &[&str])]) -> Value {
        let mut map = serde_json::Map::new();
        for (module, names) in missing {
            map.insert((*module).to_string(), json!(names));
        }
        json!({ "absentModules": absent, "missingExports": map })
    }

    // -- new gaps: the case that shipped `import { statfsSync }` as a crash --

    #[test]
    fn unrecorded_missing_export_is_a_new_gap() {
        let out = compare_exports(
            Some(&ratchet(&[], &[])),
            &surface(&[("fs", Some(&["statSync"]))]),
            Some(&surface(&[("fs", Some(&["statSync", "statfsSync"]))])),
        );
        assert_eq!(
            out.new_missing,
            vec![("fs".to_string(), vec!["statfsSync".to_string()])]
        );
        assert_eq!(out.known_missing, 0);
    }

    #[test]
    fn recorded_missing_export_is_known_debt_not_a_failure() {
        let out = compare_exports(
            Some(&ratchet(&[], &[("fs", &["statfsSync"])])),
            &surface(&[("fs", Some(&["statSync"]))]),
            Some(&surface(&[("fs", Some(&["statSync", "statfsSync"]))])),
        );
        assert!(out.new_missing.is_empty());
        assert_eq!(out.known_missing, 1);
        assert_eq!(out.node_total, 2);
    }

    // -- ratchet-down: a closed gap must LEAVE the list, or it becomes cover
    //    for the next regression in the same module.

    #[test]
    fn implemented_export_still_listed_is_stale() {
        let out = compare_exports(
            Some(&ratchet(&[], &[("fs", &["statfsSync"])])),
            &surface(&[("fs", Some(&["statSync", "statfsSync"]))]),
            Some(&surface(&[("fs", Some(&["statSync", "statfsSync"]))])),
        );
        assert_eq!(
            out.stale,
            vec![("fs".to_string(), vec!["statfsSync".to_string()])]
        );
    }

    // -- absent modules --

    #[test]
    fn unrecorded_absent_module_is_reported() {
        let out = compare_exports(
            Some(&ratchet(&[], &[])),
            &surface(&[("wasi", None)]),
            Some(&surface(&[("wasi", Some(&["WASI"]))])),
        );
        assert_eq!(out.new_absent_modules, vec!["wasi".to_string()]);
        assert!(out.stale_absent_modules.is_empty());
    }

    #[test]
    fn registered_module_still_in_absent_list_is_stale() {
        let out = compare_exports(
            Some(&ratchet(&["wasi"], &[])),
            &surface(&[("wasi", Some(&["WASI"]))]),
            Some(&surface(&[("wasi", Some(&["WASI"]))])),
        );
        assert_eq!(out.stale_absent_modules, vec!["wasi".to_string()]);
        assert!(out.new_absent_modules.is_empty());
    }

    /// A module Node itself dropped must NOT be reported stale: oam removing
    /// a shim for something Node no longer ships is not a ratchet violation,
    /// and demanding the entry's removal would wedge the gate on a change oam
    /// did not make.
    #[test]
    fn absent_entry_for_a_module_node_lacks_is_not_stale() {
        let out = compare_exports(
            Some(&ratchet(&["sys"], &[])),
            &surface(&[("fs", Some(&["statSync"]))]),
            Some(&surface(&[("fs", Some(&["statSync"]))])),
        );
        assert!(out.stale_absent_modules.is_empty());
        assert!(out.new_absent_modules.is_empty());
    }

    // -- oracle absent --

    /// Without Node there is no oracle. The run must report SKIPPED rather
    /// than an empty (all-clear) diff, which would read as "parity verified"
    /// on a host that verified nothing.
    #[test]
    fn no_node_skips_instead_of_passing_vacuously() {
        let out = compare_exports(
            Some(&ratchet(&[], &[])),
            &surface(&[("fs", Some(&["x"]))]),
            None,
        );
        assert!(out.skipped);
        assert_eq!(out.node_total, 0);
        assert!(out.new_missing.is_empty());
    }

    /// An absent module's exports must count as MISSING, not present. They
    /// never reach the per-name diff (the module is reported whole), so
    /// `present()` has to subtract them explicitly -- without that, the 12
    /// unregistered modules' 99 names scored as implemented and the published
    /// figure read 1037/1386 instead of 938/1386.
    #[test]
    fn absent_module_exports_do_not_count_as_present() {
        let out = compare_exports(
            Some(&ratchet(&["wasi"], &[])),
            &surface(&[("fs", Some(&["statSync"])), ("wasi", None)]),
            Some(&surface(&[
                ("fs", Some(&["statSync"])),
                ("wasi", Some(&["WASI", "WASIServe"])),
            ])),
        );
        assert_eq!(out.node_total, 3);
        assert_eq!(out.absent_module_names, 2);
        // Only node:fs's one name is genuinely there.
        assert_eq!(out.present(), 1);
    }

    // -- no baseline for this platform --

    /// A platform with no ratchet section still gets MEASURED, but must not
    /// gate: every gap would land in `new_missing` and redden a release leg
    /// on a host nobody has recorded a baseline for yet. Failing closed there
    /// blocks the release on a missing file; passing silently would claim a
    /// verification that never ran. The caller keys off `no_baseline`.
    #[test]
    fn missing_platform_section_measures_without_gating() {
        let out = compare_exports(
            None,
            &surface(&[("fs", Some(&["statSync"]))]),
            Some(&surface(&[("fs", Some(&["statSync", "statfsSync"]))])),
        );
        assert!(out.no_baseline);
        assert!(!out.skipped);
        // The diff is real -- the numbers are still reportable.
        assert_eq!(
            out.new_missing,
            vec![("fs".to_string(), vec!["statfsSync".to_string()])]
        );
    }

    #[test]
    fn present_platform_section_gates_normally() {
        let out = compare_exports(
            Some(&ratchet(&[], &[("fs", &["statfsSync"])])),
            &surface(&[("fs", Some(&["statSync"]))]),
            Some(&surface(&[("fs", Some(&["statSync", "statfsSync"]))])),
        );
        assert!(!out.no_baseline);
        assert!(out.new_missing.is_empty());
    }

    // -- extras are advisory, never gating --

    #[test]
    fn export_oam_has_and_node_lacks_is_extra_not_missing() {
        let out = compare_exports(
            Some(&ratchet(&[], &[])),
            &surface(&[("oamx", Some(&["a", "b"]))]),
            Some(&surface(&[("oamx", Some(&["a"]))])),
        );
        assert!(out.new_missing.is_empty());
        assert_eq!(out.extra, vec![("oamx".to_string(), vec!["b".to_string()])]);
    }

    // -- a module that loads but exports a primitive (the runner's `null`) --

    /// `null` is the runner's "loads, but module.exports is a primitive", kept
    /// distinct from `false` (absent). It has no named exports, so every Node
    /// name is missing per name -- not one absent module.
    #[test]
    fn a_primitive_export_is_a_present_module_with_no_names() {
        let out = compare_exports(
            Some(&ratchet(&[], &[])),
            &json!({ "exportNames": { "punycode": null } }),
            Some(&surface(&[("punycode", Some(&["decode", "encode"]))])),
        );
        assert!(out.new_absent_modules.is_empty());
        assert_eq!(out.absent_module_names, 0);
        assert_eq!(
            out.new_missing,
            vec![(
                "punycode".to_string(),
                vec!["decode".to_string(), "encode".to_string()]
            )]
        );
        assert_eq!(out.present(), 0);
    }

    // -- ratchet entries nothing could ever remove --

    /// A listed name Node does not export is not "known" and, with oam lacking
    /// it too, not "stale" either. It has to be reported or it stays forever.
    #[test]
    fn a_listed_name_neither_runtime_exports_is_flagged() {
        let out = compare_exports(
            Some(&ratchet(
                &[],
                &[("fs", &["statfsSync", "statfsSnyc"]), ("gone", &["x"])],
            )),
            &surface(&[("fs", Some(&["statSync"]))]),
            Some(&surface(&[("fs", Some(&["statSync", "statfsSync"]))])),
        );
        assert_eq!(out.known_missing, 1);
        assert!(out.stale.is_empty());
        assert!(out.new_missing.is_empty());
        assert_eq!(
            out.unknown_listed,
            vec![
                ("fs".to_string(), vec!["statfsSnyc".to_string()]),
                ("gone".to_string(), vec!["x".to_string()]),
            ]
        );
    }

    #[test]
    fn a_clean_ratchet_has_no_unknown_names() {
        let out = compare_exports(
            Some(&ratchet(&[], &[("fs", &["statfsSync"])])),
            &surface(&[("fs", Some(&["statSync"]))]),
            Some(&surface(&[("fs", Some(&["statSync", "statfsSync"]))])),
        );
        assert!(out.unknown_listed.is_empty());
    }

    // -- global shapes share the map but are not module exports --

    #[test]
    fn global_shapes_are_counted_apart_from_module_exports() {
        let out = compare_exports(
            Some(&ratchet(
                &["global:fetch.prototype"],
                &[("global:Buffer", &["poolSize"])],
            )),
            &surface(&[
                ("fs", Some(&["statSync"])),
                ("global:Buffer", Some(&["alloc"])),
                ("global:fetch.prototype", None),
            ]),
            Some(&surface(&[
                ("fs", Some(&["statSync", "statfsSync"])),
                ("global:Buffer", Some(&["alloc", "poolSize"])),
                ("global:fetch.prototype", Some(&["constructor"])),
            ])),
        );
        assert_eq!(out.node_total, 5);
        assert_eq!(out.node_global_total, 3);
        // poolSize (known) and the wholly absent prototype's one name.
        assert_eq!(out.global_missing, 2);
        assert_eq!(out.globals_present(), 1);
        assert_eq!(out.module_total(), 2);
        assert_eq!(out.modules_present(), 1);
        assert_eq!(out.present(), 2);
    }

    #[test]
    fn surface_keys_are_labelled_by_kind() {
        assert_eq!(surface_label("fs"), "node:fs");
        assert_eq!(
            surface_label("global:Buffer.prototype"),
            "global Buffer.prototype"
        );
        assert_eq!(surface_noun("fs"), "export(s)");
        assert_eq!(surface_noun("global:Buffer"), "own property name(s)");
    }

    #[test]
    fn scratch_dir_is_removed_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "oam-conformance-scratch-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("runners")).unwrap();
        std::fs::write(dir.join("runners").join("blob.v8c"), b"x").unwrap();
        drop(ScratchDir(dir.clone()));
        assert!(!dir.exists(), "{} survived its guard", dir.display());
    }

    // ---------------------------------- oam's own module declarations ----

    /// The shipped declarations, read from the repo the same way the gate
    /// reads them.
    fn shipped_declarations() -> String {
        let path = repo_root().unwrap().join("crates/oam_ts/types/oam.d.ts");
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    fn live(entries: &[(&str, &[&str])]) -> Value {
        let mut map = serde_json::Map::new();
        for (module, names) in entries {
            map.insert((*module).to_string(), json!(names));
        }
        json!({ "exportNames": map })
    }

    fn undeclared(entries: &[(&str, &[&str])]) -> Value {
        let mut map = serde_json::Map::new();
        for (module, names) in entries {
            let mut reasons = serde_json::Map::new();
            for name in *names {
                reasons.insert((*name).to_string(), json!("because"));
            }
            map.insert((*module).to_string(), Value::Object(reasons));
        }
        json!({ "undeclared": map })
    }

    #[test]
    fn declared_names_reads_export_lists_defaults_and_declaration_forms() {
        let source = r#"
declare module "oam:demo" {
  interface Config { name: string; }
  type Result = string | number;
  class Thing { constructor(c: Config); }
  const VERSION: string;
  export function helper(r: Result): void;
  const moduleObject: { VERSION: typeof VERSION };
  export { Thing, VERSION };
  export default moduleObject;
}

interface OamGlobal {
  readonly version: string;
  sleep(ms: number): Promise<void>;
}

declare const oam: OamGlobal;
"#;
        let out = declared_names(source).expect("parses");
        assert_eq!(
            out["oam:demo"],
            vec![
                "Thing".to_string(),
                "VERSION".to_string(),
                "default".to_string(),
                "helper".to_string(),
            ],
        );
        assert_eq!(out["oam"], vec!["sleep".to_string(), "version".to_string()]);
    }

    #[test]
    fn declared_names_ignores_types_and_comments_and_strings() {
        // The traps: an exported TYPE has no runtime key; a `{` or an
        // `export` inside a comment or a string is not structure.
        let source = r#"
declare module "oam:demo" {
  // export { ghost };  and a stray { brace
  /* export default alsoGhost; { */
  interface Shape { kind: string; }
  const marker: string;
  const opener: string;
  export { marker, opener };
  export type Shape2 = Shape;
  export interface Shape3 { kind: string; }
}

interface OamGlobal {
  version: string;
}
"#;
        let out = declared_names(source).expect("parses");
        assert_eq!(
            out["oam:demo"],
            vec!["marker".to_string(), "opener".to_string()],
            "exported types carry no runtime key, and comments are not code",
        );
    }

    #[test]
    fn declared_names_refuses_a_form_it_cannot_read() {
        // Loud, not silent: an unreadable export must fail the gate rather
        // than report its names as missing from the JS.
        let renamed = r#"
declare module "oam:demo" { const a: string; export { a as b }; }
interface OamGlobal { version: string; }
"#;
        assert!(declared_names(renamed).is_err(), "renamed export");
        let exotic = r#"
declare module "oam:demo" { export namespace inner {} }
interface OamGlobal { version: string; }
"#;
        assert!(declared_names(exotic).is_err(), "unsupported export kind");
        let no_global = "declare module \"oam:demo\" { const a: string; export { a }; }";
        assert!(
            declared_names(no_global).is_err(),
            "a file with no OamGlobal leaves the global ungated"
        );
    }

    #[test]
    fn shipped_declarations_cover_every_oam_module() {
        // Guards the gate's own input: a rename or a lost block here would
        // otherwise read as "that module declares nothing" and only surface
        // as a wall of missing names.
        let out = declared_names(&shipped_declarations()).expect("the shipped file parses");
        for module in ["oam:mcp", "oam:test", "oam:ai", "oam:permissions", "oam"] {
            assert!(
                out.get(module).is_some_and(|names| !names.is_empty()),
                "{module} declares nothing"
            );
        }
        assert!(out["oam:mcp"].contains(&"McpServer".to_string()));
        assert!(
            out["oam:mcp"].contains(&"default".to_string()),
            "the loader publishes a default export for every oam: module"
        );
    }

    #[test]
    fn an_undeclared_export_is_a_gate_failure() {
        let out = compare_declarations(
            &undeclared(&[]),
            &live(&[("oam:mcp", &["McpServer", "PROTOCOL_VERSION"])]),
            &BTreeMap::from([("oam:mcp".to_string(), vec!["McpServer".to_string()])]),
        );
        assert_eq!(
            out.missing,
            vec![("oam:mcp".to_string(), vec!["PROTOCOL_VERSION".to_string()])]
        );
        assert!(out.extra.is_empty());
        assert_eq!(out.live_total, 2);
    }

    #[test]
    fn a_declaration_the_module_does_not_export_is_a_gate_failure() {
        // The fabrication direction: types that promise an API nobody wrote.
        let out = compare_declarations(
            &undeclared(&[]),
            &live(&[("oam:ai", &["streamChat"])]),
            &BTreeMap::from([(
                "oam:ai".to_string(),
                vec!["streamChat".to_string(), "streamChatV2".to_string()],
            )]),
        );
        assert_eq!(
            out.extra,
            vec![("oam:ai".to_string(), vec!["streamChatV2".to_string()])]
        );
        assert!(out.missing.is_empty());
    }

    #[test]
    fn a_recorded_undeclared_name_passes_until_it_is_declared_or_dropped() {
        let ratchet = undeclared(&[("oam:test", &["__run"])]);
        let declared = BTreeMap::from([("oam:test".to_string(), vec!["test".to_string()])]);
        let out = compare_declarations(
            &ratchet,
            &live(&[("oam:test", &["test", "__run"])]),
            &declared,
        );
        assert!(out.missing.is_empty(), "recorded, so not a new gap");
        assert_eq!(out.allowed, 1);
        assert!(out.stale.is_empty());

        // Declared after all: the entry must go, or it would excuse the next
        // one silently.
        let now_declared = BTreeMap::from([(
            "oam:test".to_string(),
            vec!["__run".to_string(), "test".to_string()],
        )]);
        let out = compare_declarations(
            &ratchet,
            &live(&[("oam:test", &["test", "__run"])]),
            &now_declared,
        );
        assert_eq!(
            out.stale,
            vec![("oam:test".to_string(), vec!["__run".to_string()])]
        );

        // No longer exported: same verdict, different reason.
        let out = compare_declarations(&ratchet, &live(&[("oam:test", &["test"])]), &declared);
        assert_eq!(
            out.stale,
            vec![("oam:test".to_string(), vec!["__run".to_string()])]
        );
    }

    #[test]
    fn a_module_with_no_declarations_at_all_reports_every_name() {
        // The shape of the bug this gate ships with: `oam:mcp` typed while
        // `oam:test` is not.
        let out = compare_declarations(
            &undeclared(&[]),
            &live(&[("oam:test", &["describe", "test"])]),
            &BTreeMap::new(),
        );
        assert_eq!(
            out.missing,
            vec![(
                "oam:test".to_string(),
                vec!["describe".to_string(), "test".to_string()]
            )]
        );
    }

    #[test]
    fn a_declared_module_the_runner_did_not_report_is_a_gate_failure() {
        let declared = BTreeMap::from([
            ("oam:mcp".to_string(), vec!["McpServer".to_string()]),
            ("oam:queue".to_string(), vec!["Queue".to_string()]),
        ]);
        let out = compare_declarations(
            &undeclared(&[]),
            &live(&[("oam:mcp", &["McpServer"])]),
            &declared,
        );
        assert_eq!(out.unprobed, vec!["oam:queue".to_string()]);
        assert!(out.missing.is_empty());
        assert!(out.extra.is_empty());

        // Reported by the runner: compared like any other, nothing unprobed.
        let out = compare_declarations(
            &undeclared(&[]),
            &live(&[("oam:mcp", &["McpServer"]), ("oam:queue", &["Queue"])]),
            &declared,
        );
        assert!(out.unprobed.is_empty());
    }

    /// The runner probes a hardcoded specifier list. Every specifier the
    /// shipped declarations name must be on it, or that module's names are
    /// compared by nothing -- checked here so it fails without a full run.
    #[test]
    fn the_runner_lists_every_declared_oam_module() {
        let repo = repo_root().unwrap();
        let runner =
            std::fs::read_to_string(repo.join("conformance/runners/oam_modules.mjs")).unwrap();
        let declared = declared_names(&shipped_declarations()).unwrap();
        for module in declared.keys().filter(|m| m.as_str() != "oam") {
            assert!(
                runner.contains(&format!("\"{module}\"")),
                "oam.d.ts declares `{module}` but conformance/runners/oam_modules.mjs does \
                 not probe it"
            );
        }
    }

    #[test]
    fn the_shipped_ratchet_only_records_names_that_are_really_undeclared() {
        // conformance/oam-module-types.json is checked in; a stale entry
        // there is a hole in the gate, so it is verified here too rather
        // than only when the whole conformance run executes.
        let repo = repo_root().unwrap();
        let raw = std::fs::read_to_string(repo.join("conformance/oam-module-types.json")).unwrap();
        let ratchet: Value = serde_json::from_str(&raw).expect("valid JSON");
        let declared = declared_names(&shipped_declarations()).unwrap();
        for (module, names) in ratchet["undeclared"].as_object().expect("undeclared map") {
            let entries = names.as_object().expect("name -> reason");
            assert!(!entries.is_empty(), "{module} has an empty entry");
            for (name, reason) in entries {
                assert!(
                    reason.as_str().is_some_and(|r| r.len() > 20),
                    "{module}.{name} needs a real reason, not {reason}"
                );
                assert!(
                    !declared[module].contains(name),
                    "{module}.{name} IS declared -- drop the entry"
                );
            }
        }
    }

    /// `conformance/host-answers.json` is where a case whose output depends on
    /// the OS reads the orders it may accept, so the differential cannot fail a
    /// leg on a host the case's author never measured. This test is what makes
    /// the file load-bearing rather than decorative:
    ///
    /// * every release host (the hosts that run the differential in a release,
    ///   named in the file's own `releaseHosts`) must have a row -- the bug this
    ///   guards is a case measured on ONE host shipping expectations that only
    ///   hold there, which killed the mac leg of the v0.22.0 release;
    /// * every row must cover every cell of the case's matrix, so a partial
    ///   regeneration cannot silently shrink what is pinned;
    /// * each cell's `accepted` set must be exactly the union of what node and
    ///   oam were measured to produce (the case asserts membership in that
    ///   union -- for the cells it asserts at all; a cell that busy-waits is
    ///   characterized here rather than asserted, see `#532` and the case's
    ///   header), `divergent` must be exactly "oam produced an order node never
    ///   did on this host", and every answer must be one of the two orders the
    ///   scenario can print -- so a hand edit cannot quietly widen or narrow an
    ///   expectation.
    ///
    /// It does NOT check the answers themselves: they are measurements, and a
    /// measurement that drifts is caught by re-running the probe, not by this
    /// arithmetic.
    #[test]
    fn host_answer_tables_cover_every_release_host() {
        const ORDERS: [&str; 2] = [
            "uncaughtException t1|immediate|t2",
            "uncaughtException t1|t2|immediate",
        ];
        let repo = repo_root().unwrap();
        let path = repo.join("conformance/host-answers.json");
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "{} is a committed artifact and this gate cannot run without it: {e}",
                path.display()
            )
        });
        let table: Value = serde_json::from_str(&raw).expect("host-answers.json is valid JSON");

        let release_hosts: Vec<&str> = table["releaseHosts"]
            .as_array()
            .expect("releaseHosts is a list")
            .iter()
            .map(|h| h.as_str().expect("a host string"))
            .collect();
        assert!(
            !release_hosts.is_empty(),
            "releaseHosts names no host, so nothing is required to be measured"
        );

        let cases = table["cases"].as_object().expect("cases is an object");
        assert!(!cases.is_empty(), "the table pins no case");
        for (case_id, entry) in cases {
            // The pinned case must exist, or the table pins nothing.
            let cases_dir = repo.join("conformance/cases");
            let found = std::fs::read_dir(&cases_dir)
                .expect("cases dir")
                .flatten()
                .any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(&format!("{case_id}-"))
                });
            assert!(
                found,
                "host-answers.json pins case {case_id} but no {case_id}-*.mjs exists"
            );

            let matrix = entry["matrix"].as_object().expect("matrix is an object");
            assert!(!matrix.is_empty(), "case {case_id} has an empty matrix");
            let hosts = entry["hosts"].as_object().expect("hosts is an object");

            for host in &release_hosts {
                let row = hosts.get(*host).unwrap_or_else(|| {
                    panic!(
                        "case {case_id} has no row for release host {host} -- measure it with \
                         scripts/conformance-host-probe.mjs, or the case asserts something \
                         measured on another OS, which is how the mac leg of the v0.22.0 \
                         release died"
                    )
                });
                let cells = row["cells"].as_object().expect("cells is an object");
                for cell in matrix.keys() {
                    assert!(
                        cells.contains_key(cell),
                        "case {case_id} host {host} is missing matrix cell {cell}"
                    );
                }
                // The case asserts the cells whose flags say they do NOT
                // busy-wait (#532), so a matrix with no such cell would leave the
                // case asserting nothing at all. The case cannot catch that
                // itself: the differential scores a pair on "stdout equal AND
                // exit code equal", so a guard inside a case that both runtimes
                // trip identically is a PASS. The invariant has to live here.
                assert!(
                    matrix.values().any(|c| {
                        c["armBusy"].as_bool() == Some(false)
                            && c["bodyBusy"].as_bool() == Some(false)
                    }),
                    "case {case_id}'s matrix has no cell that does not busy-wait, so the case \
                     asserts nothing -- a busy-waiting cell is decided by a race with the host's \
                     GC and cannot be asserted (#532)"
                );
                for (cell, data) in cells {
                    // The row's cell factors must agree with the case-level
                    // matrix. The CASE reads the row -- it lists the cells to run
                    // and classifies each one from these flags -- so a row whose
                    // flags drifted from the matrix would silently move a cell
                    // between "asserted" and "characterized" while every check
                    // below stayed green, and a cell characterized by accident
                    // is one nothing asserts (#532).
                    //
                    // An EXTRA row cell -- one the matrix does not name -- is
                    // also a real gap, and not a harmless one: the case runs
                    // every cell the row lists, so an unnamed cell would be
                    // measured here, accepted by the union check below, and
                    // asserted by the case while the matrix (and the case's own
                    // header) said the matrix was the full set. It has to be
                    // rejected rather than skipped, which is why this is an
                    // assert and not an `if let`.
                    let matrix_cell = matrix.get(cell).unwrap_or_else(|| {
                        panic!(
                            "{case_id}/{host}/{cell} is in the host row but not in the \
                             case-level matrix -- the case runs every cell the row lists, so \
                             this cell would be asserted while the matrix said otherwise. \
                             Regenerate the table with scripts/conformance-host-probe.mjs \
                             (its CELLS_690 is the matrix's source), or drop the cell."
                        )
                    });
                    for factor in ["arm", "armBusy", "bodyBusy"] {
                        assert_eq!(
                            data[factor], matrix_cell[factor],
                            "{case_id}/{host}/{cell}.{factor} disagrees with the case-level \
                             matrix -- the case classifies cells from the row, so a drifted \
                             flag silently changes what is asserted"
                        );
                    }
                    let accepted: Vec<&str> = data["accepted"]
                        .as_array()
                        .unwrap_or_else(|| panic!("{case_id}/{host}/{cell}.accepted is a list"))
                        .iter()
                        .map(|a| a.as_str().expect("an answer string"))
                        .collect();
                    assert!(
                        !accepted.is_empty(),
                        "{case_id}/{host}/{cell} accepts nothing, so the case cannot run it"
                    );
                    for answer in &accepted {
                        assert!(
                            ORDERS.contains(answer),
                            "{case_id}/{host}/{cell} accepts {answer:?}, which is not one of the \
                             two orders the scenario can print"
                        );
                    }

                    let keys = |which: &str| -> Vec<String> {
                        data[which]
                            .as_object()
                            .unwrap_or_else(|| {
                                panic!("{case_id}/{host}/{cell}.{which} is an object")
                            })
                            .keys()
                            .cloned()
                            .collect()
                    };
                    let node_keys = keys("node");
                    let oam_keys = keys("oam");
                    let mut union: Vec<String> =
                        node_keys.iter().chain(oam_keys.iter()).cloned().collect();
                    union.sort();
                    union.dedup();
                    let mut sorted_accepted: Vec<String> =
                        accepted.iter().map(|s| s.to_string()).collect();
                    sorted_accepted.sort();
                    assert_eq!(
                        sorted_accepted, union,
                        "{case_id}/{host}/{cell}.accepted must be exactly the union of what node \
                         and oam produced -- any other set asserts an order nothing printed, or \
                         drops one something did"
                    );

                    // `divergent` means oam answered an order node never did on
                    // THIS host: real, recorded, and not a leg failure (the
                    // union is what the case accepts). A mismatch here means the
                    // flag and the measurements disagree.
                    let oam_differs = oam_keys.iter().any(|a| !node_keys.contains(a));
                    let flagged = data["divergent"]
                        .as_bool()
                        .unwrap_or_else(|| panic!("{case_id}/{host}/{cell}.divergent is a bool"));
                    assert_eq!(
                        flagged,
                        oam_differs,
                        "{case_id}/{host}/{cell}.divergent is {flagged} but the measurements say \
                         oam {} answer an order node never did",
                        if oam_differs { "does" } else { "does not" }
                    );
                }
            }
        }
    }
}
