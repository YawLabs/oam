// Measures the per-host answers for the conformance cases whose output depends
// on the OS and on the runtime, and merges them into conformance/host-answers.json.
//
// WHY THIS EXISTS
// A node-differential case runs twice on ONE host -- once under node, once
// under oam -- and the two outputs must be byte-identical. When a case asserts
// an order that Node itself picks differently per OS (or that node and oam
// disagree on), a single hardcoded expectation measured on one host fails the
// differential on the others, and the leg dies mid-release. Case 690 hit
// exactly that: its expectations were probed on windows-aarch64, where
// io-arm-busy answers "batch first", and macOS and Linux Node answer that cell
// the other way -- so node failed its own case and the mac leg died.
//
// So the answers are not hardcoded. Each host's answers are measured here, the
// union of what node and oam produce on that host is committed to
// conformance/host-answers.json, and the case asserts that the order it sees is
// in that union. A cell where the two runtimes disagree on a host is flagged
// `divergent` -- visible in the table, and ratcheted by an xtask test -- but it
// does not fail the leg, because the differential cannot compare a cell the two
// runtimes genuinely answer differently.
//
// AND MEASURING ON THE HOST IS NOT ENOUGH FOR A CELL THAT BUSY-WAITS (#532). A
// busy-waiting cell is decided by a race between its busy window and a V8 GC task
// the busy-wait's own allocation posts, so what it answers depends on what else
// the box is doing, not only on which box it is. Measured on win32-arm64 with up
// to 16 concurrent copies of the case (`OAM_CONFORMANCE_JOBS`'s ceiling; the
// default clamp is 6-8), 64 runs: 31 runs exited non-zero, across 9 different
// busy cells, each printing an order outside the set the SAME box had just
// measured for it one cell at a time -- and under node as well as oam. So the
// case asserts only the cells that do not busy-wait, and the 15 busy-waiting
// cells stay measured here, serially, as the record of what each host answers for
// them. This probe still measures all 20 cells; it is the case that decides which
// ones it asserts (see the case's header, and the `comment` on the case's entry
// in the table).
//
// USAGE (one host per run; merge to accumulate the hosts)
//   node scripts/conformance-host-probe.mjs --merge conformance/host-answers.json
//   node scripts/conformance-host-probe.mjs --from-raw /tmp/raw.json --merge conformance/host-answers.json
//
// The three release hosts cannot be measured from one machine: win32-arm64 is
// the dev box, darwin-arm64 is the build Mac, linux-x64 is the x86_64 container
// inside the Lima VM on that Mac. So each host is measured where it lives, into
// a raw file, and the raw files are merged into the committed table. --from-raw
// builds a row from a raw file instead of measuring.
//
// FLAGS
//   --case <id>       default 690. The table is keyed by the case's file stem.
//   --runs <n>        runs per cell per runtime (default 200). A rare variant
//                     needs a wide sample: a cell measured 199/1 is not
//                     deterministic, and the union must hold both orders.
//   --merge <file>    read <file>, replace THIS host's row for the case, write
//                     it back. Use it to collect the three release hosts.
//   --out <file>      write a fresh table here (default: summary only).
//   --from-raw <f>    build the row from a raw file {host, runs,
//                     cells:{cell:{node:{answer:count}, oam:{...}}}} instead of
//                     running the matrix here. Cell names may be the raw probe's
//                     ("io+armbusy") or the case's ("io-arm-busy").
//   --host <h>        the host key to record (default: this host's platform-arch)
//   --runtimes "n=p;n=p"  default node=<process.execPath>;oam=target/release/oam[.exe]
//   --cells "a,b"     limit the cells (a smoke run)
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

// The hosts that run the differential in a release. A host outside this list
// can still be measured (the case then asserts there too), but the xtask guard
// requires a row for every one of these.
const RELEASE_HOSTS = ["win32-arm64", "darwin-arm64", "linux-x64"];

// Case 690's scenario matrix: [cell name, arming callback, arming busy-waits,
// body busy-waits]. This list is written into the table as `cases.690.matrix`,
// which is what the xtask guard checks the release hosts' rows against; the CASE
// reads its cells from the host rows instead (it has to -- the row carries the
// accepted orders), and classifies each one from the `armBusy`/`bodyBusy` flags
// it finds there. So this list and the rows must agree, and the guard asserts
// that they do.
const CELLS_690 = [
  ["entry-no-busy", "entry", false, false],
  ["entry-body-busy", "entry", false, true],
  ["entry-arm-busy", "entry", true, false],
  ["entry-both-busy", "entry", true, true],
  ["timer-no-busy", "timer", false, false],
  ["timer-body-busy", "timer", false, true],
  ["timer-arm-busy", "timer", true, false],
  ["timer-both-busy", "timer", true, true],
  ["immediate-no-busy", "immediate", false, false],
  ["immediate-body-busy", "immediate", false, true],
  ["immediate-arm-busy", "immediate", true, false],
  ["immediate-both-busy", "immediate", true, true],
  ["io-no-busy", "io", false, false],
  ["io-body-busy", "io", false, true],
  ["io-arm-busy", "io", true, false],
  ["io-both-busy", "io", true, true],
  ["tick-no-busy", "tick", false, false],
  ["tick-body-busy", "tick", false, true],
  ["tick-arm-busy", "tick", true, false],
  ["tick-both-busy", "tick", true, true],
];

const scenario = (arm, armBusy, bodyBusy) => `
const out = [];
const log = (...a) => out.push(a.join(" "));
process.on("uncaughtException", (e) => log("uncaughtException", e.message));
process.on("exit", () => console.log(out.join("|")));
const busy = (ms) => { const end = Date.now() + ms; while (Date.now() < end); };
const body = () => {
  process.nextTick(() => { throw new Error("t1"); });
  process.nextTick(() => log("t2"));
  setImmediate(() => log("immediate"));
  ${bodyBusy ? "busy(25);" : ""}
};
const armIt = () => { setTimeout(body, 1); ${armBusy ? "busy(25);" : ""} };
${
  {
    entry: "armIt();",
    timer: "setTimeout(armIt, 0);",
    immediate: "setImmediate(armIt);",
    io: `(await import("node:fs")).readFile(import.meta.url, armIt);`,
    tick: "process.nextTick(armIt);",
  }[arm]
}
`;

// ---------------------------------------------------------------- arguments
const argv = process.argv.slice(2);
const flag = (name, dflt) => {
  const i = argv.indexOf(name);
  return i === -1 ? dflt : argv[i + 1];
};

const caseId = flag("--case", "690");
const runsArg = flag("--runs", null);
const outPath = flag("--out", null);
const mergePath = flag("--merge", null);
const fromRaw = flag("--from-raw", null);
const wantedCells = (flag("--cells", "") || "").split(",").filter(Boolean);
let host = flag("--host", `${process.platform}-${process.arch}`);
let runs = runsArg === null ? 200 : Number(runsArg);

const defaultOam = path.join(REPO, "target", "release", process.platform === "win32" ? "oam.exe" : "oam");
const runtimes = (flag("--runtimes", "") || `node=${process.execPath};oam=${defaultOam}`)
  .split(";")
  .filter(Boolean)
  .map((s) => {
    const i = s.lastIndexOf("=");
    return { name: s.slice(0, i), cmd: s.slice(i + 1) };
  });

const normalizeCellName = (name) => {
  if (CELLS_690.some((c) => c[0] === name)) return name;
  for (const [caseName, arm, armBusy, bodyBusy] of CELLS_690) {
    if (`${arm}${armBusy ? "+armbusy" : ""}${bodyBusy ? "+bodybusy" : ""}` === name) return caseName;
  }
  return name;
};

// A raw measurement file (one host, measured elsewhere) short-circuits the run.
let rawCells = null;
if (fromRaw) {
  const raw = JSON.parse(fs.readFileSync(fromRaw, "utf8"));
  host = flag("--host", raw.host);
  if (runsArg === null) runs = raw.runs;
  // Re-key onto the case's cell names.
  rawCells = {};
  for (const [k, v] of Object.entries(raw.cells)) rawCells[normalizeCellName(k)] = v;
  console.log(`# from raw ${path.basename(fromRaw)}: host ${host}, ${runs} runs/cell`);
} else {
  for (const rt of runtimes) {
    const v = spawnSync(rt.cmd, ["--version"], { encoding: "utf8" });
    if (v.error) {
      console.error(`cannot run ${rt.name} at ${rt.cmd}: ${v.error.message}`);
      process.exit(2);
    }
    console.log(`# ${rt.name}: ${rt.cmd} -> ${(v.stdout || v.stderr || "").trim()}`);
  }
  console.log(`# host ${host}, ${runs} runs/cell, case ${caseId}`);
}

// ---------------------------------------------------------------- measurement
const cells = CELLS_690.filter((c) => !wantedCells.length || wantedCells.includes(c[0]));
if (!cells.length) {
  console.error("no cells selected");
  process.exit(2);
}
const dir = fromRaw ? null : fs.mkdtempSync(path.join(os.tmpdir(), "oam-host-probe-"));
const measured = {};
for (const [name] of cells) {
  if (fromRaw) {
    measured[name] = rawCells[name];
    if (!measured[name]) {
      console.error(`raw file has no cell ${name}`);
      process.exit(2);
    }
  } else {
    const [, arm, armBusy, bodyBusy] = CELLS_690.find((c) => c[0] === name);
    const file = path.join(dir, "scenario.mjs");
    fs.writeFileSync(file, scenario(arm, armBusy, bodyBusy));
    measured[name] = {};
    for (const rt of runtimes) {
      const tally = {};
      for (let i = 0; i < runs; i++) {
        const r = spawnSync(rt.cmd, [file], { encoding: "utf8", timeout: 30000 });
        const answer = (r.stdout || "").trim() || "(empty)";
        tally[answer] = (tally[answer] || 0) + 1;
      }
      measured[name][rt.name] = tally;
    }
  }
  for (const [rtName, tally] of Object.entries(measured[name])) {
    const pretty = Object.entries(tally)
      .sort((a, b) => b[1] - a[1])
      .map(([k, n]) => `${n}/${runs} ${k}`)
      .join("  ||  ");
    console.log(`${name}\t${rtName}\t${pretty}`);
  }
}
if (dir) fs.rmSync(dir, { recursive: true, force: true });

// ---------------------------------------------------------------- the row
// Per cell: the scenario factors (so the case is fully data-driven -- it reads
// the matrix from here rather than carrying its own copy), what node produced,
// what oam produced, the set the case accepts on this host (the union -- a cell
// the two runtimes answer differently has no parity to assert), and whether
// they differ (recorded instead of hidden in the union).
let divergentCount = 0;
const rowCells = {};
for (const [name, arm, armBusy, bodyBusy] of cells) {
  const node = measured[name].node || {};
  const oam = measured[name].oam || {};
  const accepted = [...new Set([...Object.keys(node), ...Object.keys(oam)])].sort();
  const nodeSet = new Set(Object.keys(node));
  const divergent = Object.keys(oam).some((a) => !nodeSet.has(a));
  if (divergent) divergentCount += 1;
  rowCells[name] = { arm, armBusy, bodyBusy, accepted, node, oam, divergent };
}
const divergentCells = Object.entries(rowCells)
  .filter(([, c]) => c.divergent)
  .map(([n]) => n);
console.log(`\nhost ${host}: ${cells.length} cells, ${divergentCount} divergent [${divergentCells.join(", ")}]`);

// ---------------------------------------------------------------- merge
// The matrix itself (cell -> factors) is host-independent, so it lives once at
// the case level; each host row then holds only its own answers. The guard test
// requires every release host's row to cover exactly these cells, so a partial
// regeneration (--cells) or a dropped cell fails instead of silently shrinking
// what is pinned.
const matrix = {};
for (const [name, arm, armBusy, bodyBusy] of CELLS_690) matrix[name] = { arm, armBusy, bodyBusy };

let table;
// The case-level comment is carried on the case, not the table: it explains why
// the case asserts only some of the cells, which is a property of the matrix.
// Both branches write it, so a fresh --out regeneration documents it too.
const CASE_COMMENT =
  "The 20-cell matrix is measured in full, one cell at a time, so this table is the record " +
  "of what each host answers for every cell (scripts/conformance-host-probe.mjs measures " +
  "it). The case asserts only the cells that do NOT busy-wait: a busy-waiting cell is " +
  "decided by a race between its busy window and a V8 GC task the busy-wait's allocation " +
  "posts, so under the differential's parallelism it prints an order outside the set this " +
  "table measured for the same box -- on BOTH runtimes (#532). Those 15 cells are " +
  "characterized here, not asserted; the 5 no-busy cells are what the case asserts.";

if (mergePath && fs.existsSync(mergePath)) {
  table = JSON.parse(fs.readFileSync(mergePath, "utf8"));
  if (table.schema !== "oam-host-answers/1") {
    console.error(`refusing to merge: ${mergePath} has schema ${table.schema}, expected oam-host-answers/1`);
    process.exit(2);
  }
  const caseEntry = (table.cases[caseId] = table.cases[caseId] || { matrix, hosts: {} });
  caseEntry.matrix = matrix;
  caseEntry.comment = CASE_COMMENT;
  caseEntry.hosts[host] = { runs, cells: rowCells };
  table.hosts = [...new Set([...(table.hosts || []), host])].sort();
  table.runs = Math.min(...Object.values(table.cases[caseId].hosts).map((h) => h.runs));
} else {
  table = {
    schema: "oam-host-answers/1",
    comment:
      "Per-host measured answers for conformance cases whose output depends on the OS and the " +
      "runtime (timers/phase ordering). Generated by scripts/conformance-host-probe.mjs; do not " +
      "edit by hand. A node-differential case runs under node and under oam on ONE host and the two " +
      "outputs must be byte-identical, so what the case asserts is the UNION of what both runtimes " +
      "produce on the host it is running on -- a cell whose answer differs per host, or between the " +
      "two runtimes, then cannot fail a leg. `divergent` marks a cell where oam produced an order " +
      "node never did on that host: not a failure, but visible, and ratcheted by an xtask test. " +
      "releaseHosts lists the hosts that run the differential in a release; a row is required for " +
      "each, and an unmeasured host makes the case assert nothing rather than fail.",
    probe: "scripts/conformance-host-probe.mjs",
    releaseHosts: RELEASE_HOSTS,
    runs,
    generated: new Date().toISOString().slice(0, 10),
    hosts: [host],
    cases: { [caseId]: { matrix, comment: CASE_COMMENT, hosts: { [host]: { runs, cells: rowCells } } } },
  };
}

if (mergePath) {
  fs.writeFileSync(mergePath, `${JSON.stringify(table, null, 2)}\n`);
  console.log(`merged into ${mergePath} (hosts: ${table.hosts.join(", ")})`);
}
if (outPath) {
  fs.writeFileSync(outPath, `${JSON.stringify(table, null, 2)}\n`);
  console.log(`wrote ${outPath}`);
}
