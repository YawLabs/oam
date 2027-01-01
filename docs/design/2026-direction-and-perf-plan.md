# Design: 2026 direction and performance plan

Status: PROPOSED 2026-12-23; **P1, P2, P3 and the `oam ci` half of P5 landed
2026-12-31** (PR #551, one commit each, plus the review follow-up).
P4's cold-start levers and the rest of P5 are still open.

Grounding. Measured on the bench box (windows-aarch64, Snapdragon X Elite):
`BENCHMARKS.md` at commit `f94e5115` (oam 0.29.0 vs node v26.13.1, bun 1.4.5);
server/client attribution probes and the oam_pkg survey were run locally on
2026-12-23 against `target/release/oam.exe` (0.29.0) and node v26.15.1, so
local absolute figures run higher than the quiet-box medians -- ratios hold.
Labels: **measured** = read from a run, **inferred** = derived from code or
probe deltas, **assumed** = neither.

## 0. Status (what landed 2026-12-31)

- **P1 (D1) -- HTTP pool peer probe** (`b5353e79`, tightened `292293ad`,
  corrected after review): `ConnStats::peer_probe` (one non-blocking
  `MSG_PEEK` on a `Weak` socket handle the connection owns) fast-drops a
  just-parked plain-TCP entry whose FIN/reset is already queued on the
  socket and marks the origin (`Closed`), on every checkout (proven origin
  or not, any method). It does NOT skip the 250 us
  `FRESH_GATE`: `Alive` only means no close has reached the kernel yet, not
  that none is in flight, so the gate still applies to unproven origins.
  Proven origins (two settled parks, `FRESH_PROOFS`) skip only the WAIT for
  resendable requests as before (the probe still runs and a `Closed` still
  drops the entry and takes the proof back); POST and TLS keep the gate.
  Transient
  `MSG_PEEK` errors (EINTR, ENOBUFS, ...) classify as `Unknown` and fall
  back to the time gate instead of dropping the connection. The three #155
  e2e tests pass; `cargo test -p oam_core --lib http_client` green, fmt
  clean.
- **P2 (D3) -- lazy URL components** (`f3c4515d`): new `urlPart` op (one
  component per getter, cached in the private `#c` field; the searchParams
  handle is `#params`, so `util.isDeepStrictEqual` never sees which getters
  ran) replaces the eager 11-string `urlParse` object build. Debug-build
  measurement: `new URL(u).hostname` 131 ms -> 32 ms per 10k; URL e2e tests
  pass (the duplicated `url_parity_portable` was removed: its parent
  `url_parity_fleet_regressions` runs on every platform).
- **P3 (D4, first half) -- bounded-concurrent tarball prefetch** (`4eb9b7ce`,
  reworked after review): `Prefetch` keeps a bounded lookahead window of
  `PREFETCH_CONCURRENCY` (8) downloads outstanding (in flight plus
  completed-but-unconsumed; `JoinSet` keyed by task id), refilled as the
  serial extract loop asks for each plan index in order; a `JoinError` falls
  back to the serial `fetch_and_extract`. Peak memory is bounded by the
  window, not the whole tree's tarballs. Cache hits and warm entries stay on
  the serial path. Prefetch unit tests (window refill, cache-hit skip,
  integrity mismatch, mid-plan isolation, optional-package warning) pass.
- **P5 (part) -- `oam ci`** (`ff3d21a9`, refused-message wording in the
  follow-up commit): a real `Command::Ci` subcommand =
  `oam install --frozen-lockfile` (a clap alias would leave `frozen_lockfile`
  false). Diagnostics and the summary line name the command the user typed
  (`oam ci` never mentions `--frozen-lockfile`); a frozen run in a directory
  with no lockfile reports OAM-PKG0019 even without a package.json. Three
  subcommand lists updated; drift + parse + ci e2e tests pass.
- **P5 (part) -- ETag packument disk cache** (2027-01-01): `oam_pkg::packument_cache`
  stores a packument with the `ETag` the registry sent under
  `<cache dir>/packuments/<sha256>.json`; `Registry::packument` revalidates with
  `If-None-Match` and serves the stored document on `304 Not Modified` (a
  changed document replaces it; a `200` with no validator removes the entry).
  A credentialed registry never uses the disk cache, and every filesystem
  failure is a silent miss. `OAM_PACKUMENT_CACHE=0|off|false|no` disables it;
  `oam cache info` / `clean` cover it. Unit tests, live-registry tests (304,
  change, credential, no-cache-dir) and an e2e that asserts the second
  `oam add` revalidates with a 304 (red-checked by disabling the wiring).
- **P5 (part) -- a lockfile pin skips its packument fetch** (2027-01-01):
  `plan::lockfile_pins` now returns `resolve::Pin`s that, for a complete
  registry entry (`resolved` + `integrity`), carry the manifest rebuilt from
  the entry (its `dist` plus the manifest fields npm copies into a lockfile
  entry). `Resolver::node_for_edge` consults the pins BEFORE calling the
  source, so a satisfying pin with a manifest answers the edge with zero
  packument requests; a bare pin (no manifest, or a link entry) still asks the
  registry, and an explicit request (`oam add foo`) still re-picks. Unit tests
  in `plan.rs`/`resolve.rs`, live-registry request-count tests, and an e2e
  that asserts the pinned package's packument route is never hit.
- **Still open**: P4 (lazy `CoreRuntime`, lazy op binding), P5's other items
  (workspaces, nested
  `.bin`, proxy), and D5 (V8 build flags). The P1/P2/P3 exit-gate numbers on
  the bench box have NOT been re-measured yet -- they were verified by
  unit/e2e tests and local debug-build probes only.
- **P4 experiment tried and rejected (2026-12-31)**: snapshot
  `FunctionCodeHandling::Clear` instead of `Keep` (`build.rs:784`). Measured
  on a debug 0.29.0 build, 20 spawns of `console.log('ok')`: Keep median
  43.1-44.1 ms vs Clear 45.3-48.1 ms (min 41.4 vs 42.2) -- Clear recompiles
  the snapshotted functions on first use and is slightly SLOWER. Keep stays.
  The `extract_embedded()` argv guard was also dropped: a compiled binary's
  argv has no subcommand (it takes the user's args directly), so an
  argv-shape guard would risk skipping a real embedded payload, and the
  exe-tail read it would save is one seek+read (~0.1-0.3 ms, inferred).


## 1. Direction decision

Open lanes, one line each, with the evidence that it is still open:

| Lane | Why it is open | Next concrete step |
|---|---|---|
| TS + MCP-host wedge to 1.0 | N-API alpha, off by default; async work / threadsafe fns are silent no-ops (`docs/node-divergences.md:2312`); macOS not notarized (`RELIABILITY.md:80`) | N-API beta scoped to sharp / better-sqlite3 / esbuild unmodified; Apple Developer ID is a procurement task, not code |
| `oam_pkg` as a differentiator | landed in #525 (2026-12-10); serial fetch, no packument cache, no workspaces, name-only trust (`registry.rs:37-45`, `install.rs:39`) | Install benchmark case first (no install row exists, `ROADMAP.md:47`), then D4 below |
| Reliability as product | ECMA-429 harness, N-1 gate, API diff, fuzzing, soak all planned only (`RELIABILITY.md:19-27`) | API-surface snapshot + N-1 gate (cheap, mechanical); ECMA-429 harness; fuzzing later |
| Perf gaps | see section 3 | D1-D3 below; these are the cheapest measurable wins |
| Smaller bets | Streamable HTTP MCP (`ROADMAP.md:53`), `v8.startupSnapshot` (design draft, stale), `oam:` module docs | Document `oam:mcp` / `oam:test` / `oam:ai` / `oam:permissions`; re-verify the snapshot design before any PR |

Declined and staying declined: own bundler, npm distribution, extending io_uring
(`docs/design/io_uring.md:3`), Windows timer resolution.

## 2. Decisions to make (D#)

Each decision is a yes/no with a default recommendation and the evidence.

- **D1 -- HTTP pool freshness gate.** Default: replace the time-based
  `FRESH_GATE` spin (`pool.rs:144`, 250 us per checkout for any origin not yet
  proven) with a real close-readiness check, or at minimum stop charging
  idempotent GETs on a pooled h1 connection that has been reused at all. Measured
  local A/B: default 0.50 ms/req vs forced-proven 0.32 ms/req; ~0.18 ms of the
  0.40 vs 0.07 node gap sits right here. Risk: #155's three e2e tests exist
  because a stale pooled connection was reused; the fix must keep them green,
  not weaken them.
- **D2 -- fetch() off the JSON bridge.** Default: yes. Every fetch currently
  `JSON.stringify`s the request (bootstrap.js:4972), `serde_json::from_str`s it
  in Rust (`ops.rs:408`), and re-parses the response (`send.rs:1394`); three URL
  parses happen per fetch (`node_compat.js:23772` -> `prepare.rs:94` ->
  `ops.rs:438`). Replace with structured OpOutcome + one URL parse. Inferred
  ~0.04-0.08 ms/req client-side plus the URL getter fix (D3).
- **D3 -- URL components once.** Default: yes, small. `_ensure()`
  (`node_compat.js:23772`) re-parses the href in Rust and builds 11 strings on
  first property read (`node_ops.rs:8131`). Return components from
  `urlParseHref` once. Measured locally: ctor+hostname 25-43 ms/10k vs ctor
  6 ms/10k; node's ctor+hostname is below its ctor time (lazy).
- **D4 -- oam_pkg perf set.** Default: yes, after the install benchmark row
  exists. Bounded-concurrent tarball fetch (`install.rs:639`, currently one
  `block_on` per package, current-thread runtime at `:517`); ETag packument
  disk cache (`registry.rs:37`) [done, see the status section]; check the
  existing pin before fetching a packument (`resolve.rs:1229` vs `:1242`)
  [done: a lockfile pin with a rebuilt manifest is reused before any
  packument fetch, see the status section];
  drop the redundant second SRI hash
  on cache hits (`install.rs:1179`); extract files from a streamed file and
  link from the tarball cache instead of copy (`install.rs:1509`). Measured
  locally: fetch loop is strictly serial; tarball cache is wired but re-hashes.
- **D5 -- V8 build flags.** Default: defer until D1-D4 land. Local measurements
  show `json-parse` is inside V8 (both halves near parity, heap cap has no
  effect) and `oam_v8`'s default features leave pointer compression, sandbox,
  simdutf and snapshot compression off. Turning any on is an `oam_v8` fork
  rebuild + release + Cargo.lock bump; revisit only if a second hardware class
  confirms the gap is not host noise.
- **D6 -- cold-start budget.** Default: target the <=20 ms M1 number on the
  bench box before calling the startup work done. Measured split today (local,
  loaded): ~13 ms spawn + 74 MB exe load, ~13 ms boot (7-8 ms native install /
  V8 ops, rest snapshot deserialize of the 7.95 MB blob). Decisions:
  lazy-build `CoreRuntime` (tokio + TLS) on first I/O op
  (`modules.rs:1593`); try snapshot `FunctionCodeHandling::Clear` vs `Keep`
  (one-line experiment, `build.rs:784`); lazily bind the 378 cold ops or fold
  them into the snapshot with external references (`node_ops.rs:149-158`);
  guard `extract_embedded()` on argv shape so it does not open the exe on every
  start (`main.rs:883,5837`); fat LTO / PGO for the load floor (`Cargo.toml:352`,
  comment at `:357` says PGO lands with oam-bench).
- **D7 -- measurement hygiene.** Default: yes, before spending on D5.
  `BENCHMARKS.md` is one host, manual, and not gated (`RELIABILITY.md:27`);
  add an install row, flamegraphs, Deno, and a second hardware class. Until
  then treat cross-host ratios as the only signal.

## 3. Perf workstreams in order

**P1 -- HTTP keepalive (D1 + D2).** Files: `crates/oam_core/src/http_client/pool.rs`,
`send.rs`, `crates/oam_engine/src/ops.rs`, `js/bootstrap.js`,
`js/node_compat.js` (server loop `:33270` and `httpRespond` `:31889`). Exit
gate: `http-keepalive-latency` <= 0.15 ms/req and `http-throughput` <= 60 ms
on the bench box, #155 e2e tests unchanged and green. Smallest first step:
the `FRESH_GATE` change alone, measured with `--case http-keepalive-latency`.

**P2 -- URL (D3).** Files: `js/node_compat.js:23717-23892`,
`crates/oam_engine/src/node_ops.rs:8073-8156,1257-1283`. Exit gate:
`url-parse` <= node's 3.76 ms; ctor+hostname within 2x ctor locally.

**P3 -- install speed (D4).** Files: `crates/oam_loader/src/install.rs`,
`crates/oam_pkg/src/registry.rs`, `resolve.rs`, `tarball_cache.rs`. Exit
gate: a committed install benchmark row for a known 50-100 package tree, cold
and warm-cache; bounded-concurrent fetch cuts warm-install wall time by the
pool width on a network-bound tree. Correctness gate: `cargo test -p oam_pkg`
and the install e2e suite green.

**P4 -- cold start (D6).** Files: `crates/oam_cli/src/main.rs`,
`crates/oam_engine/src/modules.rs`, `build.rs`, `crates/oam_engine/src/lib.rs`,
`crates/oam_engine/src/node_ops.rs`. Exit gate: `cold-start` <= 20 ms p50 on
the bench box, `mcp-cold-start` and `mcp-idle-rss` do not regress. Order:
`extract_embedded` guard -> lazy `CoreRuntime` -> snapshot `Clear` experiment
-> lazy ops binding -> PGO/LTO last.

**P5 -- V8 flags (D5) and the install-adjacent gaps.** Workspaces, nested
`.bin`, proxy/cafile, release-age cooldown (`minimumReleaseAge` is absent
today) -- product work, after P1-P3 are measured (`oam ci` itself landed
above).

## 4. Out of scope for this plan

Notarization and Apple credentials (procurement), N-API beta (separate
workstream), node: wave 2, the reliability harness rows, workspaces, and the
snapshot design (`docs/design/app-startup-snapshot.md`, still a stale draft --
re-verify sections 4-6 and 12 before PR 1).
