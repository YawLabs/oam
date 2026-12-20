# Why oam, and when not

Straight comparison against the runtimes you would otherwise pick. Numbers here
are reproducible — see [BENCHMARKS.md](../BENCHMARKS.md) for how to run them
yourself on your own hardware.

## The short version

oam is for **running TypeScript and MCP servers**. If that is not what you are
doing, one of the other three is probably the better tool, and the rest of this
page says so specifically.

## vs Node.js

Node is the compatibility baseline, and oam is measured against it rather than
against a marketing claim: a vendored subset of Node's own test suite runs on
every release. **462/477 (96.9%) against Node v26.13.1 on windows-aarch64**, the
host of the receipt committed to this repo; the scorecard is regenerated per host,
so a checkout built elsewhere reports its own. Three of the fifteen failures are
deliberate; the other twelve are Node 26 features oam does not have yet. All are
documented in [node-divergences.md](node-divergences.md).

Where oam differs:

- **TypeScript runs directly**, including `.tsx`/`.jsx`, with no build step and
  no loader hook.
- **Faster to start.** Cold start is roughly half Node's, and for an MCP server
  the gap is much wider because the protocol surface is built in rather than
  installed from npm.
- **A single binary.** No `node_modules` for the runtime itself, no version
  manager.

Where Node is still the right answer:

- **Native addons.** oam's N-API support is alpha and off by default, because an
  addon built against `node.exe` can deadlock the OS loader inside a different
  host. If your dependency tree has a mandatory `.node` binary with no JS
  fallback, use Node.
- **Anything needing the full ecosystem surface.** oam covers the `node:`
  builtins that real packages use; it is not a complete reimplementation, and
  the divergence list is public precisely so you can check before you commit.
- **Long-lived production services you already operate.** oam is beta, and there
  is no LTS yet.

## vs Deno

Deno and oam agree on a lot: single binary, TypeScript without a build step,
permissions as a first-class idea. The differences that matter:

- **npm compatibility is the default here, not a compatibility layer.** oam
  resolves against an ordinary `node_modules` and speaks CommonJS natively.
- **oam's permission model is Node's** (`--permission` with `--allow-fs-read`,
  `--allow-child-process` and friends), so it matches the flags your existing
  tooling and docs already use.

Deno is the better choice if you want its standard library, `deno deploy`, or
its own module ecosystem. Those are not goals here.

## vs Bun

Every figure in this section comes from the committed run at commit `860413f3`
(oam 0.27.0), release profile, host windows-aarch64, Snapdragon(R) X Elite - X1E80100 - Qualcomm(R) Oryon(TM) CPU, 32 GB,
against node v26.13.1 and bun 1.4.5. The benchmarks are a manual run that no gate or release script
repeats, so these figures describe that tree and not necessarily the current
release. That run was taken while the host was busy (the oam release build
was rebuilt during it): every absolute figure is inflated against an idle box,
spawn-bound rows roughly doubled for all three runtimes, so compare the ratios
of the interleaved cases and re-measure on a quiet machine before quoting an
absolute number. The run took the harness's full sample counts (the median of 20 runs
for `cold-start` and the three MCP rows, 15 for `url-parse`, `fs-read`,
`json-parse` and `crypto-hash`, 10 for the two HTTP rows), but a gap of a few
percent is still within what the raw samples spread over. The full table is in
[`BENCHMARKS.md`](../BENCHMARKS.md) and the raw samples are in
[`bench/results.json`](../bench/results.json). The `mcp-*` rows were sampled
round-robin across runtimes in this run (only `cold-start` is block-sampled),
and the `oam_sdk` column is the oam binary running the same
`@modelcontextprotocol/sdk` server the node and bun rows use.

Bun is faster than oam at several things and the benchmark table says so
plainly — it wins six of the ten rows on the same hardware: `url-parse`
(3.29ms against oam's 7.05ms), `http-throughput` (33.50ms against oam's 118.49ms),
`http-keepalive-latency` (0.06ms against oam's 0.48ms; Node is at 0.21ms, so
oam is far behind both runtimes on that row), `fs-read` (50.94ms against oam's
56.73ms), `json-parse` (58.27ms against oam's 95.54ms) and `crypto-hash`
(40.55ms against oam's 42.75ms). HTTP over loopback is
still oam's weak spot in this run: `http-throughput` is 118.49ms against Node's
119.29ms and Bun's 33.50ms, and `http-keepalive-latency` 0.48ms against Node's
0.21ms and Bun's 0.06ms -- though both HTTP rows are far improved over the
older committed runs (251.62ms and 1.20ms at `089e2fe3`, 1886.79ms and 9.58ms
at `077332c9`). If raw single-process throughput is what you are optimising,
benchmark Bun.

oam wins where the workload is **spawn-heavy and short-lived**, which is exactly
the MCP sidecar shape: `mcp-cold-start` 71.66ms vs Bun's 191.66ms and Node's
427.55ms; `mcp-idle-rss` 35.64MB vs Bun's 50.63MB and Node's 62.86MB;
`mcp-first-call-latency` 0.40ms vs Bun's 3.10ms and Node's 2.50ms. oam also wins
`cold-start` (41.31ms vs Bun's 77.32ms and Node's 152.88ms). The `oam_sdk` column
shows what part of the MCP
win is the runtime and what part is the built-in `oam:mcp` module: oam_sdk is
239.88ms on `mcp-cold-start`, 56.47MB on `mcp-idle-rss` and 3.42ms on
`mcp-first-call-latency` -- between node and bun, not ahead of them. A broker
that starts a dozen sidecars pays those costs a dozen times.

Treat the spawn-bound rows as the softest numbers in the set. `cold-start`,
`mcp-cold-start` and `mcp-first-call-latency` are dominated by how fast the OS
can get an executable running, which on-access malware scanning can multiply by
5-10x — and the harness stages oam's binary to a temp directory and execs it
once before timing, so oam absorbs that cost up front where node and bun pay it
on every iteration. On a machine with such a scanner active, those three rows
flatter oam. Measure on your own hardware before you rely on the margin.

Bun is also a bundler. oam is not trying to be one: `oam compile` embeds a file
you bundled yourself. oam does ship a test runner (`oam test`) and a
lockfile installer (`oam install`, the `npm ci` equivalent), but not a full
package manager -- adding or upgrading a dependency is still npm's job.

## The MCP case specifically

oam is built to host MCP servers, which is an unusual workload: many
short-lived processes, each idle most of the time, each needing to answer its
first request quickly. That shape rewards low cold-start and low idle RSS over
peak throughput, and it is why the numbers above are the ones that matter.

`oam:mcp` is a built-in module, so a server does not install an SDK to speak the
protocol. Yaw MCP runs its sidecars on oam by default, and every oam release is
gated on a matrix that boots each one and requires it to serve a non-empty tool
list (`scripts/mcp-sidecar-matrix.mjs`). Booting is not enough — a sidecar that
starts and advertises nothing is still broken — and neither is advertising:
every sidecar gets a real tool CALLED, and the result asserted. Every call is
made on node too, so a sidecar that broke upstream is reported as broken
upstream rather than failing an oam release.

All nine sidecar packages get a call (ten rows: playwright runs in two modes),
and so does the Yaw MCP broker itself -- none of them with a credential or the
internet; `node scripts/mcp-sidecar-matrix.mjs --list` prints the rows.
The harness supplies what each call would otherwise reach: a loopback HTTP
server (fetch, and Lemon Squeezy's webhook sink), a Redis wire-protocol fake,
the local PostgreSQL, and the Chromium-family browser already installed for
puppeteer and playwright. Memory is pointed at a store path that does not exist
yet, so it reads back the empty graph, and ctxlint at a fixture directory the
harness writes. Tailscale's one network-free tool reports its own tool
registry. When a dependency is genuinely missing, the row is reported
DEMOTED with the reason and the run is marked incomplete, not clean. One call
per sidecar is still a floor on behaviour, not coverage of it, and the gate
prints how many of the advertised tools that is.

## Honesty notes

- **Beta.** Breaking changes before 1.0 are still possible and are called out in
  the changelog. There is no LTS yet.
- **The conformance number has a denominator.** 99.3% is *pass over tests that
  ran*; the corpus is a subset of Node's suite, and
  [node-divergences.md](node-divergences.md) explains what is excluded and why.
- **macOS binaries are not notarized.** From v0.18.0 every release carries a
  signed `RELEASE-MANIFEST` that the installers and `oam self-update` verify,
  and the Windows binaries are Authenticode-signed. The macOS binaries are
  signed with oam's own self-signed identity, not Apple Developer ID, so
  Gatekeeper still blocks a browser download; curl and brew installs are
  unaffected.
- **No linux-arm64 release yet** — it builds, but the V8 snapshot forbids
  cross-compiling, so it needs a native ARM builder.
