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

Every figure in this section comes from the committed run at commit `077332c9`
(oam 0.22.0), release profile, host windows-aarch64, against node v26.13.1 and
bun 1.3.14. The benchmarks are a manual run that no gate or release script
repeats, so these figures describe that version and not necessarily the current
release. The run took the harness's full sample counts (the median of 20 runs
for `cold-start` and the three MCP rows, 15 for `url-parse`, `fs-read`,
`json-parse` and `crypto-hash`, 10 for the two HTTP rows), but a gap of a few
percent is still within what the raw samples spread over. oam's two HTTP rows are not from the `077332c9` tree: a
filtered re-run measured them at `077332c9+wip` (still oam 0.22.0), as the table
notes. The full table is in [`BENCHMARKS.md`](../BENCHMARKS.md) and the raw
samples are in [`bench/results.json`](../bench/results.json).

Bun is faster than oam at several things and the benchmark table says so
plainly — it wins five of the ten rows on the same hardware: `url-parse`,
`http-throughput`, `http-keepalive-latency` (0.06ms against oam's 9.58ms; Node
is at 0.07ms, so oam is far behind both runtimes on that row, not just Bun),
`fs-read` and `crypto-hash`, the last of them by nearly 6x (27.50ms against
157.22ms). HTTP over loopback is oam's weak spot in this run:
`http-throughput` is 1886.79ms against Bun's 29.38ms and Node's 60.46ms. That is
a regression, not where oam has always been -- the previous committed run
measured it at 47.78ms, and `http-keepalive-latency` at 0.25ms -- and the two
rows were re-measured twice with stable medians, on the `+wip` tree above. If raw
single-process throughput is what you are optimising, benchmark Bun. (Node, not
Bun, wins `json-parse`, 45.27ms against oam's 57.81ms and Bun's 70.87ms.)

oam wins where the workload is **spawn-heavy and short-lived**, which is exactly
the MCP sidecar shape: `mcp-cold-start` 51.83ms vs Bun's 148.71ms, `mcp-idle-rss`
35.45MB vs 98.39MB, `mcp-first-call-latency` 0.21ms vs 3.22ms. oam also wins
`cold-start` (30.03ms vs Bun's 45.39ms). A broker that starts a dozen
sidecars pays those costs a dozen times.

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
