# Roadmap

Strategy: hybrid adoption — every phase is adoptable inside an existing Node project without
switching production runtimes, until 1.0 makes switching boring. Full plan and rationale live
in the project planning docs; this is the operating summary.

Status as of v0.19.5: P0 through M3 have shipped, with the shortfalls listed under the
table. M4 is where the open work is. (The phase table and the "shipped" list below were
last re-verified item by item at v0.14.0; at v0.19.5 the code references were re-pointed
and the stale wording corrected. References name a test or a symbol, not a line number, so
they survive the file moving under them.)

| Phase | Status | Ships | Gate |
|---|---|---|---|
| **P0** | **done** | Workspace, governance docs, cross-platform CI, V8 hello-world, startup snapshot, ECMA-429 harness skeleton | gate green on every tier-1 target |
| **M1 / v0.1** | **done** | `oam run` + `oam check`: demo-critical ECMA-429 subset (console, fetch, URL, timers, encoding, core streams), ESM loader, oxc TS strip/transform + tsconfig paths, tsgo sidecar streaming diagnostics, ODIF v1, <=20ms cold start | the demo Node userland cannot replicate: an agent consuming ODIF over MCP runs check->fix->test in one loop |
| **M2 / v0.2-0.3** | **done** | `oam test` (mocking + fake timers day 1, fork-isolated files), node: compat wave 1 incl. AsyncLocalStorage, remaining ECMA-429 (WebCrypto etc.), conformance scorecards, N-API alpha, agent-context sandboxing, MCP server, V8 Inspector/DevTools attach, REPL | real projects' suites pass; first external users |
| **M3 / v0.4-0.6** | **done** | `oam install` (correctness-first; provenance verification; scripts-off with `oam trust`), `oam serve` (opt-in worker isolates, io_uring fast path), first published benchmarks, `oam.fork()` pools of pre-warmed isolates (planned as "checkpoint pools"; what shipped is not checkpoint/restore of a running isolate), record-replay beta, `oam:ai` + SSE helpers, install-time pre-compilation, **MCP-server host positioning** (see below) | win the published benchmark axes; Windows install 2-4x Bun |
| **M4 / v0.7-1.0** | in flight | node: wave 2, N-API beta (sharp/better-sqlite3/esbuild unmodified), `oam compile` (signed binaries), LTS effective, Windows perf-parity audit, docs site + update channel | v1.0 GA |

Five entries above changed or fell short rather than completed, and saying so is the point
of a roadmap nobody has to reverse-engineer:

- **The CI shape.** P0 promised "6-target CI" gated by GitHub Actions. Actions were removed
  from every YawLabs repo; the gate is now `scripts/ci-local.sh` run by the maintainer plus
  the remote build legs in `scripts/release-local.sh`. Five targets ship binaries
  (windows-x64, windows-arm64, macos-x64, macos-arm64, linux-x64). linux-arm64 builds from
  the same tree but has never been released -- the V8 snapshot forbids cross-compiling, so it
  needs a native ARM builder.
- **The >85% Node-suite gate is retired**, not met-and-forgotten. It was dropped as a release
  gate because a percentage over a corpus we choose is a number we can move by choosing
  differently; the bar is MCP-server hosting plus TypeScript support. The suite stays as an
  internal regression harness with a ratchet that may only go up: it currently sits at
  **439/442 runnable (99.3%)** and all three remaining failures are deliberate. See
  CONFORMANCE-NODE.md and docs/node-divergences.md, which qualify the denominator.
- **The ECMA-429 harness skeleton (P0) was never built.** No ECMA-429 / WinterTC harness is
  in the tree; the web-API conformance that does run in the gate is the WPT URL subset
  reported in CONFORMANCE.md. RELIABILITY.md lists the harness as open work, and README.md
  lists it as planned.
- **The <=20ms cold-start target (M1) is not met as measured.** The only committed receipt
  is BENCHMARKS.md, on a windows-aarch64 host: `cold-start` 59.58 ms and `mcp-cold-start`
  35.00 ms (p50). Other platforms have no committed cold-start measurement, so they are
  unmeasured rather than shown to meet or miss it.
- **The M3 gate ("win the published benchmark axes; Windows install 2-4x Bun") is not met.**
  In the published BENCHMARKS.md table bun is faster than oam on `url-parse`,
  `http-throughput`, `http-keepalive-latency` and `crypto-hash`, and there is no install
  benchmark case at all, so the install half of the gate was never measured.

### MCP: two roles, both ours

oam touches the Model Context Protocol (JSON-RPC 2.0 over stdio) in two distinct ways. They are not the same bet and they share no code path.

1. **oam *serves* MCP** — `crates/oam_mcp/` (M1 slice 6, hardened in M2). Coding agents (Claude Code, Cursor) launch `oam` as a subprocess and call `oam_check` / `oam_run` / `oam_project_info` / `oam_explain` over stdio; every tool result is ODIF so the agent loop is `check -> fix -> run` without scraping prose. A Streamable HTTP transport (MCP 2026-07-28) for `oam mcp` is not built: the plan hung it on an `oam_http` crate that was never created (HTTP lives in `oam_core`). The stdio server is shipped; the gate is conformance against MCP spec revisions and additional tools (e.g. `oam_test` once it stabilizes).

2. **oam *hosts* MCP servers** — the open positioning bet. MCP clients spawn server subprocesses (`npx @some/mcp-server`, `tsx server.ts`, etc.); the relevant oam capabilities for being a good target are cold start (M1 target: <=20ms, not met as measured -- see above), the node: surface MCP servers depend on (M2 wave 1: `fs`, `path`, `process`, `Buffer`, `events`, `util`, `assert`, `os`, `tty`, `module`, `async_hooks`, `node:crypto`, `node:stream`, plus JSON modules with import attributes), and pre-compiled install (M3). The pieces exist; nobody has written down that the intersection is a positioning move. M3 adds an "MCP-server host" column to the published benchmark matrix (cold start, idle RSS, first-call latency against `@modelcontextprotocol/sdk` examples) so the bet is measured, not asserted.

### TypeScript surface — what's covered, what's queued

The TS wedge is a positioning bet, not a feature checklist; the *quality* of the strip + the streaming diagnostics is the product. Current state (oxc transformer in `crates/oam_loader/src/lib.rs` -- `transpile_typescript_mapped` for the strip/transform, `probe_candidates` for the tsc extension-substitution rules the resolver follows):

- **Covered in M1, exercised by e2e:** type annotation strip, non-erasable syntax lowered (enums, namespaces, parameter properties — strictly more than Node's strip-only support; the e2e test `runs_typescript_with_types_and_enums` in `crates/oam_cli/tests/e2e.rs` covers enum lowering), `import type` elision, namespace emit, `as const`, `satisfies`, `readonly` modifiers, `?.` / `??`.
- **Shipped in 0.8.1:** `.tsx` / `.jsx` via the JSX automatic runtime. oxc lowers JSX to `jsx()` / `jsxs()` calls that need the `react/jsx-runtime` import resolved through the module loader, so npm resolution was the unblocker. `jsxImportSource` retargets the runtime (e2e `tsx_jsx_import_source_retargets_automatic_runtime`), and a missing runtime is still a clear diagnostic rather than a crash (e2e `jsx_without_a_runtime_is_a_clear_diagnostic_not_a_crash`).
- **Shipped in M1:** `.cts` runs through the same CJS interop path as `.cjs`. `transpile_typescript_mapped` keeps oxc's CommonJS source type for files the engine routes through CJS (`module_kind(path) == Cjs`, so `.cts` parses top-level `return` and `await`-as-identifier like `.cjs` does) and pins the module source type for everything else (which is what makes an import-free `.tsx` get an `import`-shaped JSX runtime injection instead of a `require`). The previous "ESM TS only" gate was removed because the strip already worked; the OAM-MOD0003 explanation was rewritten to match. With `.tsx` / `.jsx` shipped in 0.8.1, this gate is clear.
- **Shipped:** tsconfig `paths` resolution — partial in M1, completed once npm resolution landed. `run` and `check` agree on the same mapping (e2e `tsconfig_paths_resolve_in_run_and_check_agrees`), and CJS `require` resolves through it too (e2e `cjs_require_resolves_via_tsconfig_paths`).
- **Shipped, except the signing half:** `oam compile` embeds a pre-bundled JS file into a standalone executable (e2e `compile_produces_standalone_binary_that_runs`; it does not bundle for you — see [cli-reference](docs/cli-reference.md)), and install-time pre-compilation landed as a V8 bytecode code-cache. Both reduce cold-start cost for TS-heavy MCP servers hosted via oam, which is the M3 positioning. Signed binaries are partly in: from v0.18.0 the releases carry a signed manifest, Authenticode on Windows and a self-signed identity on macOS (SECURITY.md, "Release integrity"); Apple Developer ID signing and notarization remain outstanding.

The TS-optimization expansion is "raise the floor on what runs correctly" (M1/M2 work above) and "raise the ceiling on what runs fast" (M3 install path), not "invent a new type system at runtime."

### Shipped, and retired from the planning docs

A roadmap that still lists shipped work as pending is worse than a stale one: it sends the
next person to build something that exists. Each entry below was re-verified in the tree at
v0.14.0 rather than taken from a status note, with the evidence that settled it.

- **V8 startup snapshot.** Not a "pipeline seed" -- a real snapshot with compiled code
  retained (`FunctionCodeHandling::Keep`), generated by `crates/oam_engine/build.rs` and
  deserialized at every start (the `OAM_SNAPSHOT` blob in `crates/oam_engine/src/lib.rs`,
  handed to `CreateParams::snapshot_blob`; unit test `bootstrap_comes_from_the_snapshot`).
- **Transpile caching for project files.** `OAM_TRANSPILE_CACHE` is on by default and
  content-addressed; a warm project `.ts` run does not re-run oxc. BENCHMARKS.md said the
  opposite until this was corrected.
- **The wedge demo.** `bench/wedge-demo/` exists in both a human (`demo.sh`, `demo.ps1`) and
  an agent-driven (`agent-loop.mjs`) edition. Both plan docs listed it as never built.
- **worker_threads, http2, tls, WebSocket client, HTTP upgrade, cluster, dgram.** All real;
  worker_threads is native-backed thread spawning (the worker registry and
  channels in `crates/oam_core/src/worker.rs`, behind the `worker_threads` factory in
  `js/node_compat.js`), not a shim.
- **Full ICU/Intl and WebAssembly.** The real remaining surface gaps are `CompressionStream`,
  `node:sqlite` and `node:wasi`.
- **prom-client and OpenTelemetry tracing run on oam**, including context propagation across
  `await`. Their event-loop and GC numbers are still zeros -- that is a `perf_hooks` gap, and
  it is open work, not a missing integration.
- **Source-mapped TypeScript stacks, and V8 Inspector debugging** via `--inspect` and
  `--inspect-brk` (Chrome DevTools Protocol). Only the documentation was missing.
- **The `oam:` built-in modules** -- `oam:mcp` (an MCP server SDK with stdio and HTTP/SSE
  transports), `oam:test`, `oam:ai`, `oam:permissions`. They are undocumented, which is why
  they read as unbuilt.
- **`process.stdin` pause semantics** (issue #108) were re-measured against Node in both
  shapes the issue described: 3913 ms vs 3918 ms, and 3921 ms vs 3968 ms. Node does not exit
  early either, so there was no divergence to fix. Closed as not-planned.

Cut order under constraint: AI-starter features -> own bundler (bless Rolldown) ->
macOS perf tuning. Never cut: the Windows gate
(`scripts/ci-local.sh` on the win-arm64 dev box + the win-x64 release leg), the
conformance dashboard, semver gates.

`oam install` is no longer in the cut order: it is the reify engine every
package command goes through (`oam remove` today; `oam add` and `oam update`
next), so cutting it would leave oam's own package management with no way to
put files on disk.
