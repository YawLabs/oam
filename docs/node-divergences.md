# Node divergences

Where oam knowingly behaves differently from Node, and why.

oam aims to be a drop-in Node replacement for the code people actually run. It is not a
Node fork, so some things differ — a few because oam is younger, a few because copying
Node exactly would mean publishing something untrue. This page is the list. If oam
surprises you, check here first; if the surprise is not here, it is a bug and we want the
report.

**Verified against:** oam 0.8.0 vs Node v22.22.2, on windows-aarch64, with a
suite-level cross-platform sweep on macos-aarch64 and linux-x86_64 (2026-08-05).
That sweep has **not** been re-run since; the version above is the last full pass,
deliberately left as-is rather than bumped to imply one. Individual entries have
moved since — notably the *Builtin export names* section, whose counts are
regenerated from `conformance/surface-gaps.json` (that section carries the date it
was last copied) rather than measured by hand. When a number here disagrees with that
file, the file wins: it is generated and it gates CI.
The Node parity target is v26.13.1 (`.node-version`) since the move to Node v26; it was
v22.23.5 from #492, and v22.22.2 before that. An entry that names the Node it was
measured on means that Node, and the entries that say v22.22.2 or v22.23.5 were measured
before the move and have not all been re-run.
Items marked _(source)_ were read out of oam's implementation rather than executed on
every platform; items marked _(Windows-verified)_ were measured on Windows and that
specific measurement has not been repeated on Linux/macOS.

Related: [CONFORMANCE-NODE.md](../CONFORMANCE-NODE.md) (the Node test-suite scorecard),
[CONFORMANCE.md](../CONFORMANCE.md) (WPT + the Node differential suite),
[SECURITY.md](../SECURITY.md) (the permission model).

## Entry index

Entry numbers do not follow the order the entries appear in, and code comments and other
entries cite them by number ("divergence 16", "entry 38"), so the numbers stay put. This
table maps each number to its heading and the section it sits in. Entries without a
number are cited by their heading.

| # | Entry | Section |
|---|---|---|
| 1 | `process.versions` lists only what oam actually contains | Deliberate divergences |
| 2 | `process.dlopen` exists but cannot load a native addon | Deliberate divergences |
| 3 | Fatal reports end with `oam vX.Y.Z` | Deliberate divergences |
| 4 | `--permission` is opt-in hardening, and the default is unrestricted | Deliberate divergences |
| 5 | `NODE_OPTIONS` is honored for a strict allowlist only | Deliberate divergences |
| 5a | `--max-old-space-size` and `OAM_MAX_HEAP_MB` | Deliberate divergences |
| 6 | `child.pid` is one tick late for IPC children | Deliberate divergences |
| 7 | A typeless `.js` file — FIXED, no longer a divergence | Module loading and the CLI |
| 8 | The `"module"` field is preferred over `"main"` | Module loading and the CLI |
| 9 | `require()` of an ES module -- FIXED, no longer a divergence | Module loading and the CLI |
| 10 | `oam run file.js` needs `--` before script flags | Module loading and the CLI |
| 11 | `oam install` skips lifecycle scripts unless the package is trusted | Module loading and the CLI |
| 12 | JSX runtime retargeting (no longer a divergence) | Module loading and the CLI |
| 13 | `os.constants.errno` — FIXED, no longer a divergence | Platform constant tables |
| 14 | `os.constants.signals` — FIXED by construction, not yet diffed on every host | Platform constant tables |
| 15 | `os.version()` returns the kernel version, not the product name | Platform constant tables |
| 16 | GET/HEAD body writes are dropped, not sent unframed | Module loading and the CLI |
| 17 | `req.end(callback)` and `'finish'` -- FIXED, no longer a divergence | Module loading and the CLI |
| 18 | An unrecognized `stdio` value is treated as `'inherit'`, not rejected | Deliberate divergences |
| 19 | Inherited descriptors above fd 63 are not adopted | Deliberate divergences |
| 20 | `'ipc'` must be the LAST stdio entry, at index 3 or above | Deliberate divergences |
| 21 | `fs.glob` honors option extensions that Node silently ignores | Deliberate divergences |
| 22 | An invalid `napi_ref` is refused, where Node's behavior is undefined | Platform constant tables |
| 23 | `napi_get_last_error_info` reports the real reason, for the calls that record one | Platform constant tables |
| 24 | TypeScript module kind: `.ts`/`.mts` are always ES modules | Module loading and the CLI |
| 25 | Source maps are always on, so `Error.prepareStackTrace` is pre-installed | Module loading and the CLI |
| 26 | `common.hasCrypto` is false, and that is not a crypto gap | Deliberate divergences |
| 27 | `--abort-on-uncaught-exception` is accepted and does nothing | Deliberate divergences |
| 28 | There is no `StreamBase` / `JSStream` layer to expose | Deliberate divergences |
| 29 | `Buffer.allocUnsafe` is always zero-filled | Deliberate divergences |
| 30 | DNS channels: timing details, and what a `Resolver` instance lacks | Platform constant tables |
| 31 | Every `ArrayBufferView` has a buffer, because V8 15 dropped on-heap typed arrays | Deliberate divergences |
| 32 | A decoded `fetch` response drops `content-encoding` and `content-length` | Platform constant tables |
| 33 | On Windows, `setRawMode` edits the console mode it finds instead of writing a fixed one | Deliberate divergences |
| 34 | `tls.TLSSocket` is a `net.Socket` by brand, not by prototype | Narrowed and partial surfaces |
| 35 | `http` and `fetch` to a refused port — FIXED, no longer a divergence (#143) | Narrowed and partial surfaces |
| 36 | `listen(port)` without a host: closed in 0.17.2 | Narrowed and partial surfaces |
| 37 | Name resolution did not pass `AI_ADDRCONFIG` off Windows: closed after 0.18.0 | Narrowed and partial surfaces |
| 38 | `fetch` and `http.request` on oam's own client: what still differs (#143) | Narrowed and partial surfaces |
| 39 | An HTTP server's `req.socket` and the socket its `'connection'` hands out | Narrowed and partial surfaces |
| 40 | The HTTP server's request parser: what still differs | Narrowed and partial surfaces |
| 41 | The HTTP server's timeouts and connection count: what still differs | Narrowed and partial surfaces |
| 42 | TLS servers, `https` servers and `http2.createSecureServer`: what still differs | Narrowed and partial surfaces |
| 43 | `http.request` over an agent's socket: what differs | Narrowed and partial surfaces |
| 44 | `http2.connect`: what differs | Narrowed and partial surfaces |
| 45 | A CommonJS `module` has no `children` or `parent`, and the main module's `id` is its filename | Module loading and the CLI |
| 46 | The HTTP server's response head: what still differs | Narrowed and partial surfaces |
| 47 | `socket.resetAndDestroy()` while `end()` is shutting the socket down | Narrowed and partial surfaces |
| 48 | V8's foreground tasks: run on the isolate's loop since 0.17.2, what still differs | Narrowed and partial surfaces |
| 49 | `node:_http_common` and http over a test double's socket: what still differs | Narrowed and partial surfaces |
| 50 | `net` over a pipe (a Windows named pipe, a Unix domain socket): what differs | Narrowed and partial surfaces |
| 51 | A process warning's trace hint -- FIXED; what still differs about the trace flags | Deliberate divergences |
| 52 | `require()` of an ES module: a CommonJS dependency runs early, and what follows from it | Module loading and the CLI |
| 53 | Windows child windows: no console popup from a console-less oam (`SW_HIDE` is FIXED) | Deliberate divergences |
| 54 | A primitive thrown from an ES module entry: no source frame (the trace hint is FIXED) | Deliberate divergences |
| 55 | An unhandled rejection: oam's own report, and no `'uncaughtException'` for it | Deliberate divergences |
| 56 | `tty.ReadStream` / `tty.WriteStream` are `stream.Duplex` with a `net.Socket` brand (#391) | Narrowed and partial surfaces |
| 57 | A server's `listen()` binds asynchronously: `listening` and `address()` wait for it (#387) | Narrowed and partial surfaces |
| 58 | `worker_threads`: a Worker's options and its fatal exit, what still differs | Narrowed and partial surfaces |
| 59 | Windows: a system error libuv can only call `UNKNOWN` carries its Win32 code as `err.winError` (#442, #450) | Deliberate divergences |
| 60 | `process.abort()`: exit code 134, not an abort | Narrowed and partial surfaces |
| 61 | N-API finalizers run when the addon is next called, and at runtime teardown | Platform constant tables |
| 62 | N-API addon teardown: a late call gets a status, and a duplicate cleanup hook is refused | Platform constant tables |
| 63 | N-API functions: no own `arguments` / `caller`, and a prototype-chain receiver check on class methods | Platform constant tables |
| 64 | `napi_create_buffer_copy` refuses a null source with a non-zero size | Platform constant tables |
| 65 | `spawnSync` after `killSignal`: when the pipes close (Linux, macOS) and when `input` stops (Windows) | Deliberate divergences |
| 66 | Windows: `os.userInfo().username` is the `USERNAME` oam was started with | Platform constant tables |
| 67 | `--no-async-context-frame` is refused: `AsyncLocalStorage` has one implementation | Deliberate divergences |
| 68 | `--process-timeout`: the timeout and its exit code, not node's report of what was running | Narrowed and partial surfaces |
| 69 | One cell of the deferred-tick-batch boundary: a timer armed in a check-phase callback | Narrowed and partial surfaces |
| 70 | Eval option spellings: `--print=src`, `-ep` and an empty `--eval=` | Narrowed and partial surfaces |

---

## The conformance number, qualified

oam passes **439/442 (99.3%)** of the vendored Node core tests it can run on
windows-aarch64, measured at the head of this branch. The macos-aarch64 and
linux-x86_64 figures are re-measured on their own hosts at release time — both
run the same gate, and their pass floors live in
`conformance/vendor/node/manifest.json` under `ratchet.minPassByHost`. Every
platform bottoms out on the same three deliberate failures, each one recorded
below. Read the rate with the denominator in view:

- **The corpus is a subset.** It currently covers `assert`, `buffer`, `events`, `path`,
  `process`, `querystring`, `stream`, `string_decoder`, `timers`, `url`, and `util`. The
  socket- and fixture-heavy modules — `fs`, `net`, `http`, `child_process`, `tls` — are
  not in it yet. They land in later tranches, and the percentage will move when they do.
- **Those are pass/runnable, not pass/total.** Against every vendored file Windows is
  **439/476 (92.2%)**: 22 tests skip themselves at runtime and 12 are unrunnable by the
  harness. `internal/test/binding` — Node's C++ test hooks — now resolves, backed only by
  the members oam can serve honestly, so most of the 12 are tests that reach for a specific
  `internal/*` module or binding member oam has nothing behind (`internal/js_stream_socket`,
  `internal/linkedlist`, `tty_wrap`, `js_stream`, `timers.scheduleTimer`,
  `util.privateSymbols`). (`buffer.fill`, once on that list, is backed by a port of node's
  `Fill` since the node 26 move, and `buffer.arrayBufferAlignedOffset` by a native that reads
  the backing store's address.) The other 2 carry an unsupported `// Flags:` header. Inventing
  any of them to score would be the same fabrication refused for `process.versions`.
- **Most of the runtime skips are not oam gaps at all** — real Node, run against the
  same vendored tree on the same host, skips them identically (the POSIX-only `execve`
  tests on Windows, `styletext` without a TTY, `process-config` without a `config.gypi`).
  Three of the rest skip on `common.hasCrypto`, which is `Boolean(process.versions.openssl)`
  — they are skipped by the refusal to publish an OpenSSL version, not by missing crypto.
  A fourth file used to be counted with them and is not a skip at all: `test-buffer-alloc.js`
  prints the same marker *mid-run* and then finishes its body, so it is scored on its exit
  code like any other test (divergence 26).
- **Windows runs the FEWEST tests of the three platforms**, so its ratio alone is not
  the picture; the POSIX hosts carry larger denominators because they run the POSIX-only
  tests Windows skips. See "POSIX-only gaps" near the end.
- **Every remaining failure on every platform is deliberate** — `process-versions`,
  `internalbinding-allowlist` (which wants `internalBinding('async_wrap')` and 20
  other bindings that are libuv handle classes oam has nothing behind), and
  `buffer-backing-arraybuffer` (which asserts a V8 12 heap layout the V8 oam links no
  longer has — divergence 31). There are no known open correctness bugs in the suite on
  any platform.
  (The denominator in these ratios is pass+fail — the tests that reached a verdict.
  Self-skips are excluded from it and counted separately.)
- **The oracle is exit 0.** Node core tests self-assert; a test "passes" when it runs to
  completion without throwing. That is Node's own bar, but it is a coarser signal than a
  golden-output diff. The [Node differential suite](../CONFORMANCE.md) (byte-identical
  stdout against a live `node`; that file carries its current case count) is the stricter
  check.

Both scorecards are generated, never hand-edited, and regenerated by the CI gate.

---

## Deliberate divergences

Each one is a case where matching Node would mean asserting something false, and these
are not planned to change. A few entries here were filed as divergences and have since
been fixed, or have a part still open; their headings say so (FIXED, not yet fixed), and
they keep their place and number because they are cited by it.

### 1. `process.versions` lists only what oam actually contains

```js
// oam — compat claims, identity, then the REAL dependency tree
{ node: '26.13.1', oam: <oam version>, v8: '15.0.245.89-oam',
  ada, brotli, flate2, h2, hickory, hyper, icu, oxc, reqwest, ring, rustls,
  tokio, unicode, url, zstd }

// Node v26.13.1 — 31 keys
{ node, acorn, ada, amaro, ares, brotli, cldr, icu, libffi, lief, llhttp, merve, modules,
  napi, nbytes, ncrypto, nghttp2, nghttp3, ngtcp2, openssl, simdjson, simdutf, sqlite, tz,
  undici, unicode, uv, uvwasi, v8, zlib, zstd }
```

Node's extra keys are the versions of the C libraries it bundles. oam does not bundle
them — it has no libuv, no OpenSSL, no llhttp, no nghttp2, no ICU build of its own — so
there is no honest version string to print. Publishing `uv: '1.51.0'` for software that
is not in the binary would mislead exactly the code that reads it: feature detection,
CVE scanners, and support tooling that maps a version to a known vulnerability. The
sharpest case is `modules`/`napi`: addon loaders read those to decide a precompiled
`.node` binary can be loaded — oam cannot load those, so the lie converts a package's
working JS fallback into a crash.

What oam publishes instead is its own real dependency tree, under real names: `tokio`
(event loop), `hyper` + `h2` (the HTTP server, and the `fetch` / `http.request` client
since #143), `reqwest` (the `oam install` client), `rustls` + `ring` (TLS/crypto),
`hickory` (DNS), `flate2` + `brotli` (compression), `oxc` (JS/TS parser), `url`
(WHATWG URL). `reqwest` stays listed because `oam install` still links it; `fetch` no
longer goes through it. The versions are read from `Cargo.lock` at build time
(`crates/oam_engine/build.rs`) — a missing or version-ambiguous crate fails the build,
so the published numbers can never drift from what is linked. `brotli` appears in both
lists and means the same thing in both: the brotli implementation genuinely in the
binary. An e2e test asserts both directions: real keys present and version-shaped,
Node-only dependency names provably absent.

`ada` IS published, and it is the one Node dependency name that was withheld
by mistake rather than by principle: oam parses every URL with ada — the same
C++ WHATWG parser Node reports under this key, doing the same job
(`ada_url::Url::parse`, `crates/oam_engine/src/node_ops.rs`). The version is the
vendored C++ ada read from the pinned `ada-url` crate's own `deps/ada.h` at
build time, NOT the Rust binding crate's version, which moves independently and
would put a number under a Node-owned name that means something else. oam's ada
is the same as the one Node v26.13.1 bundles: `4.0.0`.

`zstd` IS published for the same reason: `node:zlib`'s zstd engine is libzstd itself,
the C library Node links (`crates/oam_core/src/zstd.rs`, through the `zstd-safe`
binding). The version is the vendored libzstd's, read from the pinned `zstd-sys`
crate's own `zstd/lib/zstd.h` at build time, not either binding crate's version. It is
the same libzstd as Node v26.13.1's: `1.5.7`.

`icu` and `unicode` ARE published, because V8's bundled ICU is real: the values are
published at build time by the binding crate, `oam_v8`, whose build script reads
`U_ICU_VERSION` / `U_UNICODE_VERSION` from the ICU headers of the checkout the linked
V8 static library is built from (`77.1`, `16.0`) and hands them to oam's build script
as `links` metadata (`DEP_OAM_V8_ICU_VERSION` / `DEP_OAM_V8_UNICODE_VERSION`). A
checkout without those headers, or a missing value, fails the build instead of
publishing a guessed number. `cldr` and `tz`
stay absent: those versions live in ICU *data* the binding exposes no version for, so
there is nothing to verify them against, and an unverifiable version string is a
fabrication like any other.

`v8` is V8's own version string (`v8::VERSION_STRING`), embedder suffix included:
**`15.0.245.89-oam`**. The suffix names who built the static library. oam's binding crate
is `oam_v8` ([YawLabs/oam_v8](https://github.com/YawLabs/oam_v8)), oam's fork of rusty_v8,
and the library oam links is that fork's own release build — V8 15.0.245.89, i.e. upstream
15.0.245.2 plus the 180 upstream backports V8 landed on its 15.0 branch since (with the
same four embedder patches rusty_v8 applies), built by YawLabs from those sources and
byte-pinned in `.cargo/rusty_v8-assets.sha256` — so `-oam` is the
true answer. (Through oam 0.22 it was `15.0.245.2-rusty`: the upstream rusty_v8 v150.0.0
prebuilt.) `v8.cachedDataVersionTag()`, derived from the version string, changed with it.

`process.version` reports the parity target pinned in `.node-version` (**`v26.13.1`**,
with `process.release.lts` `'Lithium'`, generated by `crates/oam_engine/build.rs`) —
the Node release oam's conformance suites are held to, not a Node build you have installed. Packages feature-detect on it, so it has to be a
real Node version; treat it as a compatibility claim, not an identity.

`node:process`'s `test-process-versions.js` fails for this reason, on purpose. It is one
of the three deliberate failures in every platform's scorecard (see *Known failures in
the vendored suite* near the end).

### 2. `process.dlopen` exists but cannot load a native addon

`process.dlopen` is present and throws Node's exact error shape — a plain `Error` with
`code: 'ERR_DLOPEN_FAILED'`, and the filename concatenated into the message rather than
passed to a format string. Byte-identical to Node for a missing file.

What it will not do is load the addon. Native `.node` support is a separate subsystem,
**off by default**, behind `OAM_ENABLE_NATIVE_ADDONS=1`:

```
cannot load native addon <file>: native .node addons are disabled by default
(a Node-built addon can deadlock the loader). Set OAM_ENABLE_NATIVE_ADDONS=1
to enable oam's N-API support (alpha).
```

The default is off for a specific reason. An addon compiled against `node.exe` can
deadlock the OS loader when opened inside oam — its load-time static initializers run
under the loader lock and call back into a host that is not Node. That hang happens
before any oam code runs, so it is unkillable and undiagnosable. A clean, catchable
throw instead lets the universal `try { require(native) } catch { pure-JS fallback }`
pattern do its job (`ssh2`/`cpu-features`, `bufferutil`, `bcrypt`, and friends all use
it). Turning the flag on enables oam's own N-API implementation, which is alpha and
covers the value/property/function/error core.

The env var is the *runtime* switch. There is also a *compile-time* one: the `napi`
cargo feature, on by default. A binary built with `--no-default-features` does not
compile the N-API layer at all and exports no `napi_*` ABI, so no addon can resolve
against it under any setting. Such a build reports a distinct code so the message never
suggests an env var that would not help:

```
cannot load native addon <file>: this build of oam has no N-API support -- it was
compiled without the `napi` cargo feature. Rebuild with the default features (or
`--features napi`).
```

It is still a catchable throw, so the `try { require(native) } catch { fallback }`
pattern behaves identically. `--allow-addons` is rejected at startup in such a build
rather than silently granting a permission nothing can use.

### 3. Fatal reports end with `oam vX.Y.Z`

An uncaught exception prints in Node's format — source frame, caret, blank line, stack,
then the own-property block — and closes with oam's banner where Node closes with its own:

```
/path/fatal.js:3
throw e;
^

Error: boom
    at Object.<anonymous> (/path/fatal.js:1:11) {
  code: 'MYCODE'
}

oam v0.8.0          <- Node prints "Node.js v22.22.2"
```

The banner names the runtime that produced the crash. A report claiming `Node.js` when
oam threw would send whoever reads it to the wrong issue tracker. Everything above the
banner is Node's layout deliberately, because that is what log scrapers and CI matchers
grep for — including the `^Error:` line.

One related difference: oam's stack has no `node:internal/modules/...` frames after your
code, because oam has no such internal modules. Your frames are the same; Node's plumbing
frames are absent.

### 4. `--permission` is opt-in hardening, and the default is unrestricted

Without `--permission`, oam has the same authority as `node`: full access to the machine.
That is the documented default, not an oversight.

With `--permission`, filesystem read, filesystem write, network, and environment access
are denied unless granted, enforced in the native ops rather than in JavaScript, so
monkey-patching `fs` does not route around it. Denials throw Node's `ERR_ACCESS_DENIED`
carrying `permission` and `resource`, with node's message naming the flag that grants the
scope ("Access to this API has been restricted. Use --allow-fs-read to manage
permissions."); a denial of oam's own net or environment scope names `--allow-net` or
`--allow-env` in the same form.

Differences from Node's model:

- **Node's grant flags are implemented**: `--allow-fs-read=`, `--allow-fs-write=`,
  `--allow-child-process`, `--allow-worker` and `--allow-addons`. `*` grants everything,
  and they round-trip through `process.execArgv`. A list flag given more than once
  grants every value, from the command line and `NODE_OPTIONS` alike, as in Node. An fs
  entry with a `*` in it is read as Node reads it: what precedes the first `*` is a prefix,
  so `dir/*` (and `dir\*` on Windows) grants `dir` and everything under it, `dir*` also
  `dir-other`, and `/*` the whole root. **One difference: a value is a comma-separated
  allow-list.** `--allow-fs-read=/a,/b` grants `/a` and `/b` in oam; Node v22 takes the
  value as the single path `/a,/b`, so it grants neither, and when that is the flag's only
  value it prints `Warning: The --allow-fs-read CLI flag has changed. Passing a
  comma-separated list of paths is no longer valid.` oam keeps the list form it has always
  documented; give each path its own flag to write a command line both runtimes read the
  same way. `process.execve` is gated on the ChildProcess permission, since
  replacing the process image hands control to a binary this permission set does not
  describe.
- **oam adds two grants Node does not have**: `--allow-net[=list]` and
  `--allow-env[=list]`, in the Deno spelling — bare grants everything, `=a,b` grants a
  list. They exist because the environment is the primary secrets carrier in the
  workloads oam targets (agent sandboxes; MCP servers whose entire authentication is a
  `DATABASE_URL`), and a model that gates the filesystem but not the environment does not
  address the realistic threat of a dependency reading `process.env`. Node's permission
  model has no equivalent, so **`process.execArgv` can carry a token real `node`
  rejects**: a script that re-spawns itself from `execArgv` under `node` fails with a
  bad-option error. That is the cost of the grant, and it is deliberate. Both take their
  list with `=`, not a space; the space form is rejected with a hint rather than being
  read as the script path.
- **`--allow-net` is checked on every host an HTTP request reaches**, not only the one
  the script named. `fetch` and `undici.request` run on oam's HTTP client, which follows
  redirects itself (entry 38), and each hop's host and port are checked against the grant before it
  is dialled, before a `connect.lookup` hook is asked to resolve it, and whether or not
  the request goes through an environment proxy (the destination is checked, not the
  proxy). A refused hop is never contacted, and the request fails with the same
  `ERR_ACCESS_DENIED` error a direct request to that host gets -- not wrapped in
  `TypeError: fetch failed`, so `err.code` and `err.resource` read the same whichever hop
  was refused. Up to 0.16.1 only the initial URL was checked, and a granted host's
  redirect reached any host. `http.request` and `https.request`, which followed redirects
  on the same client up to 0.16.2, follow none now, as in Node; on oam's own client they
  are checked like `fetch`, and emit a refusal as `'error'`. What these requests -- and
  `new WebSocket()` -- compare is `host:port`, as `net.connect` does: the URL's host as
  the URL parser normalises it, and the port the hop is dialled on, the URL's own or the
  scheme's default (80 for `http:` / `ws:`, 443 for `https:` / `wss:`). `LOCALHOST`,
  `%6c%6fcalhost` and `0x7f.1` are checked as `localhost`, `localhost` and `127.0.0.1`,
  and an IPv6 literal as `[::1]` (so a grant names it in brackets, `[::1]` or
  `[::1]:8080`). A trailing dot is not dropped, so `localhost.` is refused under
  `--allow-net=localhost`. An entry without a port admits the host on every port; a
  port-scoped entry admits its own port alone, so `--allow-net=example.com:443` admits
  `https://example.com/` and refuses `http://example.com/` and a redirect to
  `example.com:8443`. A refusal's `resource` names `host:port` (`"example.com:80"`).
  Up to 0.17.1 these requests were checked on the host alone: a port-scoped entry
  admitted `net.connect` and `tls.connect` to its port but no HTTP request or WebSocket
  at all, and a refusal named the bare host. An `http.request` / `https.request` that
  goes over an agent's socket (entry 43) is a `net.connect` / `tls.connect` and is
  checked as one. One spelling still differs between the two families: a raw socket to
  an IPv6 address is checked unbracketed (`net.connect(8080, '::1')` asks about
  `::1:8080`, as the next bullet says), an HTTP request bracketed (`[::1]:8080`). So
  `[::1]` and `[::1]:8080` admit `fetch('http://[::1]:8080/')` but not that
  `net.connect`, which only the entry `::1:8080` admits, and that entry admits no fetch.
- **A `lookup` hook's answers are checked too.** A `lookup` option or a replaced
  `dns.lookup` decides which addresses a granted name is dialled at, so for `net.connect`,
  `tls.connect` and a request over an agent's socket every address it answers is checked
  as a connection to that address would be (`addr:port`, the address as the hook spelled
  it, IPv6 unbracketed as `net.connect(port, '::1')` builds it): `--allow-net=granted.test`
  plus a hook answering `127.0.0.1` is refused with `ERR_ACCESS_DENIED` before anything is
  dialled, and `--allow-net=granted.test,127.0.0.1` allows it. oam's own resolver keeps a
  hostname grant working: its answer is handed to the connection as a one-shot ticket,
  never as addresses JS could substitute. A fetch's `connect.lookup` answers follow the
  fetch rule (entry 38: bracketed, on the hop's port). The name itself is checked before it is
  looked up, so a refused name is never resolved.
- **A relative path is checked where it points, as in Node.** A path with no root is
  resolved against the cwd of the moment before it is matched (so `process.chdir` moves
  it), and a relative grant (`--allow-fs-write=.`, `=../out`) against the cwd at startup.
  Up to 0.17.1 oam matched the raw string, so `writeFileSync("out.txt")`, `mkdirSync("d")`
  and `mkdtempSync("tmp-")` were refused under a grant of the cwd that Node honours. The
  denial's `resource` is the path the op hands the OS, as Node's is: on Windows the
  resolved, `\\?\`-prefixed path (`writeFileSync("wf-y")` names `\\?\C:\work\wf-y`, a
  rooted `\x` names `\\?\C:\x`, a UNC path `\\?\UNC\srv\sh\x`), and `mkdtempSync` the
  template as passed (measured against v22.22.2). Up to 0.17.1 oam named the path as the
  script passed it.
- **On Windows an fs path is matched as node's resolve leaves it.** Names compare
  case-sensitively, as in Node (`c:\box\f` and `C:\BOX\f` are outside a grant of
  `C:\box`); a trailing dot or space is part of the name (`allowed.\x` is not inside
  `allowed`); a grant of `\` or `/` is the root of the cwd's drive; and a UNC path
  `\\srv\sh\x` is never the rooted `\srv\sh\x`. oam is stricter than Node in three
  corners, each refused where Node v22.22.2 admits it: a `\\.\` path is matched by no
  grant (Node matches it, prefix and all, against a grant spelled `\\.\...`); the
  volume `\\?\C:` (what `\\?\C:\` resolves to) is not inside a grant of `C:\`; and a
  path spelt with the NT prefix `\??\` (`\??\D:\x`, `\??\UNC\srv\sh\x`), which the OS
  opens as an NT path on another drive, share or device, is matched by no grant where it
  is judged as given -- the `mkdtemp` template, a pipe path, and the child, worker and
  addon lists -- while Node resolves it to the rooted `C:\??\...` and admits it under a
  grant of `C:\`. An fs op on such a path is unaffected: it opens the literal
  `\\?\C:\??\...`, as Node's does. One
  corner is the other way: a grant of a UNC path (`--allow-fs-read=\\srv\sh`) admits ops
  on `\\srv\sh\x`, which `process.permission.has` reports granted but Node's ops refuse.
- **A denied environment read is silent; every other denial throws.** Filesystem,
  network and child-process denials throw `ERR_ACCESS_DENIED` as described above. A
  variable denied by `--allow-env` is instead simply absent from `process.env` and reads
  as `undefined`. `process.env` is a snapshot taken at first access with no per-property
  hook to throw from, and an exception would leak the names of variables the script is
  not permitted to see. Worth knowing: under a too-narrow `--allow-env` a program fails
  later, wherever it uses the missing value, rather than at the point of denial.
- **A child's environment is built from `process.env`, so `--allow-env` shapes it too.**
  As in Node, a spawn without an `env` option hands the child `process.env`, and an
  explicit `env` is the child's whole environment, passed as given (`child_process` needs
  `--allow-child-process` in both runtimes). Under a list `--allow-env`, `process.env` holds
  only the granted variables, so a child started without `env` gets only those. The
  variables libuv adds to a Windows child whose environment lacks them (`PATH`,
  `SYSTEMROOT`, `TEMP` and the rest of its list) are taken from `process.env` as well,
  where Node takes them from the live environment: a variable the grant leaves out is not
  added. So under `--allow-env=API_KEY` a Windows child gets no `PATH` or `SYSTEMROOT`
  unless the grant names them or the script puts them into `env` itself, and a program
  that needs them (Winsock fails to start without `SYSTEMROOT`) has to be granted them.
  Node has no environment grant, so it has no counterpart to this; without `--permission`,
  or with bare `--allow-env`, the two runtimes build the same environment.
  A `worker_threads` Worker follows the same rule: without `env` it starts with a copy of
  its creator's `process.env` (so only granted variables), with an object `env` it has
  exactly that object's entries, passed as given, and with `SHARE_ENV` it shares its
  creator's `process.env`. Two differences without `--permission` too, both for a worker
  with its own `process.env` (made without `env`, or with an object): the values libuv's
  additions to a Windows child are read from are the ones its creator's environment had
  when the worker was made, and so is the `HOME` (`USERPROFILE` on Windows) its
  `os.homedir()` reads -- not its own `process.env`, and not the environment as it is at
  the call. Node reads the live environment at the spawn and at the call, so a change the
  creator makes later reaches that child, and moves that `os.homedir()`, in Node only. A
  `SHARE_ENV` worker whose shared store is the real environment -- shared by the main
  thread, directly or through other `SHARE_ENV` workers -- reads that store, live, for
  both, as Node does. A `SHARE_ENV` worker made by a worker with its own `process.env`
  shares that worker's object, which is not the real environment: it reads both from the
  values the real environment had when its creator was made (its creator's own snapshot),
  never from the store it shares, so the same later-change difference applies to it.
- **`os.tmpdir()` and `os.homedir()` read a variable the grant hides as unset.** Under an
  `--allow-env` that leaves out any of `TMPDIR`, `TMP`, `TEMP`, `HOME`, `USERPROFILE`,
  `SystemRoot` or `windir`, `os.tmpdir()` and `os.homedir()` read each name it leaves out as
  unset, in every thread, and answer as Node does with that variable unset. `os.tmpdir()`
  is the next variable the grant allows and the environment sets, in Node's order (`TMPDIR`,
  `TMP`, `TEMP` on POSIX; `TEMP`, `TMP`, then `SystemRoot` or `windir` + `\temp` on
  Windows). With `TMPDIR`, `TMP` and `TEMP` all hidden or unset it is `/tmp` on POSIX. On
  Windows, with `TEMP`, `TMP`, `SystemRoot` and `windir` all hidden or unset and the grant
  hiding `SystemRoot` or `windir`, it is the Windows directory the OS reports + `\temp`,
  not the `undefined\temp` Node gives when those variables really are unset; when the grant
  hides neither of those two (the program deleted them) oam gives `undefined\temp` too.
  `os.homedir()` with `HOME` (`USERPROFILE` on Windows) hidden is the account's own
  directory: the passwd record of the effective uid on POSIX, and on Windows the profile
  directory `GetUserProfileDirectoryW` reports for the process token, as libuv's is with the
  variable unset. `os.userInfo().homedir` is that same account directory with or without a
  grant, as in Node. One Windows field does not follow the grant at all:
  `os.userInfo().username` is the `USERNAME` oam was started with, whatever the grant hides
  (entry 66). Node's permission model has no environment permission, so Node reads the real
  values, and under such a grant the two runtimes can name different directories: a run
  started with `TMPDIR=/scratch` gets `/scratch` from Node and `/tmp` from oam. Grant the
  names (`--allow-env=TMPDIR,HOME`) to have oam read them. With a grant that covers them,
  or without `--permission`, the two runtimes agree.
- **`process.permission` is not implemented.** Node exposes `process.permission.has()`
  for runtime introspection; in oam it is `undefined` with or without the flag.

It is a permission model, not an isolate escape boundary — it gates host operations, and
it is not a defence against a V8 exploit. [SECURITY.md](../SECURITY.md) has the full
statement, including what is and is not in scope for a vulnerability report.

### 5. `NODE_OPTIONS` is honored for a strict allowlist only

oam reads `NODE_OPTIONS` and folds it in under argv, so an explicit command-line flag
still wins. Only these tokens are accepted:

```
--pending-deprecation   --enable-source-maps   --no-enable-source-maps
--no-warnings   --no-deprecation   --expose-gc
--trace-warnings   --trace-deprecation   --throw-deprecation   --trace-uncaught
--disable-warning[=]    --redirect-warnings[=]
--max-http-header-size[=]   --max-old-space-size[=]   --insecure-http-parser
--trace-require-module[=]   --v8-pool-size[=]   --dns-result-order[=]
--tls-min-v1.0  --tls-min-v1.1  --tls-min-v1.2  --tls-min-v1.3  --tls-max-v1.2  --tls-max-v1.3
--permission   --allow-fs-read=   --allow-fs-write=   --allow-net[=]   --allow-env[=]
--allow-child-process   --allow-worker   --allow-addons
```

Everything else in the variable is **ignored, not rejected** — `NODE_OPTIONS` is usually
set globally in a shell profile and legitimately carries flags oam has no opinion on, so
an unknown token must not brick every `oam` invocation on the machine. For the same reason
an allowlisted flag with a value node refuses -- `--trace-require-module=bogus`, an empty
`--max-http-header-size=` -- is ignored there, where node exits 9 (`node: invalid value
for --trace-require-module`); on the command line oam refuses it with exit 9 as node does.

Three allowlisted cases are refused from the variable as node refuses them, rather than
ignored: `--tls-min-v1.3` together with `--tls-max-v1.2` exits 9 (`either --tls-min-v1.3
or --tls-max-v1.2 can be used, not both`), a `--dns-result-order` with no value exits 9
(`--dns-result-order requires an argument`), and a `--dns-result-order` value node does
not know dies of the same `TypeError` at startup, exit 1.

The exclusions are the point: nothing that **executes code** is accepted from the
environment. `-e` / `--eval` / `-p` / `--input-type` / `--env-file` are all ignored there,
even though oam accepts them on the command line. An environment variable is a much
weaker trust boundary than an argv the user typed, and `NODE_OPTIONS="-e ..."` in an
inherited environment is arbitrary code execution.

Two things on the list are worth knowing about, because the variable is not only a set of
harmless toggles:

- **The permission flags are accepted, as they are in node's `NODE_OPTIONS`.** That is
  how a child process started under `--permission` inherits the model: the parent copies
  its permission flags into the child's `NODE_OPTIONS`. It follows that the variable can
  turn the model on, and that a grant in it **adds to** the command line's — with
  `NODE_OPTIONS=--allow-fs-read=*` in the environment, `oam --permission
  --allow-fs-read=/a app.js` reads everywhere (divergence 4, on list flags given more
  than once). Under `--permission` the environment a process is launched from is part of
  its policy; clear or set `NODE_OPTIONS` yourself when launching code whose grants matter.
- **`--redirect-warnings=<file>` names a file that warnings are written to**, as in node.
  It is the one accepted token that takes a path.

```
$ NODE_OPTIONS="-e console.log('PWNED')" oam -p "'ok'"
ok
```

Consistent with Node, `NODE_OPTIONS`-sourced flags are excluded from `process.execArgv`.

### 5a. `--max-old-space-size` and `OAM_MAX_HEAP_MB`

Node's `--max-old-space-size=N` is accepted on the command line and in `NODE_OPTIONS`,
and sets the same V8 heap cap as oam's own `OAM_MAX_HEAP_MB` knob: same OOM banner,
same cgroup-aware default when neither is given. Precedence is argv, then
`NODE_OPTIONS`, then `OAM_MAX_HEAP_MB`; when the flag gives a usable value (a positive
whole number of megabytes) the variable is not read. The flag is handed to the engine
directly, not written into the environment, so `process.env` and a spawned child
process see `OAM_MAX_HEAP_MB` only if the user set it. A spawned child of
`oam --max-old-space-size=N` runs on its own default cap, as a `node` child of
`node --max-old-space-size=N` does; the argv flag round-trips through
`process.execArgv`, so a `fork()` child inherits it, as in node. A cap from
`NODE_OPTIONS` reaches every child through `NODE_OPTIONS` itself, as in node.

The `OAM-RT-OOM` banner names where the cap came from: `set by --max-old-space-size`,
`set by NODE_OPTIONS --max-old-space-size`, `set by OAM_MAX_HEAP_MB`, the default, or the
container limit. A cap derived from the container limit reads `derived from the container
memory limit; raise it with --max-old-space-size or OAM_MAX_HEAP_MB`, since either one
replaces it.

The value is checked when the flag is read, with node's messages and exit codes
(measured on v22.22.2), from argv and `NODE_OPTIONS` alike:

- Not a whole number (`abc`, `512m`, `1.5`, `0x10`), or no value at all: exit 9 with
  `Error: illegal value for flag --max-old-space-size=abc of type size_t`,
  `Try --help for options` and `<argv[0]>: bad option: --max-old-space-size=abc` (the bare
  `--max-old-space-size` when the value is missing or spaced). node then lists five of
  its own internal V8 flags as bad options too, and on the command line a dash-led
  token it does not know after the spaced form (`--max-old-space-size -abc`) as one
  more; oam does not.
- Negative, or `9223372036854775808` (2^63) and up: V8's `Error: Value for flag ... is out of
  bounds [0-18446744073709551615]` and `Try --help for options`, then the run goes on
  without that value (exit 0).
- `0` and an empty `=`: node's "use the default". They request no cap, so an
  `OAM_MAX_HEAP_MB` the user set stays in force, and argv's `=0` puts aside a cap from
  `NODE_OPTIONS`, as node's does.

One divergence is kept on purpose: oam also takes the spaced form
`--max-old-space-size N`, which node never reads (v22.22.2 takes `N` as the script and
exits 9 with `illegal value`, from argv and `NODE_OPTIONS` alike). In `NODE_OPTIONS` a
spaced value that is not one of node's `NODE_OPTIONS` flags (`--max-old-space-size -5`,
`-abc`, `--bogus`) is node's `-5 is not allowed in NODE_OPTIONS`, exit 9. oam knows only
the `NODE_OPTIONS` flags it reads itself, so after the spaced form a node flag it does
not read (`--inspect`, `--title=x`) draws that "not allowed" line where node prints
`illegal value`; the exit code, 9, is the same.

`OAM_MAX_HEAP_MB` itself keeps its own rule: a value that is not a positive whole
number draws one warning naming the variable and the default cap is kept.

A cap under 16 MB is raised to 16 MB, from the flag (argv or `NODE_OPTIONS`) and
`OAM_MAX_HEAP_MB` alike, and the run goes on. The cap bounds V8's old generation, and
oam's startup snapshot needs about 7 MB of it before any code runs (a booted oam holds
about 6.7 MB of live heap where node v22.22.2 holds about 3.1 MB). Below that, V8 used to
abort with `Fatal JavaScript out of memory: GC during deserialization` (exit 3); 16 MB
is about twice the boot heap. node takes the small value as given and starts from 4 MB
up, because its startup heap fits (at 1 to 3 MB node dies of its own heap OOM). So for a
cap under 16 MB `heap_size_limit` reports the same limit as `--max-old-space-size=16`, and
an `OAM-RT-OOM` banner reads
`(set by --max-old-space-size to 5 MB, raised to oam's 16 MB minimum)`.

`heap_size_limit` also differs above the minimum. node adds about 48 MB of young
generation to the cap (`--max-old-space-size=64` reports 112 MB); oam sizes its young
generation from the cap, so the same flag reports about 70 MB.

This closes a gap where Dockerfiles and k8s manifests that set
`NODE_OPTIONS=--max-old-space-size=...` to fit the heap under a memory limit would
silently have their cap ignored (oam kept its default instead).

The cap is per isolate. The main thread, each `worker_threads` Worker and each
`oam.fork()` isolate gets the whole of it, whether it came from the flag, the variable
or the container-derived default (75% of the cgroup memory limit). It bounds one heap,
not the process: under a container limit, a program whose workers fill their heaps as
well can exceed the limit in total and be ended by the kernel (exit 137, no OOM banner)
before any one isolate reaches its cap. Such a program should set the cap to a
per-isolate figure that fits its worker count.

The container-derived default applies only when 75% of the limit is at least 128 MB and
under 8192 MB, which is a limit from about 171 MiB to about 10.7 GiB. Above that band the
built-in 8192 MB default is already the smaller figure. Below it the limit is not used and
the default stays 8192 MB: oam does not derive a cap it might not be able to start under.
A container with a limit that small therefore has to set `--max-old-space-size` or
`OAM_MAX_HEAP_MB` itself; without one the kernel ends the process at the limit (exit 137)
and no `OAM-RT-OOM` banner is printed.

oam's built-in default is 8192 MB where node's is 4096 MB, and that mismatch is
deliberate. V8 clamps its memory-derived default to a fixed 4 GiB on 64-bit hosts, so node
stops at 4096 MB on every host with 8 GiB of RAM or more; oam shipped the same figure
until it started skewing toward the workloads it specializes in -- bundlers, transpilers,
code generators, anything that holds a whole project's module graph or AST in memory --
which are exactly the programs that meet 4096 MB. 8 GiB is reachable here (measured: 4865
MB of live JS objects at an 8192 cap; this build has V8's pointer compression off, so its
~4 GiB pointer-compression cage limit does not apply). The cost is real and per isolate:
a higher cap does not commit memory (startup RSS is flat at about 35 MB whether the cap is
4096, 8192 or 16384), but a program that fills the heap can grow RSS toward the cap, and
on a host with less RAM than the cap and no usable cgroup limit the kernel's OOM killer
ends the process with no banner. A process running N workers can reach N times the cap,
so a memory-limited deployment should set `OAM_MAX_HEAP_MB` to a per-isolate figure.
`--max-old-space-size` and `OAM_MAX_HEAP_MB` move the cap in either direction from here.

### 6. `child.pid` is one tick late for IPC children

```js
spawn(exe, args, { stdio: 'ignore' }).pid              // number, synchronously (same as Node)
spawn(exe, args, { stdio: [...,'ipc'] }).pid           // null in oam; number in Node
fork(module).pid                                       // null in oam; number in Node
spawn(exe, args, { stdio: [...,'pipe','ipc'] }).stdio[3]  // null in oam; stream in Node
```

The value arrives on the next tick and is correct from then on. The IPC channel has to
bind before the child handle is complete, and oam does that asynchronously. If you read
`.pid` immediately after `fork()` — process supervisors and test harnesses do — read it
from a `setImmediate`, or from the `'spawn'` event, which is what Node's own docs
recommend anyway.

The same one-tick lateness applies to `child.stdio[n]` when the child has BOTH an `'ipc'`
slot and numbered fds above 2: the streams exist from the `'spawn'` event onward. Without
an `'ipc'` slot there is nothing to bind, so the extra fds are populated synchronously
exactly as Node does.

The channel itself is a loopback TCP connection the child opens to its parent, where
Node's is a descriptor the child inherits. The parent gives each child a random token
in its environment (`OAM_FORK_IPC_PORT=<port>:<token>`, removed from the child's
`process.env` at startup) and takes as the channel only the connection that presents it,
so the channel is the one between the parent and the child it started. Both ends must
therefore be an oam that knows the handshake: a child running an older oam does not
present a token and its channel never attaches (`'message'` and `send()` stay pending).
The connection is made when the child first listens for `'message'` or `'disconnect'`,
or calls `process.send()`; as under Node, it keeps the child alive only while one of
those two events is listened for.

The parent reads the channel to the child's end, and the child closes it in order before
any exit (a `process.send()` made before the connection was up is sent on a blocking
connection at exit): every message sent is written out and the write side is shut down;
the child gives the parent up to 500 ms to read to the end and close; then it discards
whatever the parent sent that it has not read, and closes, which returns once the parent's
kernel has acknowledged everything. So what a child sends just before it exits is
delivered (`conformance/cases/644-child-ipc-read-to-end.mjs`), and the exit waits for the
message to be in the parent's kernel, not for the parent to read it: against a parent that
blocks its own event loop, a child that sent a small message is gone within the block, as
Node's is. A child killed by a signal closes nothing in order.

The parent emits `'exit'` once the channel has been read to the child's end -- for at
most a second after the exit is collected -- so `'disconnect'` comes before `'exit'` and
`'close'`, and is emitted once. Node's `'close'` follows `'disconnect'` too, but its
`'exit'` can come ahead of the child's last messages when the parent's loop was blocked
meanwhile (measured: `exit, message, disconnect, close`); oam's order is `message,
disconnect, exit, close`. The bound is for a channel that is not the child's own: one made
by a process the child passed `OAM_FORK_IPC_PORT` on to (a launcher that starts oam and
exits without waiting). The child's exit does not close that channel, and the process
holding it may keep it open as long as it lives; `'exit'` then comes a second after the
child's exit, as Node's comes when the child exits, and `'close'` waits for
`'disconnect'`, as Node's does.

What differs:

- **How much a child can leave behind and go.** Node's child stays until the parent reads
  whatever does not fit the pipe (measured on Windows: it is gone after 60 kB, and stays
  after 200 kB). oam's limit is the loopback connection's buffering. Windows takes a
  message of any size at once (64 MB measured), so the child goes; Linux holds back what
  exceeds the socket buffers (of 3 MB sent to a parent that is not reading, 1.3-1.5 MB was
  still queued), so the child stays until the parent reads, as Node's does. macOS has not
  been measured.
- **A parent that writes to a child that is gone, before reading** gets what Node's gets:
  the child's last messages are delivered, and the `send()` fails with
  `ErrnoException(EPIPE, 'write')`, to its callback or as the child's `'error'` (measured
  on Windows, 10 bytes to 3 MB, with the parent's loop stalled 2 s after the child's last
  message). A write to a TCP connection whose other end is closed is answered with a
  reset, and on Windows a reset discards what the receiver has not read yet, so before
  each write on the channel the parent takes off the socket whatever has already arrived,
  without waiting (`tcpReadAhead`), and a write after the child's end-of-stream is not
  made at all. Two edges remain: a read-ahead skips a moment when the channel's own read
  is in flight (that read is then taking the data off the socket itself), and it holds at
  most 64 MB. And the order of events after that `EPIPE` is oam's usual `message,
  disconnect, exit, close`, where Node v22.22.2 emitted `exit, message, close` for the
  10-byte case. For the large messages Node's child is still alive when the parent writes
  (the message does not fit its pipe), so Node's `send()` succeeds there.
- **`process.send(big); process.exit()` against a parent that is not reading** delivers the
  message, where Node's child exits and the message is lost (measured on Windows, 200 kB
  and 3 MB).
- The parent's `subprocess.disconnect()` on a channel that is already closed does nothing,
  where Node emits `ERR_IPC_DISCONNECTED` as an `'error'`. (A child's second
  `process.disconnect()` emits it, as Node does.)

### 19. Inherited descriptors above fd 63 are not adopted

```js
// parent (either runtime), child on oam:
spawn(oam, [script], { stdio: ['ignore','pipe','pipe','pipe','pipe'] })
// inside the child:
fs.writeSync(4, 'hi')   // works — the inherited descriptor is adopted on use
fs.writeSync(200, 'hi') // throws EBADF; Node would write
```

oam both **spawns** extra-fd children (the CDP pipe transport Playwright and Puppeteer
ride on) and **is** one: a descriptor the parent handed us is adopted into the registry
the first time an `fs` call names it, so `readSync(3, …)` / `writeSync(4, …)` behave as
they do on Node, and `closeSync(4)` closes the *parent's* descriptor so the peer sees
EOF rather than hanging.

The adoption window is fds **3 through 63**: those are the numbers oam probes at startup
to record what the parent handed it. A parent passing a descriptor at 64 or above is
outside that contract and gets `EBADF`; nothing real goes near it (the CDP convention
uses 3 and 4).

oam's own descriptors are entries of a descriptor table rather than OS fds, numbered as
a POSIX table numbers them: an open takes the lowest free number from 3 up and a close
gives it back. A number the parent's descriptor holds is passed over until that
descriptor is closed, so the two cannot collide — with 3 and 4 inherited the first file
a program opens is 5, as on Node, and after `closeSync(4)` the next open is 4. On
Windows the numbers match Node's exactly. On unix Node's fds are the kernel's, so its
first file lands above the descriptors its event loop already holds, where
oam's is 3; both hand out consecutive numbers and reuse the lowest closed one. The table
is per isolate: a worker's fd 3 and the main thread's are different files, where Node
has one table per process.

The same window bounds what oam keeps out of its own children. Like node's startup
(`uv_disable_stdio_inheritance`), oam makes the descriptors it was born holding
non-inheritable before anything runs — on Windows the std handles and each CRT fd the parent
passed, on unix `FD_CLOEXEC` on fds 3 and up — but it finds them with the same 3-63 probe, so a
descriptor a parent passes at 64 or above stays inheritable and every child oam starts gets a
copy. node on Windows walks every CRT fd the parent passed; on unix libuv (`src/unix/core.c`)
tries fds 0-15 and then goes on until the first fd it cannot flag. The unix half has its own
test, `child_does_not_hold_an_inherited_fd_4` in `crates/oam_cli/tests/stdio_inheritance_fds.rs`:
it is compiled on unix only (`#[cfg(unix)]`), is not ignored, and so runs with the workspace
tests (`cargo test --workspace`) wherever those run on a unix host, the macOS and Linux
release legs included.

### 18. An unrecognized `stdio` value is treated as `'inherit'`, not rejected

```js
spawn(exe, args, { stdio: ['ignore', logFd, logFd] })   // same as Node
spawn(exe, args, { stdio: ['ignore', 1, 2] })           // same as Node
spawn(exe, args, { stdio: 'inhert' })                   // typo
//   Node: throws ERR_INVALID_ARG_VALUE.
//    oam: runs, with the child inheriting this process's stdio.
```

`'pipe'`, `'overlapped'`, `'inherit'`, `'ignore'`, the `'ipc'` slot, and a slot holding
a **descriptor** — a number, or a stream carrying an `fd` — are all exact. A numbered
slot is resolved against oam's descriptor registry and the child is handed a dup, so
the daemonize-into-a-logfile form writes to the file. A `0`/`1`/`2` is read as
`'inherit'` for the slot it sits in, which is exact only when the number names that same
slot (`['ignore', 1, 2]` above). Naming one of this process's std fds in **another** slot
does not redirect: `stdio: ['ignore', 'pipe', 1]` gives the child this process's stderr
as its stderr, where Node hands it this process's stdout (measured on Node v26.13.1: the
child's `console.error` lands on the parent's stdout), and `[0, 2, 2]` gives the child
this process's stdout as its stdout. _(oam side read from source: `js/node_compat.js`
maps a descriptor of 2 or below to the inherit code, and `arg_stdio_spec` in
`crates/oam_engine/src/node_ops.rs` reads codes below 3 as modes.)_

What remains divergent is the **fallback**: a value oam does not recognize is treated
as `'inherit'` rather than throwing. A typo'd shorthand or a stray object is a loud
`ERR_INVALID_ARG_VALUE` on Node and a silent behavior change here. A stream with no
descriptor behind it (a `PassThrough`, a socket) also falls back — there is no fd to
hand over.

The extra numbered fds past 2 (`stdio[3]`/`stdio[4]`, the CDP pipe transport) carry
**one direction each** — fd 3 parent-writable, fd 4 parent-readable, which is the
convention Chromium's `--remote-debugging-pipe` uses. Node exposes both as duplex
Sockets, so code that reads back on `stdio[3]` or writes to `stdio[4]` works on Node
and fails here. Full-duplex extra fds would need named pipes and are not implemented.

### 20. `'ipc'` must be the LAST stdio entry, at index 3 or above

```js
spawn(exe, args, { stdio: ['pipe','pipe','pipe','ipc'] })                  // fine
spawn(exe, args, { stdio: ['ignore','pipe','pipe','pipe','pipe','ipc'] })  // fine

spawn(exe, args, { stdio: ['pipe','ipc','pipe'] })
//   Node: works -- fd 1 IS the channel, so the child has no ordinary stdout.
//    oam: throws ERR_INVALID_ARG_VALUE

spawn(exe, args, { stdio: ['ignore','pipe','pipe','ipc','pipe'] })
//   Node: works -- the ipc slot occupies index 3, the extra fd is 4.
//    oam: throws ERR_INVALID_ARG_VALUE
```

The message, with the offending index filled in:

```
stdio: 'ipc' must be the LAST entry, at index 3 or above -- got index 1 of 3 entries.
oam carries the IPC channel on a loopback socket rather than an fd, so an 'ipc' slot
anywhere else renumbers the fds after it (Node instead makes that slot itself the
channel). Use stdio: ['pipe','pipe','pipe','ipc']
```

Node turns the slot the caller put `'ipc'` at *into* the channel fd. oam carries the
channel over a loopback socket and so has no fd to place anywhere; it removes the
`'ipc'` entry from the array instead — which renumbers every fd after it. With `'ipc'`
last at index 3 or above nothing follows it, the three standard slots keep their
numbers, and the removal is invisible. That is the only placement oam can serve
honestly, so it is the only one accepted.

Every other placement used to be accepted and silently renumbered. Two flavors, both
now refused:

- **`'ipc'` below index 3** (`['pipe','ipc','pipe']`, `['pipe','pipe','ipc']`, `['ipc']`).
  Not a numbering slip but a different program. On Node the child's fd 1 *is* the
  channel, so a child that writes plain text to stdout kills the **parent**:
  `SyntaxError: Unexpected token 'h', "hello from stdout" is not valid JSON` out of
  `parseChannelMessages`. oam used to hand that child an ordinary, working stdout. There
  is nothing to fix here — oam's channel cannot be an fd at all — so the shape is
  unmodelable rather than unimplemented.
- **`'ipc'` before a numbered fd above 2** (`['ignore','pipe','pipe','ipc','pipe']`).
  The child's extra fds land one slot off, which surfaces as a CDP transport that fails
  far from its cause.

The refusal is deliberately a little wider than the divergence: `['pipe','pipe','ipc']`
has nothing after it to renumber, but the slot it names would still have to become the
channel, so it is rejected with the rest rather than quietly doing something else.

Conformance case `66-child-ipc-slot-position.mjs` pins the accepted placements from both
sides. The refusals are not in it and cannot be: these are shapes Node **accepts**, so a
differential case would have to assert a disagreement rather than a parity.

`fork()` applies the same refusal. Its explicit-`stdio` path splices the `'ipc'` entry
out as `spawn()` does, so it shares `spawn()`'s check: `fork(mod, [], { stdio:
['pipe','ipc','pipe'] })` throws `ERR_INVALID_ARG_VALUE` with the message above, where it
used to renumber silently and hand back a live stdout stream (Node reports `child.stdout
=== null` and routes fd 1 to the channel).

### 65. `spawnSync` after `killSignal`: when the pipes close (Linux, macOS) and when `input` stops (Windows)

_(source)_ When a `spawnSync` (or `execSync` / `execFileSync`) child outlives `timeout` or
overflows `maxBuffer`, oam sends it `killSignal` and then lets go of its stdout and stderr
read ends, as Node's `SyncProcessRunner::Kill` closes its pipes when it kills, so a child
that survives the signal and keeps writing gets `EPIPE` / `SIGPIPE` instead of blocking
the call. Two details differ:

- **The close trails the signal by a thread wake-up.** Node reads the pipes on the thread
  that sends the signal and closes them in the very next call. oam reads each pipe on its
  own thread, blocked in a wait on it, so the thread that sends the signal cannot close
  the descriptor itself: it wakes the reading threads, and each closes its own pipe once
  it runs. A child that answers the signal by writing at once (a `SIGTERM` handler that
  prints, say) can therefore land that write in the pipe, where under Node it would
  already find the pipe closed. Which of the two a given run sees is down to scheduling.
- **macOS: a child forked by another thread can keep a read end open.** macOS has no
  `pipe2`, so the pipes are opened with `pipe()` and marked close-on-exec in a second
  call. A child that another thread of the same process forks in that window inherits a
  read end of the `spawnSync` child's stdout or stderr, and holds it until it execs or
  exits. oam's close is then not the last one, so a `spawnSync` child that ignores
  `killSignal` and keeps writing gets no `EPIPE` / `SIGPIPE` and can fill the pipe and
  block in `write(2)`, with the call blocked on it. Linux opens the pipes with
  `pipe2(O_CLOEXEC)` and has no such window.

On Linux and macOS the same kill also stops feeding `input` and closes the child's stdin, as
Node's `Kill` closes all three pipes. **Windows does not:** the thread writing `input` is not
stopped when the child is terminated. Terminating the child closes its read end, so a write
into it fails and the thread stops -- unless a grandchild inherited stdin (a `shell: true`
command run through `cmd /c`, say). That grandchild then keeps receiving the rest of `input`
after `spawnSync` has returned, and the writing thread stays alive until all of `input` is
written or the grandchild exits; a grandchild that stops reading without exiting leaves it
blocked for the life of the process. The `argv0` spawn path on Windows writes `input` the same
way.

### 21. `fs.glob` honors option extensions that Node silently ignores

Node v22 validates only `cwd` / `exclude` / `withFileTypes`; every other key on the
options object is silently ignored — including the ones callers habitually carry over
from the `glob` npm package. oam implements several of them (`nodir`, `include`,
`follow`, and the oam-only `maxResults`), so **passing one of those options produces
glob-package-style behavior on oam and no behavior on Node**. Code that passes none of
them gets identical results from both runtimes, except for three `exclude` shapes the
walker still gets wrong (found by running oam's walker and Node v22.22.2's `fs.globSync`
over the same tree on Windows; open):

- an `exclude` that names a directory does not prune it: with `exclude: ['sub']` or
  `exclude: (p) => p === 'sub'`, `sub/**` still yields the entries below `sub`, where
  Node yields `[]`;
- an array `exclude` whose pattern ends in a globstar leaves the directory itself in:
  `**` with `exclude: ['**/deep/**']` still yields `sub/deep` (but nothing below it),
  where Node drops it too;
- a function `exclude` is asked about the final match of a pattern with no globstar:
  `sub/*.js` with `exclude: (p) => p.endsWith('l.js')` drops `sub/l.js`, which Node keeps.

Up to 0.19.5 the walker also lost every match of a globstar followed by more than one
segment (`**/test/*.js`, `**/deep/**` and `**/a/b.js` were `[]`), never yielded a directory
for a segment after a globstar (`**/test`, `**/*`), omitted the prefix's own match from
`sub/**`, and treated `**/**` as something other than `**`; those now agree with Node on
that same comparison.

`path.matchesGlob` and the string-array form of `exclude` handle a globstar that matches
zero directories (`**/*.js` matches `foo.js`) and a brace group that spans segments
(`{src/a,lib}/*.ts`) as Node does; up to 0.19.5 neither did, and such a brace group in the
pattern itself matched nothing. All three (`path.matchesGlob`, `fs.glob`, array `exclude`)
leave a dot-leading path segment to a pattern segment that spells the dot, as Node's do:
`*` does not yield `.a`, `**` lists nothing under `.git`, `**/*.js` does not match
`.x/foo.js`, while `.h/*` and `**/.w/s.js` find theirs; up to 0.19.5 a wildcard matched a
dotfile like any other name. Two shapes still differ: after a globstar, a dot-spelling
segment that matches a directory does not go on to find the same shape nested inside it
(`**/.*` yields `.h` but not `.h/.i`, which Node also yields), and `path.matchesGlob` does
not match a path with a trailing slash (`a/b/` against `a/**/b`) where Node does.

Case sensitivity is NOT one of these extensions: a user-supplied `nocase` is ignored
exactly as Node ignores it, and folding is platform-derived (win32/darwin fold for
magic patterns, literal components are FS-resolved and returned pattern-cased, a
literal after a globstar compares strictly, and `path.matchesGlob` folds only magic
patterns). All of that was verified empirically against v22.22.2 and is pinned by
`80-fs-glob.mjs` from both sides. Honoring `nocase: true` (the pre-fix behavior)
diverged from Node exactly where it is observable — a case-sensitive filesystem, where
`FOO.JS` and `foo.js` can coexist.

The remaining honored extensions are a deliberate-for-now convenience with the same
failure shape this section exists to document: they only diverge when the caller
passes them. Whether they should be dropped for strict parity is an open decision;
until then no conformance case may exercise them in a shape where the two runtimes
disagree.

### 26. `common.hasCrypto` is false, and that is not a crypto gap

Node's own test suite decides whether a machine has crypto with one line
(`conformance/vendor/node/test/common/index.js:54`):

```js
const hasCrypto = Boolean(process.versions.openssl) && !process.env.NODE_SKIP_CRYPTO;
```

oam has crypto. It links `ring` 0.17.14 and `rustls` 0.23.40, and `node:crypto` publishes
58 working exports — hashes, HMAC, `createCipheriv`/`createDecipheriv`, key generation,
`sign`/`verify`, `randomUUID`, `getRandomValues`, `webcrypto` and `subtle`. What it does
not publish is an `openssl` key, because `process.versions` carries the real dependency
tree and OpenSSL is not in the binary (divergence 1). Node's probe therefore reads
`undefined`, and everything behind it stands down.

There is no honest way to flip it. `hasCrypto` is not a boolean the suite treats as a
boolean: `common/crypto.js:110-118` semver-**parses** the very same string to derive
`hasOpenSSL(major, minor, patch)`, and gates cipher lists, PEM shapes and provider
behavior on the answer. A sentinel value would satisfy the first check and then mis-steer
the second — the crypto suite would run against a version claim describing nothing, and
its failures would point away from the reason.

Three tests in the corpus self-skip on it: `test-stream-pipeline-http2.js` and
`test-process-threadCpuUsage-worker-threads.js` call `common.skip('missing crypto')`
themselves, and `test-process-env-allowed-flags-are-documented.js` inherits the skip by
requiring `../common/crypto`, which skips at module load. All three print
`1..0 # Skipped: missing crypto` on oam and are counted as skips, never as passes. That
is the standing cost of divergence 1, recorded rather than engineered around.

A fourth file prints that exact line and is **not** a skip. `test-buffer-alloc.js` reaches
`common.hasCrypto` at its line 1076 of 1195, for a single sha1-digest comparison, and the
else branch calls `common.printSkipMessage('missing crypto')` — which writes the marker
**without exiting** (`common/index.js:548`), unlike `common.skip()`. The remaining ~120
lines run, the module body finishes, and oam exits 0, with 10,352 assertion calls executed
(measured by counting through the `assert` module; a floor, since bare `assert(...)` calls
route through the callable itself and are not counted). Scoring it on the marker threw
~1100 lines of real Buffer coverage out of the denominator, so the suite manifest marks it
`partialSkip` and scores it on exit code. That has to be a per-file opt-in rather than a
rule: `test-stream-pipeline-http2.js` emits a byte-identical line, also exits 0, and
asserts nothing, so nothing reading only the output can tell the two apart.

### 27. `--abort-on-uncaught-exception` is accepted and does nothing

```
$ oam --abort-on-uncaught-exception app.js
oam: --abort-on-uncaught-exception is accepted for launcher compatibility but is not
implemented: oam reports the uncaught exception and exits, it does not abort at the
throw site, so no core dump or debugger break is produced.
```

The flag is recognized so a node-shaped launcher does not die at argument parsing, and
the line of stderr is the rest of the bargain. Whoever passes it is asking for a crash
dump; silent acceptance would hand them a clean exit code, no dump, and nothing
explaining the gap.

oam has no abort primitive to build it on. `process.abort()` is the immediate exit
native called with 134 (`natives.exit(134)` in `js/node_compat.js`; see #60) — not a
raised `SIGABRT`, not Windows' `0x80000003` exception breakpoint — and everything
reachable from oam's uncaught-exception path already runs after the stack unwound,
which is precisely the frame this flag exists to preserve.
Forwarding the token to V8 would be worse than inert: oam catches on the Rust side, so
V8 sees `CAUGHT_BY_EXTERNAL`, which is inside its abort condition — it would abort on
exceptions the program goes on to catch.

So the flag is deliberately **not** in the node-suite harness's `SUPPORTED_FLAGS`
(`xtask/src/node_suite.rs`), and `test-process-exception-capture.js` and
`test-process-exception-capture-should-abort-on-uncaught.js` classify as **unrunnable**
rather than running under a flag that is not doing what they name. Listing it there would
book two passes for a behavior oam does not have.

### 67. `--no-async-context-frame` is refused: `AsyncLocalStorage` has one implementation

Node 26 runs `AsyncLocalStorage` on `AsyncContextFrame` -- V8's continuation-preserved
embedder data -- by default, and keeps the older async_hooks-based store behind
`--no-async-context-frame`. oam's `AsyncLocalStorage` has only the first: it has always ridden
the same V8 continuation data (see "Narrowed and partial surfaces", `AsyncLocalStorage`), and
there is no async_hooks resource graph for a second store to sit on. So the opt-out flag is not
accepted; passing it is a command-line error rather than a promise oam cannot keep.
`test-timers-async-store-leak.js` spawns a child with that flag and fails on it (measured on
v26.13.1, where the same child runs).

### 28. There is no `StreamBase` / `JSStream` layer to expose

Node's `internal/js_stream_socket` wraps a JS `Duplex` in a `StreamBase` so the native
layer can consume it as though it were a libuv handle. oam has nothing for that to plug
into: its TLS and HTTP/2 engines are Rust-native and take a host and port or a native
handle id, never a JS byte stream. There is no handle layer for a JS stream to become.

That closes a whole surface rather than one API. `internal/js_stream_socket` has exactly
three consumers in Node v22.22.2 — `_stream_wrap` (a deprecated re-export, DEP0125),
`internal/tls/wrap`, and `internal/http2/core`, probe-verified against a v22.22.2 binary's
own builtin sources — and none of them has an analogue here. (Node v26 removed
`_stream_wrap` altogether, so oam's lack of it is no longer a divergence.)
`process.binding('js_stream')` (`{ JSStream }` in Node)
throws `No such module: js_stream` for the same reason the other libuv handle classes do.

Five tests are unrunnable because of it, and stay that way by design rather than as
backlog:

| Test | What it needs |
|---|---|
| `test-stream-wrap.js` | `internal/js_stream_socket` |
| `test-stream-wrap-drain.js` | `internal/js_stream_socket` |
| `test-stream-wrap-encoding.js` | `internal/js_stream_socket` |
| `test-stream-base-prototype-accessors-enumerability.js` | `internalBinding('tty_wrap').TTY`, to assert `StreamBase::AddMethods` left its accessors non-enumerable |
| `test-timers-fast-calls.js` | the `internalBinding('timers')` fast-call entry points |

`test-timers-fast-calls.js` is the one worth spelling out, because it is where a stub
would look like progress. Its body calls `scheduleTimer`, `toggleTimerRef` and
`toggleImmediateRef` and asserts nothing about them; every real assertion sits inside
`if (common.isDebug)`, and `common.isDebug` is `process.features.debug`, which is false on
oam exactly as on any released Node binary. **Three no-op stubs would turn this test green
while it verified nothing observable** — which is the reason it must not ship that way.
oam's `internal/test/binding` proxy throws
`oam: no native binding for 'timers.scheduleTimer'` instead, under the same rule that
keeps `internalBinding` from answering `undefined` for a native oam does not have, and the
test is booked unrunnable.

### 29. `Buffer.allocUnsafe` is always zero-filled

`allocUnsafe`, `allocUnsafeSlow` and `SlowBuffer` hand back zeroed memory in oam, pooled
and unpooled alike. Node hands back whatever was in the allocation, which is routinely
some earlier buffer's contents:

```js
Buffer.allocUnsafe(Buffer.poolSize + 1).every((b) => b === 0)
// oam: true, on every allocation.  Node v22.22.2: false.
```

This is a **stronger** guarantee than Node's, not a weaker one — oam never returns another
allocation's residue — so nothing that reads before writing can break on it. It is
documented because it is observable: "unsafe" in the name is a promise about speed that
oam keeps and a promise about contents that oam does not make.

The two tests that pin Node's behavior measure neither direction here.
`test-buffer-alloc-unsafe-is-uninitialized.js` and
`test-buffer-alloc-unsafe-is-initialized-with-zero-fill-flag.js` both
`common.skip('Only works in debug mode')` unless `common.isDebug` —
`process.features.debug` — is true, because the real assertion is a native allocator usage
counter read out of `internalBinding('debug')`, not the buffer's contents. That is false
on oam, and false on a released Node binary: real Node v22.22.2 skips both from this same
vendored tree.

### 31. Every `ArrayBufferView` has a buffer, because V8 15 dropped on-heap typed arrays

V8 12 kept a short typed array's bytes inside the object on the V8 heap and materialized
the backing `ArrayBuffer` **object** only when something asked for it. The V8 oam links —
**15.0.245.89** — no longer does that at any size, so every live view genuinely has a
buffer. Node v22.22.2 links V8 **12.4.254.21**, which still did.

Nothing in ordinary JS can see the difference: reading `.buffer` materializes it on demand
in both engines, and every other observable is identical. The state is only readable
through the internal predicate Node exposes for exactly this purpose, and its answers are
the whole divergence:

```js
// internalBinding('util').arrayBufferViewHasBuffer(new Uint8Array(len))
//  len:      0      48      96    1024
//  Node:  false   false    true    true    (V8 12.4.254.21-node.39)
//   oam:   true    true    true    true    (V8 15.0.245.89)
```

oam's op wraps `v8::ArrayBufferView::has_buffer()`
(`op_array_buffer_view_has_buffer`, `crates/oam_engine/src/node_ops.rs`) and reports what
the linked V8 says, so the oam column is correct *for this engine*. What expired is the
expectation, not the implementation.

`test-buffer-backing-arraybuffer.js` asserts the Node column — false at 0 and 48, true at
96 and 1024, across `Uint8Array` through `Float64Array`, `Buffer.alloc` and
`Buffer.allocUnsafeSlow` — so it fails here and is recorded **deliberate** in the suite
manifest. Passing it would mean answering `false` for a buffer that demonstrably exists,
which is inventing a heap layout this V8 does not have, and it would immediately
contradict the test's own next assertion: it reads `.buffer` and requires the answer to be
`true`. If a later V8 brings on-heap typed arrays back, the test starts passing by itself
and this entry goes away.

### 33. On Windows, `setRawMode` edits the console mode it finds instead of writing a fixed one

libuv's `uv_tty_set_mode` (`src/win/tty.c`, v1.51.0, the libuv Node v22.22.2 vendors)
writes a fixed console input mode in each direction: `ENABLE_WINDOW_INPUT` plus
`ENABLE_VIRTUAL_TERMINAL_INPUT` for the `UV_TTY_MODE_RAW_VT` that `setRawMode(true)` asks
for, and `ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT` for
`setRawMode(false)`. So mouse input is cleared in both directions, window input is forced
on in raw and off in cooked, and VT input a shell had turned on does not survive the first
`setRawMode(false)` after a `setRawMode(true)` (one before any raw switch hits the early
return and writes nothing). QuickEdit and Insert survive, because libuv never passes
`ENABLE_EXTENDED_FLAGS`. Only a normal exit puts the console back: Node's
`atexit(ResetStdio)` calls `uv_tty_reset_mode`, which restores the mode libuv recorded at
startup once a raw switch has armed it.

oam clears `ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT` from the mode
the console is in and adds `ENABLE_VIRTUAL_TERMINAL_INPUT`; `setRawMode(false)` restores
the mode that enable saved (`plan_console_switch`, `crates/oam_engine/src/node_ops.rs`).
Going by the source, what the program reads comes out the same on both — keystrokes as VT
sequences, unechoed, Ctrl-C as `0x03`. At a normal exit each puts back a mode it recorded:
libuv the one from startup, oam the one its last enable found. The difference is the
console mode between a round trip and exit, and it shows to anything that queries or reads
the console in that window: the program itself, or a child that inherits the console and
reads it without setting its own mode.

_(source)_ Read out of both implementations, not measured side by side. Unix is unaffected:
there oam applies libuv's `UV_TTY_MODE_RAW` recipe exactly (`raw_mode_bits`, same file).

### 51. A process warning's trace hint -- FIXED; what still differs about the trace flags

This entry used to record that oam printed a process warning without node's one-time hint
line, because oam had neither flag the hint names. oam now has `--trace-warnings` and
`--trace-deprecation`, on the command line, in `NODE_OPTIONS` and in a `Worker`'s own
`execArgv`; they set
`process.traceProcessWarnings` / `process.traceDeprecation`, and the default printer
writes the warning's stack for the warnings they cover. Otherwise the first warning it
prints carries node's hint, once per thread, naming the flag for that warning's kind
after the program's name -- `basename(process.argv0)`, as node takes it, which is `oam`:

```
(node:1234) [DEP_X] DeprecationWarning: first
(Use `oam --trace-deprecation ...` to show where the warning was created)
```

Conformance case 406 compares the hint with node's apart from that name, and each traced
stack to its first frame (the frames below are each runtime's own module loader) (#364).

What still differs (measured against node v22.22.2 on win32-arm64):

- **The `=value` spellings are refused.** node takes `--trace-warnings=<anything>` as the flag
  set, the value ignored (probed: `=1`, `=0`, `=false`, `=foo` and a bare `=` all set
  `process.traceProcessWarnings`, and `execArgv` keeps the spelling); oam stops with `unexpected
  argument` (exit 2). `--no-warnings=1` is refused the same way.

  (`process.execArgv` now lists argv's flags in the order given and as spelled, like node:
  the argv scan records its tokens for execArgv, the eval flag and its source token
  included -- `--no-warnings -e code` is `["--no-warnings","-e","code"]`, `--eval=code` one
  token. A `NodeFlags` built without parsing argv -- NODE_OPTIONS, a worker's own execArgv
  -- still falls back to the fixed bucket order.)
- **`fork()` from an `-e` parent does not re-run the eval in the child.** `process._eval`
  holds the eval source (non-writable, enumerable, configurable, absent when the source
  is empty), and `fork()` with the inherited `execArgv` drops the eval switch and its
  source from the child's arguments, as node does. Node's own guard (`lastIndexOf(src)`)
  misses the one-token `--eval=src` / `--print=src` spellings and re-runs the eval in
  every forked child; oam strips that token too, a deliberate difference from node
  v26.13.1.
- **Of the warning flags in a `Worker`'s own `execArgv`, oam applies `--no-warnings`,
  `--trace-warnings` and `--trace-deprecation`.** `--no-deprecation` and `--disable-warning=X`
  given there are listed in the worker's `execArgv` but not applied: the worker still prints
  the deprecation, where node's sets `process.noDeprecation` / drops the warning. The same flags
  given to the parent are inherited and applied.

### 53. Windows child windows: no console popup from a console-less oam (`SW_HIDE` is FIXED)

oam applies `windowsHide` as libuv's `uv_spawn` does: `CREATE_NO_WINDOW` only for
`windowsHide: true` with no inherited or numbered stdio slot, so by default a console child
shares oam's console (conformance case 450). One place still differs.

- **A process with no console.** When oam itself has no console (it was started detached,
  or by a GUI program), a console child needs a console of its own. node gives it one with
  a visible window: run detached, node v22.22.2's `windowsHide: false` grandchild reported
  a visible console window. oam adds `CREATE_NO_WINDOW` there, so the child's console has
  no window. The child needs a new console either way, so this costs nothing; what differs
  is only whether a window appears (`windows_creation_flags`,
  `crates/oam_core/src/child.rs`).

_Fixed: `SW_HIDE` for a GUI child._ libuv starts every child with `STARTF_USESHOWWINDOW`
and `SW_HIDE` under `windowsHide` (else `SW_SHOWDEFAULT`), which hides a GUI program's first
window. oam used to do that only for a spawn with more than three stdio slots or an
`argv0`, which it starts with its own `CreateProcessW` (`child_win.rs`); the others went
through Rust's `std::process::Command`, which had no stable way to set the show state, so a
GUI child spawned with `windowsHide: true` opened its window as usual. Rust 1.100's
`CommandExt::show_window` closed that: `spawn`, `exec`, `execFile`, `fork`, `spawnSync`,
`execSync`, `execFileSync` and `cluster.fork` now set the same show state as libuv
(`child_win::show_window_for`). As under node, Windows applies the show state to the
program's first `ShowWindow` call, so a program that later shows its window explicitly
still can.

On POSIX `windowsHide` does nothing, as under node.

### 53a. `windowsVerbatimArguments`: the program token stays quoted

oam honors `windowsVerbatimArguments` on Windows as node's
`normalizeSpawnArguments` does: `shell` truthy forces it on (the JS layer's
`shellSpawnPlan`), otherwise `!!options.windowsVerbatimArguments`, and the
option is validated the way node validates it (spawn/spawnSync/fork and the
Sync exec forms throw `ERR_INVALID_ARG_TYPE` for a non-null non-boolean; exec
and execFile forward `!!`). The arguments reach the command line as libuv's
`UV_PROCESS_WINDOWS_VERBATIM_ARGUMENTS` puts them there: every token as
written, joined by single spaces, nothing quoted or escaped (measured on node
v26.15.1: `["x y","z"]` default, `["x","y","z"]` verbatim, `'a"b'` -> `ab`).
That covers the cross-spawn shape `spawn("cmd.exe", ["/d","/s","/c","\"echo
hi\""], { windowsVerbatimArguments: true })`.

One difference: libuv writes the FIRST token verbatim too, so a program path
containing a space is split (`C:\Program Files\x.exe` starts `C:\Program`).
oam's std-backed paths (`spawn`, `spawnSync`) still quote the program token --
`raw_arg` reaches only the arguments -- so a spaced program still runs there
with its argv0 intact; node fails with ENOENT (`/s/c` output, measured).
The raw CreateProcessW path (`child_win::spawn_extra_verbatim`: argv0,
extra-fd stdio) joins the program token verbatim like libuv: measured with a
`spaced dir\node.exe` and a sibling `spaced.exe`, the raw extra-fd path with
`windowsVerbatimArguments: true` runs `spaced.exe` (the unquoted first token
wins), while `spawn`/`spawnSync` still run `spaced dir\node.exe`.

On POSIX `windowsVerbatimArguments` does nothing, as under node.

_Extra-fd stdio and `destroy()`._ Destroying a readable stream on a numbered slot closes
the pipe, as node's does, so the child's next write to it fails (case 452, run on Windows).
On POSIX a read in flight holds the parent's end until it returns (`child_unix.rs` reads
with a blocking `poll`), so the pipe closes after the child's next write rather than at
once, and that write is read and dropped; on Windows the close cancels the read.

### 54. A primitive thrown from an ES module entry: no source frame (the trace hint is FIXED)

A value that is not an Error -- `throw 42`, `throw "a string"` -- thrown at an ES module
entry's top level is reported by node v22.22.2 as:

```
node:internal/modules/run_main:123
    triggerUncaughtException(
    ^
42
(Use `node --trace-uncaught ...` to show where the exception was thrown)
```

oam prints the same report without the frame -- its opening empty line and the three lines
after it -- exit 1 as in node. Node's
frame is the line of its own loader that rethrows the module's rejection; oam has no such
source to point at, and a primitive carries no stack to place the throw by, so there is
nothing true to print in its place. A primitive thrown from a `queueMicrotask` callback is
the same kind of case: node's frame there is `<anonymous_script>:0` and an empty line,
which name no source either, and oam leaves them out. The value itself is node's line in
both cases: a primitive as `String()` gives it, a Symbol as nothing.

This entry used to record that oam printed no hint, because it had no `--trace-uncaught`.
It has the flag now, on the command line, in `NODE_OPTIONS` and in a `Worker`'s own
`execArgv` (with #51's limits on the forms it accepts): without it a thrown primitive's
report ends with node's hint, naming the program as node does (the basename of the
process's own `argv[0]`, `oam`); with it every fatal report of an uncaught exception ends
with `Thrown at:` and the stack V8 captured at the throw, in node's frame format, in place
of the hint. A binary built with `oam compile` takes its arguments as the app's own, so
there it is `NODE_OPTIONS=--trace-uncaught` alone that turns the flag on. An object -- an Error, or a plain
object -- gets no hint, as in node. Two things still differ under the flag:

- **The frames past the program's own.** node's stack goes on into its loader and timers
  (`Module._compile`, `listOnTimeout`, ...); oam's into its own runtime (`oam:...`
  frames), or ends there. The program's frames are node's, function names and positions
  alike, mapped back to a transpiled file's source as the report's frame is (case 573,
  which keeps only the frames in its own files).
- **A primitive thrown at an ES module entry's top level.** It reaches the host as the
  rejection of the module's evaluation, after V8 has decided it was caught, so neither
  runtime has the throw's stack: node prints its loader's frame, oam an empty
  `Thrown at:`. An Error thrown there carries its own stack, and both print its frames
  under `Thrown at:`. A `queueMicrotask` callback's primitive gets an empty `Thrown at:`
  in both.
- **An unhandled rejection.** node's report of one is an uncaught exception's, so it ends
  with `Thrown at:` too; oam's is its own one-line report (#55), which has no stack block.

A CommonJS module that throws from its body while an ES module entry's import graph runs it
(`import "./dep.cjs"` where `dep.cjs` throws, at any depth of the graph) is one of these
ES module entry throws, in node and in oam (#437): node rejects the entry's evaluation with
the value, and oam takes the throw down the same path as that rejection. The ladder runs
with origin `unhandledRejection` (`uncaughtException` when a capture callback is set, which
node's loader hands the error to directly), a listener that takes it lets the run go on
without the entry's body, and with nothing to take it the report is the one above, exit 1,
or 7 when a listener throws. An Error's report opens with the source frame its stack gives
(the `new Error` line), as node's does. The same throw reached through `import()` rejects
the promise with the value, and from a `Worker`'s entry hands the parent's `'error'` the
value, worker exit 1 (conformance case 574). It used to end the run with oam's own
one-line `error[OAM-RT0001]: ...: Uncaught <value>` and offer the throw to no listener.
What still differs follows from #52 -- oam runs the CommonJS module while the graph loads,
not while it evaluates: the ES modules node evaluates ahead of it (those imported before
it) have not run when it throws, and so never run in oam, and the ticks of a CommonJS
module that ran before it have already run, where node runs them after the listener.
When the rest of the graph does not load, compile or link (an import of a name a module
does not export, a syntax error, an import that does not resolve, in a module before or
after the CommonJS one), node reports that failure, exit 1, and evaluates nothing, so no
listener sees the value. oam reports the same failure, in its own one-line form as for
any graph that fails to link, and offers the value to no listener; but by then it has
run the CommonJS modules ahead of the throwing one, and that body: what they did stands
(an `'exit'` listener one of them added prints `exit 1`). oam checks the rest of the
graph without running another CommonJS body, and so differs in two places:

- a named import of a CommonJS module not run (the one that threw, or one after it) is
  taken to be there, whether it names that module or reaches it through `export *` (a
  chain of them, or a cycle). oam has no cjs-module-lexer, so such a module provides
  every name asked of it, where node's lexer may find no such export and refuse the link:
  `import { foo } from "./dep.cjs"` with dep.cjs `throw 42` is node's `SyntaxError: Named
  export 'foo' not found`, oam's report of `42`, and `import { q } from "./r.mjs"` with
  r.mjs `export * from "./dep.cjs"` is node's `does not provide an export named 'q'`.
  For the same reason a name such a module shares, through `export *`, with a module
  that ran or an ES module is that module's in oam, where node's lexer may find it in
  both and refuse the link with `contains conflicting star exports`;
- through `import()`, the throw still rejects the promise ahead of a link failure of the
  rest of the graph, where node rejects with that failure.

Measured 2026-10-17 on Windows (conformance case 574).

A capture callback (`process.setUncaughtExceptionCaptureCallback`) that throws on such a
value, or on an ES module entry's own throw, is no longer the end of the run -- FIXED.
node's loader calls it from an async function, so its throw (or a monitor's) rejects that
function's promise: the ticks run, then node's rejection pass offers it to an
`'unhandledRejection'` listener and, with none, to the ladder once more, origin
`unhandledRejection` -- the callback again while it is set, the listeners once it has
cleared itself. Exit 7 stands only when that second round throws as well; oam used to go
straight to the report of the first throw, exit 7. Measured 2026-10-17 on Windows
(conformance case 574).

Everywhere oam has the throw's source frame -- a CommonJS entry, a timer, a tick, an
`'uncaughtException'` listener -- the report of a value that is not a native Error is
node's line for line: an empty line first, the value right under the caret, a primitive
as `String()` gives it (a Symbol as an empty line), an object inspected, and the hint
after a primitive (conformance cases 473 and 573). Measured 2026-10-17 on Windows (#399
item 6).

### 55. An unhandled rejection: oam's own report, and no `'uncaughtException'` for it

node v22.22.2 (the default `--unhandled-rejections=throw`) turns a rejection nothing
handles into an uncaught exception: an `'uncaughtException'` listener receives the reason
with origin `'unhandledRejection'` and the process goes on, and with no listener the report
is node's fatal one, the source frame of the rejecting call and the error, exit 1. oam
prints `error[OAM-RT0004]: unhandled promise rejection: <reason>` and exits 1, and an
`'uncaughtException'` listener is not offered the rejection. Measured 2026-10-16 on
Windows: `process.on("uncaughtException", (e, o) => console.log(o));
Promise.reject(new Error("x"))` prints `unhandledRejection` and exits 0 under node, and the
RT0004 line with exit 1 under oam. The same holds for a promise an `'exit'` listener rejects
and leaves unhandled, which oam began reporting in #399 (it was silent, exit 0): the exit
code is node's, the report and the listener routing are not (conformance case 472 compares
the status only). Not yet fixed; it needs its own change to the rejection path.

### 59. Windows: a system error libuv can only call `UNKNOWN` carries its Win32 code as `err.winError` (#442, #450)

libuv translates a Win32 or Winsock error through `uv_translate_sys_error`'s table, and a
code the table does not list becomes `UV_UNKNOWN`: node reports `UNKNOWN: unknown error,
<syscall>`, `code: 'UNKNOWN'`, `errno: -4094`, and nothing on the error says which code it
was. oam's table mirrors libuv's row for row (`windows_error_code`,
`crates/oam_core/src/lib.rs`), so it reports the same. Measured 2026-10-31 on Windows 11
with node v22.22.2: a `process.stdout.write` to a named pipe's server end that no client has
opened fails `WriteFile` with `ERROR_PIPE_LISTENING` (536), and node and oam both deliver
`UNKNOWN: unknown error, write`, errno -4094, own keys `errno, syscall, code`, to the write
callback and the `'error'` event, exit 0 while the event is heard.

A system error whose `code` is `UNKNOWN` carries the raw code as an own `winError` when, and
only when, a real Win32 code is behind it (`unknown_win32_error` in
`crates/oam_core/src/lib.rs`). That is every producer oam has: the sync fs natives,
`fs.accessSync` and the stdout and stderr write failures (`process.stdout.write`'s callback
and `'error'` event, `fs.writeSync(1)`, `fs.write(1)`'s callback) through `keep_win32_code`
in `crates/oam_engine/src/node_ops.rs` (#442); the async rejections -- `fs.promises.*`, the
callback fs ops that go through ops, `fs.watch`'s running-failure error, `net`, `dns`,
`tls`, `udp` and the http client's response-body read (`fetch`, `http.request`) -- through `OpOutcome::NodeFailed`'s and `NodeSysError`'s `win_error` and the
`__oamMakeSysError` factory (`node_failed_io` builds it from the one `io::Error` the errno
also comes from); and child-spawn failures through the spawn failure's JSON body and
`spawnSync`'s result record (#450). The re-wraps that rebuild an error from its fields
(`carryWinError` in js/node_compat.js) carry it over, node:dns's reshape of every resolver
rejection into node's DNSException shape (`_shapeDnsError`) among them. The property is non-enumerable,
writable and configurable, and defined last, so `message`, `errno`, `code`, `syscall`,
`path`, `Object.keys(err)`, `JSON.stringify(err)`, `assert.deepStrictEqual` and
`util.inspect(err)` are node's as before, and node's own-name order is a prefix of oam's.
`err.winError`, `Object.getOwnPropertyNames(err)`, `Object.getOwnPropertyDescriptor` and
`util.inspect(err, { showHidden: true })` (`[winError]: 536`) show it. The report of an
uncaught one -- the unheard `'error'` on stdout that prompted #442 -- and of an unhandled
rejection whose reason carries it, gains one line node's has not, right after
`util.inspect`'s body (before oam's version banner, in the uncaught report that has one):
`winError: 536 (oam: the Win32 error code behind UNKNOWN)`. A worker's fatal error reaches the parent's `'error'` event with the property,
still non-enumerable, as node's error serialization would carry it; `postMessage` and
`structuredClone` drop it, as they drop `errno` and `code` on both runtimes.

Measured 2026-10-31 for the spawn path: `%SystemRoot%\SysWOW64\where.exe` with its PE machine
field rewritten to ARM32, a type the loader knows and this Windows cannot run, fails
`CreateProcessW` with `ERROR_EXE_MACHINE_TYPE_MISMATCH` (216); node v22.22.2 THROWS `spawn
UNKNOWN` from `spawn()` (errno -4094, own keys `errno, code, syscall`) and puts `spawnSync
<path> UNKNOWN` (keys `errno, code, syscall, path, spawnargs`) on `spawnSync`'s
`result.error`. oam reports the same and adds `winError` 216 as the last own property
(after `spawnargs` where there is one). One difference of oam's own on that path: with an
`'ipc'` stdio slot, `fork()` included, oam EMITS the failure as the child's `'error'` event
(with the code), then `'close'` with the errno, where node throws it from the call. By
design: oam binds the ipc channel before the exec, so the failure lands after `spawn()` has
returned, where a throw would escape into an event callback (the comments at `spawnExtra`
and `fork` in js/node_compat.js). Conformance does not cover it.

The e2e tests pin the stdout and stderr write paths and the report
(`an_unknown_write_error_keeps_its_win32_code`,
`an_unknown_stderr_write_error_keeps_its_win32_code`,
`an_unheard_unknown_write_error_reports_its_win32_code`), the spawn path with the rewritten
image (`a_spawn_that_fails_with_an_unmapped_win32_error_keeps_the_code`, skipped with a reason
on a host that runs or refuses the image differently), and the engine's async path by
replaying a recorded trace rewritten into such an error
(`an_async_rejection_keeps_the_win32_code_through_replay`, every OS), crates/oam_cli/tests/e2e.rs;
the factory alone by `async_rejections_keep_the_win32_code_the_factory_is_handed`.

What still differs, and where the property is not: never on Linux or macOS, where `errno`
is the raw number and oam never maps a raw errno to `UNKNOWN`. Absent where libuv itself
has no Win32 code: an open of `\\.\mailslot`, which libuv reports as `UV_UNKNOWN` with no
code behind it (conformance case 408), a `spawnSync` whose wait failed (a message, no code),
and the `UNKNOWN`-free coded failures (zlib, zstd, http2) that never had one.

---

## Module loading and the CLI

### 7. A typeless `.js` file — FIXED, no longer a divergence

This entry used to record oam's ESM-first rule: with no `"type"` in the nearest
`package.json`, oam ran a project `.js` file as an ES module, where Node runs it as
CommonJS, so `require` was not defined in a plain script that Node runs.

oam now decides such a file as Node 22 does. A `.js` file whose nearest `package.json` has
no `"type"` (or a `"type"` other than `"module"` or `"commonjs"`, which Node reads as none),
or that has no `package.json` above it at all, is CommonJS unless it has module syntax:
an `import` or `export` statement, `import.meta`, a top-level `await`, or a top-level
declaration of a name the CommonJS wrapper owns (`const require`). With module syntax it is
an ES module, so a file that mixes `import` with `require()` fails on `require`, as in
Node. This holds for the entry, `import`, `import()`, `require()`, `createRequire`, a
`Worker`'s entry and a `fork()`ed child, and inside `node_modules` too, where Node applies
the same test. oam uses Node's own test (`containsModuleSyntax`, ported as
`contains_module_syntax` in `crates/oam_engine/src/cjs.rs`).

When the test makes a file an ES module and a `package.json` without `"type"` scopes it,
oam emits Node's `MODULE_TYPELESS_PACKAGE_JSON` warning, once per `package.json`, through
`process.emitWarning` (so `--no-warnings` silences it and a `'warning'` listener sees it),
and not for a file under `node_modules`, a `require()`, or a file with no `package.json`.
Conformance cases 462-465 pin the shapes byte for byte against Node.

What still differs: a typeless
`.ts`/`.tsx` is still an ES module whatever its syntax (entry 24), and a typeless `.jsx`
outside `node_modules` too: Node runs no JSX to follow.

To keep a file an ES module without the warning, add `"type": "module"` to its
`package.json` or name it `.mjs`.

`require()` of a typeless project `.js` decides the same way: CommonJS, unless it has
syntax only an ES module has, in which case it is loaded as one (entry 9).

### 8. The `"module"` field is preferred over `"main"`

For a package with no `"exports"` map, oam resolves an `import` through the bundler
convention `"module"` field before falling back to `"main"`. Node ignores `"module"`
entirely.

```jsonc
{ "main": "./main.cjs", "module": "./mod.mjs" }
// import 'dual'  ->  oam loads mod.mjs, Node loads main.cjs
```

For the overwhelming majority of dual-published packages the two builds are equivalent
and this is invisible (it also avoids a needless CJS-to-ESM hop). It is observable when a
package's two builds genuinely differ. `"exports"`-bearing packages — nearly everything
modern — are unaffected, because `"exports"` wins in both runtimes.

The preference applies only when the `"module"` target is an ES module by its extension
(`.mjs`, or `.mts` / `.ts` / `.tsx`) or by a `"type": "module"` package.json. A typeless
`.js` module build -- the common `{ "main": "./x.cjs.js", "module": "./x.es.js" }` with no
`"type"` -- falls through to `"main"`, which is what Node loads, so for those packages
there is no divergence. _(source: the entry-field loop in
`crates/oam_loader/src/npm.rs`, which skips a `"module"` target `module_kind` calls
CommonJS.)_

### 9. `require()` of an ES module -- FIXED, no longer a divergence

This entry used to record that oam threw `ERR_REQUIRE_ESM` for every `require()` of an ES
module while `process.features.require_module` said `true`. It now does what node 22 does
by default: the graph loads and evaluates synchronously inside the `require()`, which
returns the namespace -- or the facade namespace that adds `__esModule: true` when there
is a default export and no own `__esModule`, or the value of an export named
`'module.exports'`. A graph with a top-level await is `ERR_REQUIRE_ASYNC_MODULE`, whether
it never ran, is part-way through its await, or has finished under an `import`; a cycle
through a module still loading or evaluating is `ERR_REQUIRE_CYCLE_MODULE` (node's
wordings); an evaluation error, or the throw of a CommonJS module the graph imports, is
rethrown as the same object on every later `require()` or `import()` without running
anything again; an import that does not resolve is `ERR_MODULE_NOT_FOUND`, every time. A
typeless file with module syntax is detected as an ES module, inside `node_modules` too.
No ticks or promise jobs run before `require()` returns, and the module shares the one
module map with `import()`. The ExperimentalWarning is printed only under
`--trace-require-module`. `require.cache` is node's `Module._cache`, ES modules loaded
through `require()` included: deleting an entry reloads, a planted entry is returned.
Conformance cases 430-434 and 440-442. What still differs is entry 52.

### 52. `require()` of an ES module: a CommonJS dependency runs early, and what follows from it

```js
// e.mjs:  import './a.mjs'; import './c.cjs';     (a.mjs imports b.mjs)
//   node: b, a, c, e        oam: c, b, a, e
// t.mjs:  import c from './c.cjs'; await 0; export const x = c;
require('./t.mjs')   // both: ERR_REQUIRE_ASYNC_MODULE.  oam prints c's output first; node does not.
```

oam runs a CommonJS module an ES graph imports while it loads the graph (its exports
become the facade's named exports), where node runs it when the graph evaluates. So in
any graph, `require()`d or imported, a CommonJS dependency runs before the ES modules
that come ahead of it in the graph's evaluation order -- the modules imported earlier in
source order, and what they import. The ES modules themselves run in node's order. Three
things follow:

- a graph `require()` refuses for a top-level await has already run its CommonJS modules
  (node finds the await after instantiating the graph and runs none of it); its ES modules
  run in neither;
- the cycle check replays the evaluation node would be in when the CommonJS module runs,
  so `ERR_REQUIRE_CYCLE_MODULE` is raised for the same graphs, but where the two runtimes
  reach the cycle at different points it can name a different module and use the other
  wording of the two node has: oam's `Cannot import Module ./e.mjs in a cycle. (from
  b.mjs)` where node says `Cannot require() ES Module b.mjs in a cycle. (from c.cjs)`;
- an `import()` that such a CommonJS module makes is resolved, loaded and linked inside the
  `require()`, as node v26 does it inside the call; its graph evaluates in promise jobs after
  the `require()` has returned, as node's does (#397). The requiring code's own ticks and
  promise jobs wait until the `require()` returns, as in node (conformance case 441). What
  still differs is when a CommonJS module that `import()` loads runs: inside the `import()`
  call in oam, where node runs it on the fifth microtask turn after the call (with the
  evaluation of an ES module in the same place; measured on v26.13.1). When that `import()`
  settles is node's either way (conformance case 481);
- in a graph the entry imports, the ticks and promise jobs a CommonJS module queues run
  right after its body, while the graph loads, where node runs them after the whole graph
  has evaluated (`import "./t.cjs"; import "./p.mjs"`: node prints t's body, p's body, the
  entry's body, t's promise job, t's tick; oam t's body, t's tick, t's promise job, then
  the two bodies). When such a module throws, the ES modules ahead of it have not run
  and never do (#54 has the rest of that case). Measured 2026-10-17 on Windows.

One message differs on its own: an unresolved bare specifier whose package was found but
whose file was not is `ERR_MODULE_NOT_FOUND` with oam's message, which lists the
candidates tried, where node names the one file it resolved to.

### 24. TypeScript module kind: `.ts`/`.mts` are always ES modules

oam decides a TypeScript file's module system from its extension alone: `.ts` and `.mts`
are ESM, `.cts` is CommonJS. The package.json `"type"` field is not consulted for them —
including `"type": "commonjs"`.

```js
// package.json: { "type": "commonjs" }
require('./util.ts')   // oam: loaded as an ES module.  Node 22 type stripping: CommonJS.
```

Node 22's type stripping honors the package `"type"` walk for `.ts`, so the same file is
CommonJS there. oam's `require()` loads it as the ES module it takes it to be (entry 9), so
a file written as CommonJS (`module.exports = ...`) fails there with `module is not
defined`. In oam, use `.cts` for TypeScript written as CommonJS, or write it with
`import`/`export`. (`.tsx`/`.jsx` DO follow the package `"type"` walk, like `.js`, and
transpile on whichever path they land.) Under a `package.json` with no `"type"`, Node
decides a `.ts` file by its syntax, as it does a `.js` file (entry 7); oam does not, and
runs it as an ES module.

### 25. Source maps are always on, so `Error.prepareStackTrace` is pre-installed

oam remaps stack traces for transpiled TypeScript to source positions by default —
equivalent to running Node with `--enable-source-maps`, with no flag needed. To do it,
oam installs its own `Error.prepareStackTrace` at startup, so reading that property
before assigning it yields a function where Node yields `undefined`. Assigning your own
`prepareStackTrace` still wins, exactly as in Node; `util.getCallSites` still reports
generated (transpiled) positions.

`--enable-source-maps` and `--no-enable-source-maps` are accepted before the subcommand,
after `run`, and in `NODE_OPTIONS`, and reflected in `process.execArgv` exactly as spelled
(measured on v26.15.1: `--enable-source-maps=false` still enables on node, and neither
spelling switches anything here because the remap is always on). What still differs is the
source-map *API*: `module.getSourceMapsSupport()` / `setSourceMapsSupport()` and
`process.sourceMapsEnabled` are absent, and `util.getCallSites({ sourceMap: true })` --
which node answers by mapping each call site through a source map the file declares --
returns the generated positions here, as without the option. `test-util-getcallsites-sourcemap.js`
still fails on the `getCallSites` half.

### 10. `oam run file.js` needs `--` before script flags

```
oam file.js --flag value           # works, identical to `node file.js --flag value`
oam run file.js -- --flag value    # works
oam run file.js --flag value       # error: unexpected argument '--flag'
oam run file.js --help             # prints oam's own `run` help, exit 0 -- the script never runs
```

The bare form matches Node exactly and is what you should use. The `run` subcommand
follows the cargo convention, where flags after a subcommand belong to the subcommand
until `--`.

`--help` (and `-h`) is the silent case: clap takes it as a request for the `run`
subcommand's own help, prints that help and exits 0, so nothing says the script did not
run. A tool that times or captures the output measures oam's help, not the script. Use
`oam file.js --help` or `oam run file.js -- --help`. `--version` is not silent: like
any other unknown flag it fails with `error: unexpected argument '--version' found` and
exit code 2 (oam 0.19.0).

### 11. `oam install` skips lifecycle scripts unless the package is trusted

By default a dependency's `preinstall`, `install`, and `postinstall` are not executed;
each package skipped that way is named in an `OAM-PKG0007` warning, and the install still
succeeds. npm runs them. Packages that compile a native addon or download a binary in
`postinstall` will install but not work until they are trusted.

**`oam trust add <package>` makes `oam install` run that package's scripts** — through the
platform shell (`sh -c` / `cmd /d /s /c`, the script passed verbatim as npm does), in the package's directory, with the
package's `node_modules/.bin` directories on `PATH` -- its own directory's and each ancestor's up to the filesystem root,
nearest first, as npm does -- and with your privileges, after the tree and the bin shims exist. It is not a
way to quiet the warning: trust a package only if you would run its install script by
hand. The list is per project (`.oam/trust.json`) or global (`--global`). A script that
fails is an `OAM-PKG0009` error and the install is partial; the other packages' scripts
still run, and the failed one is tried again on the next install.

`OAM_IGNORE_SCRIPTS` (`1`, `true`, `on` or `yes`) skips every script regardless of the
trust list, like `npm --ignore-scripts`; the trusted packages are then reported with
`OAM-PKG0007` too.

`oam install --allow-scripts=<pkg[,pkg...]>` (repeatable, comma-separated) allows the named
packages' scripts for that one invocation, unioned with the trust list, writing no file:
`oam install --allow-scripts=esbuild` runs esbuild's postinstall without adding it to
`.oam/trust.json`. `OAM_TRUST_FILE=<absolute path>` reads the trust list from that one file
instead of the global and project-local ones (same schema; a relative or empty value is
ignored; `oam trust` keeps the default files). `--strict-scripts` / `OAM_STRICT_SCRIPTS=1`
turns every `OAM-PKG0007` -- untrusted, identity mismatch, `OAM_IGNORE_SCRIPTS`, malformed
trust file -- into a non-zero exit with the message saying strict mode is on.

A trust entry names a package, not a directory. For a package installed under an alias
(`"x": "npm:other@1"`) the entry that applies is the real name the lockfile records
(`other`), and scripts run only when that name, the `name` in the extracted
`package.json` and the package path of a registry `resolved` URL all agree; a package
whose identity does not line up is reported with `OAM-PKG0007` and its scripts are skipped
whatever the trust list holds.

**What `oam install` does and does not do next to `npm ci`.** It installs what
`package-lock.json` (lockfileVersion 3) names, except an entry marked `extraneous: true`
(reachable from no edge of the project): that one is skipped and its directory pruned, as
`npm ci` leaves it out and a later `npm install` prunes it. A package whose installed
version differs from the lockfile's is re-extracted, a package directory in `node_modules`
that the lockfile does not name is removed, an optional package whose `os` / `cpu` excludes
this platform is skipped (a required one is an `OAM-PKG0004` error, npm's `EBADPLATFORM`),
and an optional package that fails to download is a warning. Not done yet: workspace and
`file:` directory links are not created (one `OAM-PKG0004` warning lists them), only
`http(s)` tarball URLs are fetched (`git+` and `file:` tarballs are an `OAM-PKG0004`
error), `libc` is not filtered on, and a command in
`node_modules/.bin` runs under `node`, not oam -- the Windows `.cmd` shim calls `node`
directly and the POSIX one is a link to a script whose `#!` line usually names it -- so
running one needs a `node` on `PATH`. Bin shims follow npm's layout: every package with a
`bin` field gets its shims in the `.bin` of its nearest enclosing `node_modules` directory
(the root `node_modules/.bin` for a top-level package, `node_modules/zeta/node_modules/.bin`
for a package nested under `zeta`), and within one `.bin` the first package in lockfile-key
order wins a command-name collision. `oam install` does not remove stale bin shims as it
runs; `oam remove` sweeps them from the root `.bin` and every nested `.bin`.

### 12. JSX runtime retargeting (no longer a divergence)

JSX is an oam extension — Node v22 cannot run a `.tsx`/`.jsx` file at all. Retargeting
the runtime now works the way a TypeScript toolchain expects, by both routes:

- **`compilerOptions.jsxImportSource` in `tsconfig.json` is honored** (as of 2026-08-04).
  The nearest `tsconfig.json` above the file is consulted, with `extends` chains merged
  per-option — a child that sets only `paths` still inherits the base's
  `jsxImportSource`.
- **`/** @jsxImportSource preact */` works** and, per tsc's precedence, a per-file pragma
  **wins over** the tsconfig value.
- **The classic `/** @jsx h */` + `@jsxRuntime classic` pragmas work too.** (An earlier
  revision of this document claimed they were ignored; that was wrong when written —
  measured, `@jsx h @jsxRuntime classic` emits `h(...)` calls.)

With no pragma and no tsconfig value, the automatic runtime targets `react/jsx-runtime`,
matching tsc's default.

**`compilerOptions.jsx` is honored, with one runtime-shaped exception.** The mode picks
the runtime the way tsc does:

| `jsx`           | oam compiles to                                                         |
|-----------------|-------------------------------------------------------------------------|
| `react-jsx`     | `jsx()` / `jsxs()` from `<jsxImportSource>/jsx-runtime` (the default)   |
| `react-jsxdev`  | `jsxDEV()` from `<jsxImportSource>/jsx-dev-runtime`, with `__source` / `__self` |
| `react`         | classic `jsxFactory(...)` calls -- `React.createElement` / `React.Fragment` unless `jsxFactory` / `jsxFragmentFactory` say otherwise; no runtime import |
| `preserve`, `react-native` | **not honored**: treated as `react-jsx`. Both modes leave JSX in the output for a later build tool, and there is no later tool when the file is about to execute. `oam check` still type-checks under the declared mode. |

`extends` chains (string or the TypeScript 5.0 array form) merge these per option like
every other compilerOption the loader reads. A dependency's own `tsconfig.json` under
`node_modules` is never consulted -- neither for JSX settings nor for `paths` -- because
neither Node nor tsc applies it to the package's published files.

### 45. A CommonJS `module` has no `children` or `parent`, and the main module's `id` is its filename

A CommonJS module object in oam carries `exports`, `filename`, `id`, `loaded`, `path`,
`paths` and a non-enumerable `require`. `require.main` and `process.mainModule` are the
entry's module object, as in Node, so `if (require.main === module)` and
`require.main.require(...)` behave the same in both runtimes. Three members Node sets are
missing or different:

```js
// entry.cjs
module.id === '.'          // Node: true.   oam: false -- id is the filename.
module.parent              // Node: null here, the requiring module elsewhere.  oam: undefined.
module.children            // Node: the modules this one required.               oam: undefined.
```

So the older main-module idioms `if (module.id === '.')` and `if (!module.parent)` do not
work in oam: the first never runs, and the second runs in every module. Use
`require.main === module`, which Node's documentation recommends. `module.parent` is
deprecated in Node (DEP0144).

### The compile cache is on by default, and keeps oam's own layout

node's compile cache is opt-in: nothing is cached until `module.enableCompileCache()` or
`NODE_COMPILE_CACHE` turns it on. oam has its own V8 bytecode cache, on by default, and the
node API (`enableCompileCache`, `getCompileCacheDir`, `flushCompileCache`,
`constants.compileCacheStatus`, `NODE_COMPILE_CACHE`, `NODE_DISABLE_COMPILE_CACHE`) steers
that cache instead of starting a second one. The return shapes, statuses and messages are
node v26.13.1's; what differs is where and when the entries are written:

- **On without the API.** With neither the call nor the variable, oam still caches every
  CommonJS and ES module under its default root (`%LOCALAPPDATA%\oam\bytecode`,
  `$XDG_CACHE_HOME/oam/bytecode` or `~/.cache/oam/bytecode`). `getCompileCacheDir()` still
  returns `undefined` there, as node's does, so a program that tests it before enabling a
  cache takes node's branch. `NODE_DISABLE_COMPILE_CACHE` (any value, as in node) or
  `OAM_CODE_CACHE=0` turns the cache off completely; with the second, a DISABLED answer reads
  `Disabled by OAM_CODE_CACHE`.
- **`enableCompileCache()` with no directory.** node picks `<tmpdir>/node-compile-cache`. oam
  answers ENABLED with its default root and does not move the cache, so a warm cache stays
  warm. With a directory both runtimes create a per-build subdirectory inside it, and
  `getCompileCacheDir()` names that: node's `v26.13.1-arm64-<hash>`, oam's
  `oam-v<version>-<arch>-<V8 tag>`. node 26's options form,
  `enableCompileCache({ directory, portable, readOnly })`, takes the directory as the
  string form does; `portable` (relative-path keys) and `readOnly` (no new entries), and
  their `NODE_COMPILE_CACHE_PORTABLE` / `NODE_COMPILE_CACHE_READONLY` defaults, shape
  node's per-file entries and are read but not acted on: oam's entries are keyed by
  content, not path, and are written whatever `readOnly` says.
- **The entries.** oam's are content-addressed (`<aa>/<sha256>.v8c`, keyed by V8's version
  tag and flags, oam's cache format and version, the module kind and the source text), not
  one per file name. node and oam can share one directory: their subdirectories differ, and
  neither could use the other's entries anyway, because their V8 builds differ.
- **Modules compiled before the call.** node caches only what it compiles after
  `enableCompileCache(dir)`: the module making the call, and an ES entry's static imports,
  are never cached (measured). oam caches them in the root they were looked up in, the
  default root or `NODE_COMPILE_CACHE`'s, so they are warm on the next run; only what is
  compiled after the call goes to the named directory. `oam cache info` and `oam cache clean`
  cover the default root only.
- **When they are written.** node writes its entries at exit and on `flushCompileCache()`.
  oam writes a CommonJS module's entry as soon as its body returns, and an ES module's after
  its graph evaluates, on `flushCompileCache()` or at `process.exit()`; those two also write
  the CommonJS modules whose body is still running, so a CommonJS bin that ends in
  `process.exit()` is cached as under node. In both runtimes a
  cache directory that cannot be written only costs the next run a compile, and a
  `NODE_COMPILE_CACHE` that cannot be created is ignored (`getCompileCacheDir()` is
  `undefined`); oam then keeps caching in its default root.

---

### 16. GET/HEAD body writes are dropped, not sent unframed

HTTP bodies stream in both directions now (docs/design/streaming-bodies.md):
the server dispatches handlers on headers and feeds the body incrementally,
the client streams an incremental body with chunked encoding, and a
full-duplex `pipeline(req, res)` echoes chunks while the request is still
arriving. What remains divergent is Node's degenerate GET/HEAD wire shape.

Node never chunk-frames writes on a GET or HEAD request
(`useChunkedEncodingByDefault` is false): the request goes out on the first
write and the body bytes follow **unframed**, so a server parses a bodyless
request and the stray bytes then poison the keep-alive connection --
typically a 400 for a garbage pipelined request, then teardown. oam matches
the observable JS shape without the wire poisoning: the request is
dispatched **bodyless** on the first write, the written bytes never go on
the wire, and the response completing closes the never-`end()`ed request
(the same `ERR_STREAM_PREMATURE_CLOSE` a Node caller observes). Code that
byte-inspects the wire, or depends on the poisoned connection 400ing a
subsequent request, will see the difference; `pipeline(readable, http.get)`
behaves as on Node.

### 17. `req.end(callback)` and `'finish'` -- FIXED, no longer a divergence

This entry used to record that oam called the `end()` callback when the response arrived.
It is now a `'finish'` listener called with no arguments, as in Node, and `'finish'` itself
follows the request's write to its socket: after `'connect'` / `'secureConnect'` for a
request sent over an agent's socket (entry 43), at once on oam's own transport (entry 38).

## Platform constant tables

`os.constants.signals` and `os.constants.errno` are both the host's own tables, built in
`crates/oam_engine/src/node_ops.rs`. Each used to be one transcribed Linux table on every
host — entries 13 and 14 keep the history.

### 13. `os.constants.errno` — FIXED, no longer a divergence

_(Windows-verified; unix by construction.)_ This entry used to record that oam shipped one
Linux table on every host: 79 entries against Node-on-Windows' 134, with 44 shared names
carrying Linux numbers (`ECONNREFUSED` 111 vs 107, `EWOULDBLOCK` 11 vs 140), none of Node's
58 `WSA*` names, and three Unix-only names Node-on-Windows does not have.

It is now the host's own table. On unix the numbers come from `libc` in
`crates/oam_engine/src/node_ops.rs`, so the **compiler** resolves each constant for the
target being built and darwin can no longer inherit linux's values — a name that does not
exist on a target is a build error rather than a wrong number at runtime. On Windows, where
`libc` is deliberately not a dependency, it is the fixed MSVC CRT + Winsock set, pinned
key-for-key against real Node by a conformance case. Measured on Windows: 134/134 entries,
zero value mismatches.

The same source feeds the libuv error table behind `util.getSystemErrorName` /
`getSystemErrorMessage` / `getSystemErrorMap`, which is built by libuv's own rule — negate
the platform's errno where it has one, else take libuv's fixed constant — rather than a
per-platform transcription.

### 14. `os.constants.signals` — FIXED by construction, not yet diffed on every host

_(By construction; no host has been re-measured since the change.)_ This entry used to
record that oam published one transcribed table of 30 names with Linux's numbers on every
host, and that `process.kill` sent those numbers to `kill(2)` unchanged:

- **Windows**: Node-on-Windows exposes 11 names including `SIGBREAK`, with `SIGABRT` 22;
  oam had the POSIX 30 with `SIGABRT` 6.
- **Linux**: Node publishes 33 names (measured 2026-11-10 with node v22.23.2 on
  linux-aarch64); oam lacked `SIGIOT` (6), `SIGSTKFLT` (16), `SIGPOLL` (29) and `SIGPWR`
  (30) and carried `SIGINFO` (29), which is not a Linux signal.
- **macOS** _(from Darwin's `<sys/signal.h>`, not measured there)_: ten numbers differ from
  Linux's (`SIGBUS` 7 vs 10, `SIGUSR1` 10 vs 30, `SIGUSR2` 12 vs 31, `SIGCHLD` 17 vs 20,
  `SIGCONT` 18 vs 19, `SIGSTOP` 19 vs 17, `SIGTSTP` 20 vs 18, `SIGURG` 23 vs 16, `SIGIO`
  29 vs 23, `SIGSYS` 31 vs 12), so `process.kill(pid, 'SIGUSR1')` — by name or by a number
  read from the table — delivered a different signal there.

It is now the host's table, the same way entry 13 fixed `errno`: on unix the numbers come
from `libc` per target (`os_signals_json` in `crates/oam_engine/src/node_ops.rs`), in the
key set Node's `DefineSignalConstants` publishes for that platform; on Windows it is
Node's fixed eleven. `process.kill` and the legacy `node:constants` module read the same
table, so a name the host does not have is `ERR_UNKNOWN_SIGNAL`. Still open: the macOS key
set follows Node's `#ifdef` list but has not been diffed against a Node on a Mac.

### 15. `os.version()` returns the kernel version, not the product name

On Windows, oam returns `"10.0.26200"` (the same string as `os.release()`); Node returns
`"Windows 11 Pro"`. On Linux and macOS both return uname's `version` field (up to 0.19.5
oam returned the `release` field there as well).

`os.userInfo()` likewise matches Node per platform: `uid` -1, `gid` -1 and `shell` null on
Windows, and on Linux and macOS the passwd record of the effective uid (up to 0.19.5 oam
answered the Windows values on every host). The `{ encoding: 'buffer' }` option is not
implemented; the fields are always strings.

### 66. Windows: `os.userInfo().username` is the `USERNAME` oam was started with

_(source)_ Node's `os.userInfo().username` on Windows is the account name `GetUserNameW`
reports, which no environment variable moves. oam reads `USERNAME` from the environment
the process was **launched** with -- never from `process.env`, so neither a program's own
assignment or delete nor an `--allow-env` grant that hides it (entry 4) changes the answer.
The two differ for a process launched with a `USERNAME` that is not its account's name,
and for one launched without `USERNAME`, where oam answers `""`. The rest of the account
answers match Node: `os.userInfo().homedir`, and `os.homedir()` with `USERPROFILE` unset in
`process.env` (deleted by the program, or hidden by the grant), are both the profile
directory `GetUserProfileDirectoryW` reports for the process token, as libuv asks it.

### `process.kill` signals only this process, its own children, and their groups

`process.kill(pid, 0)`, the liveness probe, is answered for any pid as in Node: `true` for
a process this user may signal, `ESRCH` for a pid that names no process, `EPERM` for one
it may not signal. A real signal is delivered only when `pid` is this process or a child
this runtime spawned (`child_process`, including `argv0` and extra-`stdio` children). On
POSIX a negative `pid` naming a process group is delivered only for the group of a child
spawned with `detached: true` while that child is still unreaped — it started a new
session (`setsid`), so its pid is its process group id and `process.kill(-child.pid, sig)`
reaches the group, as under Node. For any other pid or group, oam sends nothing and throws
`kill EPERM` — or `kill ESRCH` when the pid names no process — where Node delivers the
signal to whatever the OS lets the user signal. A supervisor that signals processes it did
not spawn does not work under oam. The narrowing is deliberate; lifting it is a decision
about what a script may reach, not a missing feature.

Up to 0.19.5 every failure, a dead pid included, was reported as `EPERM`, so the
`try { process.kill(pid, 0) } catch (e) { alive = e.code === 'EPERM' }` idiom read every
stale pid as alive; and a signal number above 15 was `EINVAL`. Both are fixed: the code is
the OS's own, with the host's libuv errno, and the signals accepted are the host's
`os.constants.signals` (entry 14).

On Windows the delivered set is libuv's: 0 probes; `SIGINT`, `SIGQUIT`, `SIGKILL` and
`SIGTERM` terminate the target; any other number in range is `ENOSYS` and one out of range
`EINVAL`, as under Node. The target is opened and asked as libuv's `uv_kill` opens and
asks it: a process that has exited is `ESRCH`, to the probe and to a signal alike, even
while a handle someone holds keeps its pid valid -- this runtime's own, for a child whose
exit it has not collected yet (up to 0.19.5 the probe read such a process as alive, and a
signal to it was `EPERM`). `ChildProcess.kill()` on such a child still returns `true`
where Node returns `false`: its answer comes before the signal is delivered, not from it.

### `os.networkInterfaces()`: what still differs on Windows

The interfaces, hardware addresses, addresses and netmasks are the ones the system
reports (up to 0.19.5 oam answered a fixed loopback entry named `lo` on every unix plus
one made-up `eth0` / `Ethernet` entry with a zero MAC and a /24 mask).

On Linux and macOS there is no difference: oam reads getifaddrs(3) as libuv's
`uv_interface_addresses` does, so the interfaces, their order, each address's netmask,
CIDR, hardware address, `internal` (the interface's loopback flag) and IPv6 `scopeid` are
node's. It does not need `/sys`, so a container without sysfs gets the same answer node
gives there. Conformance case 646 pins it against Node on all three platforms.

On Windows the adapters are read through the `sysinfo` crate rather than libuv's
`GetAdaptersAddresses` walk, which leaves these differences:

- **Order.** Interfaces are sorted by name and each interface's addresses by family
  (IPv6 first, as Node lists them there) and then by address. Node reports the system's
  order.
- **`scopeid`.** Present and 0 for every IPv6 address except a link-local one
  (`fe80::/10`), which has no `scopeid` property: the zone index is not read, and 0 would
  be a wrong value rather than a missing one. Node reports the interface's index there.
- **`internal`.** True for every address of an interface that holds a loopback address;
  Node reads the adapter's type.
- **Which interfaces.** One the system reports as down, or with no address, is left out,
  as in Node. Only adapters with a hardware address are enumerated, so software adapters
  (VPN and virtual-switch interfaces) Node lists are missing; the loopback interface is
  added as `Loopback Pseudo-Interface 1` with `::1/128` and `127.0.0.1/8`, each only if
  this host can bind it. Case 646 pins that loopback entry against Node.

### 30. DNS channels: timing details, and what a `Resolver` instance lacks

`dns.setServers()` and `dns.promises.setServers()` work as in Node: the same parsing,
errors and `getServers()` formatting, and the same split between them —
`dns.setServers()` replaces the default nameservers of both the callback API and
`dns.promises`, `dns.promises.setServers()` only those of `dns.promises`. Queries walk the
list the way Node's c-ares does: one server at a time, first server first, moving on only
when a server gives no usable answer (a timeout, a network error or a reply that does not
parse; a SERVFAIL or REFUSED answer is final), with a server that failed tried last on
later queries. Conformance case 581 pins all of it against fake nameservers on 127.0.0.1.

Every `new dns.Resolver()` and `new dns.promises.Resolver()` (since #453; up to 0.19.2
`dns.promises.Resolver` did not exist and an instance's `setServers()` threw `ENOSYS`) is
its own channel, as in Node: it starts from the system nameservers whatever
`dns.setServers()` did, its `setServers()` and `setLocalAddress()` reach no other instance
and neither default, it keeps its own failure counts, its `timeout` / `tries` /
`maxTimeout` options set its timing, and `cancel()` fails its pending queries with
`ECANCELLED`. Conformance case 584 pins it.

The timing is c-ares's under Node too: four rounds over the list (Node always passes
`tries: 4` unless a `Resolver` is given its own, so `attempts:` in resolv.conf or
`RES_OPTIONS` changes nothing), each server waited on for 2 s, the system's `timeout:` or
a `Resolver`'s `timeout` (clamped to 250 ms–5 s, or to 250 ms–`maxTimeout` when one is
set), doubled per round less a random jitter of up to half, and one datagram per try (up
to 0.19.2 hickory resent an unanswered UDP query about every 340 ms within one wait).
Three timing differences remain, none of which changes a result. Node checks c-ares's
timeouts on a 1 s timer, so its waits run up to a second longer than the nominal ones oam
keeps (a dead first server costs 2.0 s in oam, 2.1–2.9 s in Node). c-ares shortens a
server's timeout from the latency it measured on earlier answers, which oam does not
model. And c-ares resends a query with the same ID on each try, where oam sends each try
with a new one.

What a `Resolver` instance lacks: the `_handle` own property Node's instances carry (oam
keeps an instance's channel id off the object, so an instance has no own properties). A
`maxTimeout` above 2147483647 passes Node's validator and then aborts Node on a native
assertion (`args[2]->IsInt32()`); oam takes it as the cap it names. Query answers are Node
v22.23.5's: `{ ttl: true }` reports each record's TTL as served, saturated at 2147483647
(c-ares 1.34.9's `ares_dns_ttl_as_int`; v22.22.2's c-ares 1.34.6 reported a TTL above that
as served), and an A / AAAA record's TTL is capped at the smallest TTL of any CNAME in the
answer section, as c-ares's `ares_addrinfo2addrttl` caps it (a CNAME of TTL 30 before an A
of TTL 60 reports 30; up to 0.20 oam reported the A record's own TTL), and every query is
sent (oam's resolver kept an answer cache up to 0.19.2, which c-ares does not), as
conformance case 587 pins with `resolveTlsa`. Each query is one datagram and its answer
section is taken as served (case 592): an answer holding records of other types only is
Node's `[]` or error by type, a CNAME is not chased with a second query, and `localhost` /
`*.invalid` are asked of the server, as c-ares asks them; and no search domain is tried for
any name, as node's resolve* (c-ares's `ares_query`, not `ares_search`) tries none. One
answer still differs: a SOA query answered with records of other types only is `EBADRESP` in
Node and `ENODATA` in oam, whose resolver reports an answer with no SOA record as empty
before the records reach it. Two wire differences do not change an answer: identical queries
in flight at once on one channel share a datagram in oam (hickory's pool joins them; c-ares
sends each), and oam's queries carry an EDNS0 OPT record (1232-byte UDP payloads) where
Node's carry none, so an answer of 513 to 1232 bytes is one UDP datagram in oam and a
truncated one retried over TCP in Node. oam keeps EDNS0 because some forwarders (Tailscale
MagicDNS) answer a non-EDNS query with an oversized truncated datagram its resolver cannot
parse.

dns's result order (`dns.setDefaultResultOrder()`, `--dns-result-order`, a lookup's
`order` / `verbatim`) orders `dns.lookup()`, `net.connect()`'s lookups and `http`/`https`
requests as in Node (case 588; a non-verbatim order sends a stock-agent request over the
agent's socket, whose lookup applies it), and `fetch()`'s new connections (case 591; a
pooled connection is reused whatever order opened it, as undici reuses it).

### 32. A decoded `fetch` response drops `content-encoding` and `content-length`

`fetch` negotiates and decodes compressed responses in both runtimes, and both hand
JavaScript the decoded body. They disagree about what the response headers then say.
Measured against `https://httpbin.org/gzip`:

| | `content-encoding` | `content-length` | body |
|---|---|---|---|
| Node v22.22.2 | `gzip` | `247` (the COMPRESSED size) | decoded |
| oam | absent | absent | decoded |

Node keeps what the server sent, which is what browsers do, so a caller reading
`content-length` after a compressed `fetch` gets a number that does not describe the body
it is holding. oam removes both, which is self-consistent but is a real difference from
Node and from a browser: code that branches on `res.headers.get('content-encoding')` takes
the other path here.

The headers go exactly when oam decodes, and since #143 it decodes by undici's rules, in
its own body reader: every `content-encoding` line, joined, split on commas and lowercased;
`gzip` / `x-gzip`, `deflate` (zlib-wrapped or raw, told apart by the first byte) and `br`,
stacked and undone last-first, up to five (a sixth fails the fetch at the response head, with
the cause `too many content-encodings in response: 6, maximum allowed is 5`). A response oam does not
decode keeps both headers, as in Node: a HEAD or CONNECT request, a 101, 204, 205 or 304,
and a coding list holding any other token -- `identity`, an unknown coding, or the empty
token of `gzip,`.

`fetch` -- global `fetch`, node v26.13.1's bundled undici 8.12.4, and `undici.fetch`, the npm
package's export, which oam shadows -- also decodes `zstd`, as undici 7.11 and later do
(#443; up to the move to Node v26 only `undici.fetch` did, as node 22's undici 6 did not).
Where a zstd frame ends decides what follows it, as in node's
stream loop: a frame ending with more of the same network read left, and room in its 16 KiB
output window (what earlier reads left of it, as node keeps the buffer), ends the body there (the rest is dropped, a second frame included); a frame
ending with its read lets the next read start a new frame, or fail as libzstd fails anything
else (`Unknown frame descriptor`, `ZSTD_error_prefix_unknown`, 10). How node's socket and oam's
transport split a body into reads can differ, so a body holding more than one zstd frame is the
one case where the two can disagree. Both send undici 8's `accept-encoding`: `gzip, deflate`
over http, `br, gzip, deflate, zstd` over https (see entry 38).

This is `fetch` only. `http.request` goes through the same native op but asks it for the
raw exchange (#148): the body arrives as the server sent it with both headers intact, as
in Node, so its callers decode for themselves (`res.pipe(zlib.createGunzip())` when
`content-encoding` says gzip) -- `conformance/cases/192-http-request-raw-body-and-headers.mjs`.
`undici.request` (and a dispatcher's `request()`) asks for it too, as undici's request()
decodes nothing and adds no `accept`, `user-agent` or `accept-encoding`: it sends the
caller's headers with `host`, `connection: keep-alive` and the framing, and a
`content-encoding: gzip` response is the gzip bytes with both headers
(`undici_request_sends_the_callers_headers_and_decodes_nothing`, e2e, Node + undici 6.29.0
output; up to 0.17.1 it negotiated and decoded as `fetch` does). The header names go out
lowercased and in another order than undici writes them, as `fetch`'s (entry 38).
Up to 0.17.1 `http.request` got the decoded body too, which is why the headers had to go: keeping
`content-encoding` on a body oam had already decoded sent that code into a second, failing
decode. Nothing shares the decoded payload with `http.request` any more, so `fetch` can
now keep Node's headers; it does not yet.

What is NOT divergent: which codings are undone, and the decoded bytes. The body is decoded
as it streams, at most 16 KiB per chunk (zlib's `chunkSize` in Node), so a sync-flushed
server-sent event is readable as soon as its unit arrives and a 106-byte brotli bomb
inflating to 64 MiB never sits in memory whole. A truncated body is the data that decoded,
not an error, and a multi-member gzip body is every member. The decoding rules are pinned
with Node by `conformance/cases/112-fetch-content-decoding.mjs`; the flushed event stream
and the bomb by e2e tests.

Two things about the arrival are NOT identical, and an earlier wording of this entry had
both backwards:

- **Bytes after the end of a complete compressed stream fail the read in both runtimes** --
  neither ends the body there. Both treat the trailing bytes as the start of another
  member and fail on its header. What differs is when: Node hands over NO chunk
  (`TypeError: terminated`, cause `incorrect header check`), oam hands over the chunk that
  decoded and fails on the next read, with the same error.
- **Chunk boundaries are Node's only for the shapes case 112 pins.** A multi-member gzip
  body arrives as one chunk in Node and as one chunk per member in oam
  (`gzip('aa') + gzip('bb')`: Node `[4]`, oam `[2, 2]`). The bytes are the same either
  way; code that assumes a chunk boundary is a record boundary is not portable in either
  direction.

_(probed)_ Node v22.22.2 vs oam on Windows, a raw-socket server sending
`gzip(x*23) + "TRAILINGJUNK"` and `gzip('aa') + gzip('bb')` under
`content-encoding: gzip`; the cut-off chunked body re-measured on Node v22.23.5.

What else still differs:

- **The details of a failed body read.** A body that cannot be read to its end rejects the
  read as Node's does (case 210): `TypeError: terminated`, with what failed as the `cause`
  -- the decoder's error for a corrupt encoding (`code` `Z_DATA_ERROR`, `errno` `-3`), undici's
  `SocketError: other side closed` (`UND_ERR_SOCKET`) for a connection that ends (or fails
  in TLS) inside the body of a kept-alive response, its `ResponseContentLengthMismatchError`
  (`UND_ERR_RES_CONTENT_LENGTH_MISMATCH`) when the response was not kept alive
  (`Connection: close`, HTTP/1.0) and had a content-length, its `HTTPParserError`
  (llhttp's `INVALID_EOF_STATE`) when such a response's chunked body is cut off (undici
  6.26.0+ runs llhttp's finish() at the close, nodejs/undici#5308), its `HTTPParserError`
  for a bad chunk-size line -- both with `code` `undefined`, as undici 8.12.4 (Node v26.13.1)
  builds them (it indexes llhttp's name-to-number error map with the number) -- and
  `read ECONNRESET` for a reset.
  Up to 0.17.1 all of these were one plain `Error`,
  `fetch: body read failed: error decoding response body`, with no `cause`. What still
  differs is detail inside the cause:
  - zlib's message for a corrupt deflate stream. oam's inflater (miniz) reports one failure
    where zlib has a dozen messages, so the cause reads `invalid deflate data` where Node's
    reads `invalid block type`, `invalid code lengths set` and so on (and, for a
    zlib-wrapped body with a bad header, `incorrect header check`); a copy from before the
    start of the output is told apart and reads Node's `invalid distance too far back`, as
    `node:zlib`'s does (the inflater is shared). The gzip header and
    trailer checks (`incorrect header check`, `unknown compression method`,
    `unknown header flags set`, `incorrect data check`, `incorrect length check`) are Node's
    words.
  - which `ERR__ERROR_FORMAT_*` code a corrupt brotli body gets: the decoder is a port of
    the C one and does not always pick the same error (`_PADDING_2`, errno `-15`, where
    Node reports `_PADDING_1`, `-14`). The message, `Decompression failed`, is the same.
  - `cause.socket` of the `SocketError` carries the connection's addresses but not undici's
    `bytesWritten` / `bytesRead`, which oam does not count; `HTTPParserError`'s `data` (the
    bytes that did not parse) is `undefined`.
  - an HTTP/2 stream error inside a body has hyper's text as the cause.
  - `http.request` hears a TLS failure inside a response body only as the response's
    `aborted`; Node's request also emits OpenSSL's error (`ERR_SSL_*`), which rustls has no
    counterpart for.

_(probed)_ Node v22.22.2 vs oam on Windows, the same raw-socket server: the request
headers over http and https, and a `deflate` body holding a copy from before the start of
the output; the cut-off chunked body re-measured on Node v22.23.5.

### 22. An invalid `napi_ref` is refused, where Node's behavior is undefined

_(N-API is alpha and off by default -- see divergence 2.)_ Node's reference API takes the
addon at its word: `napi_get_reference_value`, `napi_reference_ref`, `napi_reference_unref`
and `napi_delete_reference` dereference the `napi_ref` you hand them, and passing one that
was already deleted is undefined behavior. In practice that reads freed memory.

oam validates instead. Every one of those four looks the handle up in the env's own
reference table first, and answers `napi_invalid_arg` when it is not there -- already
deleted, never created here, or belonging to a different env. A double-delete therefore
reports `napi_invalid_arg` on the second call where Node would report success or corrupt
memory.

This is deliberate and will not change. An addon lifecycle bug is a bug either way; the
question is only whether the runtime turns it into a diagnosable error or into a
use-after-free. Addons that check status codes see a real failure they can act on, and
addons that ignore them are no worse off than under Node.

Slot reuse (ABA) is covered too. A `napi_ref` is not an address: it encodes a slot index,
that slot's generation, and a per-env tag. Deleting a reference bumps the slot's
generation, so a stale handle for a slot that has since been recycled fails the generation
compare and is refused like any other invalid handle, rather than resolving to whichever
reference owns the slot now. A slot that runs out of generations is retired, not wrapped.

### 23. `napi_get_last_error_info` reports the real reason, for the calls that record one

Node returns a per-env `napi_extended_error_info` describing the last failure. oam does the
same, but only the reference family (`napi_create_reference`, `napi_delete_reference`,
`napi_get_reference_value`, `napi_reference_ref`, `napi_reference_unref`) currently records
into it -- those set both `error_code` and a message naming the call and the reason, and
clear the slot on success.

Every other entry point returns its status without touching the slot. So after a failure in
a non-recording call, `napi_get_last_error_info` reports whatever the last recording call
left -- `napi_ok` and a null message on a fresh env. Treat a message as authoritative only
when it names the call you just made.

This is narrower than Node, and it is stated rather than hidden because the previous
behavior was worse: the struct was permanently zeroed, so *every* query answered
`error_code: 0` with a null message. An addon following the documented
"call failed -> ask why" path was told nothing had failed, exactly when it was debugging
something that had. Widening the coverage to the remaining entry points is mechanical and
tracked; the shape above is already correct for the calls it covers.

### 61. N-API finalizers run when the addon is next called, and at runtime teardown

_(N-API is alpha and off by default -- see divergence 2. Not probed against Node: written
from the implementation, and no addon in the suite forces a collection.)_ A finalizer
registered through `napi_wrap`, `napi_add_finalizer`, `napi_create_external`,
`napi_create_external_buffer` or `napi_create_external_arraybuffer` is owed once its object
has been collected. Node runs it from the event loop soon afterwards, and runs whatever is
left when the environment is torn down.

oam runs it at two points: the next time that addon is called into (any function, getter
or setter it created), and when the runtime that loaded it -- the main thread's or a
worker's -- is dropped. An addon that is never called again therefore keeps the native
memory of its collected objects until teardown, and a process that exits without dropping
its runtime never runs them. A finalizer never runs inside the garbage collector. One run
at teardown has a handle scope and the runtime's context entered, as in Node, so it can
still read a reference's value on its way to releasing it; an exception it leaves pending
is dropped, since nothing is left to throw it to.

A finalizer run at a native entry that leaves an exception pending makes that entry throw
it: the addon function the JS caller actually invoked is skipped, and the call throws the
finalizer's exception instead. Which call that is depends on when the collector ran, so
`addon.foo()` can fail with an error from the finalizer of an unrelated object. Each
finalizer of a batch starts with nothing pending, so the ones after it still run; only the
first exception of the batch (or one already pending when the batch began) is thrown, and
the later ones are dropped. Node runs finalizers from the event loop, not inside another
call into the addon, so a finalizer's exception never comes out of an unrelated call
there. _(source: `run_pending_finalizers` and the trampoline in
`crates/oam_engine/src/napi.rs`.)_

Three neighbouring details:

- `napi_wrap` on an object that is already wrapped **replaces** the wrap; Node refuses with
  `napi_invalid_arg`.
- An ArrayBuffer made by the two external-buffer calls aliases the addon's memory, as in
  Node, and carries a detach key: an operation that detaches it (for example
  `ArrayBuffer.prototype.transfer()`) throws rather than moving the addon's memory to an
  object the finalizer does not follow.
- A reference with a count of zero is weak, as in Node: once its object is collected,
  `napi_get_reference_value` answers `napi_ok` with a null value.

### 62. N-API addon teardown: a late call gets a status, and a duplicate cleanup hook is refused

_(N-API is alpha and off by default -- see divergence 2. Measured against Node v22.22.2 on
Windows with the suite's test addon, whose library destructor calls `napi_create_object`
with the `napi_env` it saved at registration.)_ The order is Node's: when the runtime that
loaded an addon ends, its `napi_add_env_cleanup_hook` hooks run in reverse order of
registration, then the finalizers it still owes; a worker's addon library is unloaded after
that, and one loaded on the main thread is never unloaded. `process.exit()` runs neither
hooks nor finalizers, in both.

What differs is what code that runs later than that finds:

- **A library destructor that uses its saved `napi_env`.** Node has freed the env by the
  time a worker's addon is unloaded or the main thread's process exits, and the test addon
  segfaults Node there (exit 139, main thread and worker alike). oam keeps the env allocated
  for as long as the library that was handed it is mapped, and answers the call
  `napi_invalid_arg`. After `process.exit()`, where Node's env is still alive and the same
  call succeeds (`napi_ok`), oam refuses it as well.
- **`napi_add_env_cleanup_hook` with a function and argument that are already registered**
  answers `napi_invalid_arg` and registers nothing; Node documents that as a process abort
  _(not measured)_. `napi_remove_env_cleanup_hook` for a pair that is not registered
  answers `napi_ok` and does nothing.
- **A worker's env whose library stays mapped** -- the main thread loaded the same `.node`,
  or the platform does not unmap it -- is kept for the life of the process, about the size
  of one empty env per worker that loaded the addon. Node frees it with the worker.
- **JS run from a cleanup hook or a teardown finalizer.** oam runs teardown with a scope
  installed, so a hook may call into JS (`napi_call_function`). Node runs a hook with no
  handle scope: the test addon's hook that does `napi_get_global` and `napi_call_function`
  aborts Node (measured: `FATAL ERROR: v8::HandleScope::CreateHandle() Cannot create a
  handle without a HandleScope`, exit 134). What
  that JS cannot do is load an addon: `require()` of a `.node` throws `cannot load addon
  <path>: its runtime is shutting down`, because the new addon's own hooks and finalizers
  could no longer run before its library is unloaded.

### 63. N-API functions: no own `arguments` / `caller`, and a prototype-chain receiver check on class methods

_(N-API is alpha and off by default -- see divergence 2. Measured against Node v22.22.2.)_
A class from `napi_define_class` lists its prototype's keys as Node does (the instance
descriptors in order, then `constructor`) and its constructor's as Node does (`length`,
`name`, `prototype`, then the static descriptors). Two things still differ:

- **Own `arguments` and `caller`.** In Node, a function made by `napi_create_function`,
  `napi_define_class` or a method descriptor has own `arguments` and `caller` properties.
  In oam it does not. This is not specific to N-API: no oam function owns them, not even a
  plain sloppy-mode `function f(){}` (`Object.getOwnPropertyNames` gives `length`, `name`,
  `prototype` in oam and `length`, `name`, `arguments`, `caller`, `prototype` in Node).
  oam's V8 defines both as accessors on `Function.prototype` instead, so reading
  `f.arguments` or `f.caller` still works through the prototype.
- **Receiver check.** Node builds a class's prototype methods with a receiver signature, so
  calling one on a receiver that is not an instance (`Cls.prototype.method.call({})`, a
  primitive, `undefined`, a detached call, an instance of another class, a Proxy of an
  instance, `Cls.prototype` itself) throws `TypeError: Illegal invocation` before the addon
  is called; a subclass instance (`class S extends Cls`) passes. Getters, setters and static
  methods have no such check in either runtime. oam makes the same check in its own callback
  trampoline, by walking the receiver's prototype chain for `Cls.prototype`, rather than V8's
  signature (whose function template would keep the callback data for the isolate's life),
  and throws the same error for every case above. Where the two tests part: an object given
  the prototype by hand (`Object.create(Cls.prototype)`, `Object.setPrototypeOf({},
  Cls.prototype)`) passes in oam and throws in Node, and an instance whose prototype was
  later replaced (`Object.setPrototypeOf(instance, null)`) passes in Node and throws in oam.

### 64. `napi_create_buffer_copy` refuses a null source with a non-zero size

_(N-API is alpha and off by default -- see divergence 2. Written from the implementation.)_
Node's `napi_create_buffer_copy` hands the `data` pointer straight to `memcpy`, so a null
source with a non-zero `size` is undefined behavior there. oam answers
`napi_invalid_arg` and creates nothing, as its `napi_create_external_arraybuffer` refuses a
null pointer. A null source with a size of 0 is accepted, and the data out-pointer is
written for it. Same reasoning as divergence 22: an addon bug becomes a
status it can check rather than a fault.

---

## Narrowed and partial surfaces

Present, callable, and honest about their limits — but not the full Node behavior. All
entries below were executed on both runtimes unless marked.

| API | oam | Node |
|---|---|---|
| `process.binding(name)` | **Three of node's 24 allowlisted bindings, and they are real: `util`, `constants`, `tty_wrap`.** Every member is taken by identity off the module that implements it, and members oam lacks are omitted (`constants` has no `os.dlopen`, `trace` or `internal`; `tty_wrap` has no `TTY` class). The other 21 names throw `No such module: x`, which is deliberate: most are libuv handle classes (`TCP`, `UDP`, `Pipe`, `JSStream`, `FSEvent`) with nothing behind them, and an empty object would both claim the binding and send a feature-detecting caller past its own fallback into a later TypeError. Under `--pending-deprecation` the call warns `[DEP0111] DeprecationWarning: process.binding() is deprecated. Please use public APIs instead.` once, as node's does (the wrapper is installed on the process, so a Worker's own flag wraps that environment's too; `process.binding.name` is `deprecated`). | All 24, backed by real C++ bindings. Deprecated (DEP0111). |
| `async_hooks.createHook` | **Init-observer only.** `init` fires for the resource kinds oam models — currently `TickObject` — and `before`/`after`/`destroy`/`promiseResolve` never fire. That is why node 26's `test-util-debounce.js` and `test-util-throttle.js` fail here: both count `Timeout` inits to check that a burst of calls arms one timer, which `util.debounce` / `util.throttle` (ports of node's own) do, unobserved. | `init` for `Timeout`, `PROMISE`, `Immediate`, ... plus the full lifecycle callbacks. |
| `assert.ok`'s generated message | Quotes the failing call's source when the call sits in a file oam can read back (`The expression evaluated to a falsy value:\n\n  assert.ok(x)\n`), with node 26's escaping of control characters. A call in code compiled by `eval` or `new Function` has no file, and the message names only what the enclosing file's line shows (`  (assert)`). | Reads the source text V8 holds for the frame's script, so code compiled by `eval` / `new Function` is quoted too. Measured on v26.13.1 (`test-assert.js`, "Additional asserts"). |
| `async_hooks.executionAsyncId` / `triggerAsyncId` | Always `0` — there is no async-id plumbing. | Real ids. |
| `async_hooks.asyncWrapProviders` | Absent. | Present. |
| `AsyncLocalStorage` | **Fully supported** (rides V8's continuation-preserved embedder data). This is what real code uses; `createHook` is the legacy diagnostics API. | Same. |
| `vm.Script` compilation | **Recompiled per run.** The constructor compiles once so a syntax error throws from `new vm.Script(...)` as it does in Node, then each run compiles again in its target context (V8's compilation cache absorbs most of it). Node keeps an `UnboundScript` and rebinds it. Observable only as CPU on a hot re-run loop. | Compiled once, rebound per context. |
| `vm.compileFunction` | `parsingContext` is ignored — the function is compiled in the calling context. | Compiles in the given context. |
| `crypto.generatePrime` / `generatePrimeSync` size | Validated like Node's (`ERR_INVALID_ARG_TYPE` / `ERR_OUT_OF_RANGE`), then **capped at 65536 bits**: a larger size is a `TypeError` rather than a search that pins the JS thread. `createDiffieHellman(primeLength)` shares the op, but refuses a length outside node's 512 to 10000 bits before reaching it. Size `1` is refused by oam's own check. The native search finds an ordinary random prime only, so a truthy `options.safe`, or any `options.add` / `options.rem`, throws `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` rather than return a prime without the property asked for. `checkPrime` / `checkPrimeSync` ignore `options.checks`. _(oam side read from source, not run.)_ | Bounded only by int32; size `1` fails inside OpenSSL (`bits too small`). Probed on v22.22.2. Honours `safe`, `add` and `rem`, and `checks` sets the number of primality rounds. |
| Classic Diffie-Hellman (`createDiffieHellman`, `getDiffieHellman` / `createDiffieHellmanGroup`, `DiffieHellman`, `DiffieHellmanGroup`) | Matches node v22.22.2 byte for byte on fixed keys, pinned by the e2e `crypto_dh_node_vectors_and_contract`: public keys and shared secrets for `modp1` to `modp18` and for caller-supplied primes; the length of a generated private value (OpenSSL's rule: the RFC 7919 length for a group OpenSSL knows by its prime and generator -- `modp5` to `modp18`, the RFC 7919 `ffdhe` and RFC 5114 groups -- and otherwise `bits(p) - 2` bits with the top bit set); `getPublicKey` / `getPrivateKey` without leading zero bytes and `computeSecret` padded to the prime's length; the peer checks (too small, too large, outside a known group's subgroup) and the result for a modulus OpenSSL cannot use (an even or over-10000-bit modulus gives an empty secret, one under 512 bits a zero-filled one); the constructor's errors; `verifyError` from the real `DH_CHECK_*` flags; group objects without the setters. **What differs:** `createDiffieHellman(primeLength[, generator])` draws a random prime of that length, not a safe prime with OpenSSL's congruence for the generator, so its `verifyError` is `DH_CHECK_P_NOT_SAFE_PRIME` (2) where node's is `0` (the private-value length, 2 x the modulus' strength rounded up to a multiple of 25, is node's). A constructor error raised from OpenSSL's text always names the call's own condition, where node's can name an unrelated condition an earlier failed call left queued (a `createDiffieHellman(512, 1)` after a `createDiffieHellman(256)` reports `modulus too small`). A Buffer or ArrayBuffer generator is refused as `ERR_OSSL_DH_BAD_GENERATOR` when its value is below 2, on every platform; node on Windows reads it through a 32-bit unsigned long, so there it also refuses a generator below 2^64 whose low 32 bits are 0 or 1 (`Buffer.from('0100000001', 'hex')`), which oam accepts, as node does where an unsigned long is 64 bits (Linux, macOS). `generateKeyPair('dh')` is absent, so `crypto.diffieHellman()` has no `dh` key objects to take (see its own row). | Safe prime from `createDiffieHellman(primeLength)`; `crypto.diffieHellman()` over `dh` key objects. Probed on v22.22.2. |
| RSA-PSS `saltLength` and digests (`sign` / `verify` with `RSA_PKCS1_PSS_PADDING`) | `RSA_PSS_SALTLEN_DIGEST` (-1), `RSA_PSS_SALTLEN_MAX_SIGN` / `RSA_PSS_SALTLEN_AUTO` (-2) and literal lengths, with Node's defaults (max salt when signing, auto-detect when verifying); signatures made by Node v22.22.2 verify here (pinned by the e2e `crypto_rsa_fixed_key_interop_with_node`) and oam's verify under it (measured). Any other negative is a `TypeError` (`Invalid saltLength: -3`) when signing and when verifying. A salt too long for the key throws a `TypeError` with oam's own message (`RSA-PSS sign: salt length 223 is too large for this key and digest (max 222)`, or `RSA-PSS sign: key is too small for this digest` when not even an empty salt fits). Digests: `sha1`, `sha256`, `sha384`, `sha512`; any other is a `TypeError`. | Also accepts `-3` (signing, and verifying, where the answer is `false`); a too-long salt is `ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE`; every digest OpenSSL provides (`sha224`, `md5`, ...). Probed on v22.22.2. |
| `crypto.publicEncrypt` / `privateDecrypt` / `privateEncrypt` / `publicDecrypt` | `RSA_PKCS1_PADDING`, `RSA_PKCS1_OAEP_PADDING` (with `oaepHash` and `oaepLabel`) and `RSA_NO_PADDING`, each in the directions Node has it, pinned against v22.22.2 by the e2e tests `crypto_rsa_fixed_key_interop_with_node`, `crypto_rsa_private_decrypt_pkcs1_undecodable_block_matches_node`, `crypto_rsa_no_padding_and_padding_argument_match_node` and `crypto_rsa_key_shapes_and_argument_types_match_node`: the same bytes for the deterministic operations, Node's `code` and message for an input of the wrong length or not below the modulus, for an OAEP block that does not decode and for each way a `publicDecrypt` block can be malformed, and, for `privateDecrypt` with `RSA_PKCS1_PADDING` on a block that does not decode, the buffer Node returns (the same bytes, for the same key and block). The data argument is a string, an `ArrayBuffer` or any view, taken as its bytes, and anything else is Node's `ERR_INVALID_ARG_TYPE`; `padding` is read in Node's two steps (a falsy value is the direction's default, any other value is converted to a 32-bit unsigned integer). What differs: the leading octet of a decoded OAEP block is not examined, so a block that is a valid encoding in everything but that octet decrypts; `oaepHash` is `sha1`, `sha224`, `sha256`, `sha384` or `sha512`, and any other is a `TypeError` (`unsupported OAEP hash: 'md5'`); a key that does not parse, or a public key handed to `privateDecrypt`, is a `TypeError` with oam's own text and no `code`; a padding number that is none of the three is `ERR_OSSL_RSA_UNKNOWN_PADDING_TYPE` (`publicEncrypt`, `privateDecrypt`) or `ERR_OSSL_ILLEGAL_OR_UNSUPPORTED_PADDING_MODE` (`privateEncrypt`, `publicDecrypt`) whatever the number; and on a modulus shorter than 11 bytes `privateDecrypt` with `RSA_PKCS1_PADDING` throws, and a malformed `publicDecrypt` block is always `ERR_OSSL_RSA_INVALID_PADDING`. | Requires the leading octet of a decoded OAEP block to be zero (`ERR_OSSL_RSA_OAEP_DECODING_ERROR` otherwise). Every digest OpenSSL provides for OAEP. Key errors carry OpenSSL codes (`ERR_OSSL_UNSUPPORTED`, `ERR_OSSL_RSA_MISSING_PRIVATE_KEY`, `ERR_OSSL_EVP_INVALID_DIGEST`). `RSA_PKCS1_PSS_PADDING` (6) given to these functions fails with its own errors, one of them without a `code`. On a modulus shorter than 11 bytes `privateDecrypt` with `RSA_PKCS1_PADDING` returns an empty buffer and `publicDecrypt` reports `ERR_OSSL_RSA_PADDING_CHECK_FAILED`. Probed on v22.22.2. |
| RSA key sizes (`generateKeyPair`, and every operation on a key that was read) | **Generating:** 512 to 16384 bits; anything else, a missing `modulusLength` included, is a `TypeError` (`generateKeyPairSync: modulusLength must be between 512 and 16384`). A fractional length is truncated and a numeric string is accepted. `publicExponent` is ignored (the exponent is always 65537), and the `rsa-pss` key type is not supported. **Reading a key** (PEM, DER, JWK) has no size limit of its own. A two-prime private key whose factors differ in length is read like any other (a 1024-bit key with factors of 511 and 513 bits and a 2048-bit one with 1088 and 960 are pinned by the e2e `crypto_rsa_key_shapes_and_argument_types_match_node`); when one factor is longer than half the modulus length, rounded up, its private-key operations take several times as long as a balanced key's. Two kinds of key are refused: a private key whose private exponent is not below its modulus (`RSA private key parse: invalid exponent`, from every operation that needs the private half; an operation that needs only the public half takes it), and a key, public or private, whose public exponent is above 2^33 - 1 (`public exponent too large`). **Encrypting, decrypting, RSA-PSS and JWK export** work on any modulus up to 16384 bits, as in Node (256- to 16384-bit keys are pinned by the e2e `crypto_rsa_key_sizes_follow_node`). A public key above 16384 bits is `ERR_OSSL_RSA_MODULUS_TOO_LARGE` from `publicEncrypt` / `publicDecrypt` and `false` from an RSA-PSS `verify`, as in Node, but its JWK export is refused with the same error. **RSA PKCS#1 v1.5 signatures** (`sign` / `verify` / `createSign` / `createVerify` without PSS padding, and `subtle` `RSASSA-PKCS1-v1_5`) take a 2048- to 8192-bit key whose two factors are the same length and `sha256`, `sha384` or `sha512`: signing with a smaller or larger key, or one whose factors differ in length, throws a `TypeError` (`RSA key parse: TooSmall` / `TooLarge` / `InconsistentComponents`), verifying with one answers `false` or throws the same, and `sha1` is `unsupported RSA signing algorithm`. | Generates from 512 bits up (below that: `error:1C8000AB:Provider routines::key size too small`, with no `code`) with no 16384-bit ceiling (a 16385-bit request is accepted and generates), requires `modulusLength` to be an integer number (`ERR_INVALID_ARG_TYPE` / `ERR_OUT_OF_RANGE`), honours `publicExponent`, and has `rsa-pss`. Reads a private key whose private exponent is not below its modulus, and a key with a public exponent above 2^33 - 1, and uses them. Every operation works at every size it can read, down to the smallest and up to 16384 bits, and a public key above 16384 bits still exports as JWK. PKCS#1 v1.5 signatures take any key size and any digest. Probed on v22.22.2. |
| `createCipheriv` / `createDecipheriv` errors and cipher set | `update()` streams as Node's does (every byte for CTR and GCM, whole blocks for CBC and ECB, a padded decrypt keeping the last whole block until `final()`; pinned against v22.22.2 by the e2e `crypto_cipher_update_streams_like_node`). What differs is the edges: the ciphers are AES-128/256 in CBC, ECB, CTR and GCM only (any other name is a `TypeError` naming the set), a GCM tag is always 16 bytes (no `authTagLength`, and a shorter tag given to `setAuthTag` fails at `final()`), and every failure is a `TypeError` with oam's own message and no `code`: `data length N not a multiple of block size 16 (autoPadding is off)`, `ciphertext length N not a multiple of block size 16`, `cbc decrypt: invalid padding`, `gcm decrypt: authentication failed`, `Invalid state for operation setAAD`. | The full OpenSSL cipher list (`chacha20-poly1305`, AES-192, CCM, OCB, ...), `authTagLength`, and `Error`s carrying OpenSSL codes (`ERR_OSSL_WRONG_FINAL_BLOCK_LENGTH`, `ERR_OSSL_BAD_DECRYPT`, `ERR_CRYPTO_INVALID_STATE`; a failed GCM tag is `Unsupported state or unable to authenticate data`). Probed on v22.22.2. |
| `crypto.subtle` AES (`AES-GCM`, `AES-CBC`, `AES-CTR`) | 128- and 256-bit keys. A 192-bit key is a `NotSupportedError` at `encrypt` / `decrypt`, and AES-GCM takes the default 128-bit `tagLength` only: the other lengths WebCrypto defines are a `NotSupportedError`, on `encrypt` and `decrypt` alike. _(oam side read from source, not run.)_ | AES-192 too, and every `tagLength` WebCrypto defines. _(Not run.)_ |
| `crypto.createPublicKey` from private key material | Derives the public key for RSA, EC (P-256, P-384; PKCS#8 or SEC1 `EC PRIVATE KEY`), Ed25519 and X25519 keys, as do `verify` / `createVerify` when handed private key material (ssh2's `eddsaSupported` probe; #489). The key types oam has no natives for (Ed448, X448, DSA, P-521) throw rather than derive. | Derives the public key for every key type. |
| N-API function callback payloads (`napi_create_function`, `napi_define_class`, method / getter / setter descriptors) | Released after the function is collected, but not by the collector: the payload goes at that addon's next native entry (the next call into one of its functions), so an addon that creates functions without bound no longer grows memory for the life of the process. The payload of a function collected after the addon's last call stays until the runtime exits. Alpha, only reachable with `OAM_ENABLE_NATIVE_ADDONS=1`. _(Pinned by the `oam_engine` unit test `a_collected_function_releases_its_record_at_the_next_native_entry`; not compared with Node.)_ | Released with the function. _(Not measured.)_ |
| N-API async work (`napi_create_async_work`, `napi_queue_async_work`, `napi_cancel_async_work`, `napi_delete_async_work`) | Every one answers `napi_generic_failure` and does nothing: no work is created, `execute` and `complete` never run. Alpha, only reachable with `OAM_ENABLE_NATIVE_ADDONS=1`. _(source: `crates/oam_engine/src/napi.rs`)_ | Runs `execute` on the libuv thread pool and `complete` on the JS thread. |
| N-API threadsafe functions (`napi_create_threadsafe_function`, `napi_call_threadsafe_function`) | Creation answers `napi_ok` with a placeholder handle (napi-rs 2.x creates one during module init and panics if that fails). Every `napi_call_threadsafe_function` then answers `napi_ok` and drops the call: `call_js_cb` never runs, the `data` is never handed back, and `thread_finalize_cb` is never called on release, so an addon that delivers a result through one sees each call succeed while its JS callback or promise never settles. `OAM_NAPI_TRACE=1` reports the first dropped call on stderr. Alpha, only reachable with `OAM_ENABLE_NATIVE_ADDONS=1`. _(source: `crates/oam_engine/src/napi.rs`)_ | Queues the call and runs it on the JS thread; finalizers run on release. |
| N-API handle scopes (`napi_open_handle_scope` / `napi_close_handle_scope`, and the escapable pair) | No-ops that answer `napi_ok`: every `napi_value` an addon makes lives until the native entry that is running (the call into the addon, or its load) returns. An addon that opens and closes a scope per iteration to bound its handles in a long loop (building a large array, walking rows) still accumulates every handle until the call returns. Alpha, only reachable with `OAM_ENABLE_NATIVE_ADDONS=1`. _(source: `crates/oam_engine/src/napi.rs`; not measured against Node.)_ | Each scope frees its handles when it closes, so such a loop's handle memory stays flat. |
| N-API `napi_fatal_exception` | Hands the error to the process `'uncaughtExceptionMonitor'` and `'uncaughtException'` listeners, origin `'uncaughtException'`, and answers `napi_ok` when a listener takes it. When none does, the error becomes the pending exception and the call answers `napi_pending_exception`, so it leaves the native call as a throw: the JS that called the addon can catch it, and only when it does not does the process end through the uncaught-exception path. Alpha, only reachable with `OAM_ENABLE_NATIVE_ADDONS=1`. _(source: `crates/oam_engine/src/napi.rs`; not measured against Node.)_ | With no listener that takes it, the process ends; the calling JS cannot catch it. |
| N-API `napi_make_callback` | Calls the function as `napi_call_function` does. The async context (`context`, from `napi_async_init`) is ignored, and the microtasks and `process.nextTick` callbacks Node drains when the outermost such call returns are left to the runtime's next drain. Alpha, only reachable with `OAM_ENABLE_NATIVE_ADDONS=1`. _(source: `crates/oam_engine/src/napi.rs`; not measured against Node.)_ | Runs the call in the async context and drains ticks and microtasks as the outermost call returns. |
| `dgram` socket options (`addMembership`, `dropMembership`, `setBroadcast`, `setMulticastLoopback`, `setMulticastTTL`, `setTTL`, `setRecvBufferSize`, `setSendBufferSize`, `getRecvBufferSize`, `getSendBufferSize`) | No-ops that return without configuring the socket or validating their arguments; the two getters always return `65536`, whatever the socket's buffers are. _(source: the `dgram` `Socket` class in `js/node_compat.js`)_ | Configure the socket through libuv; the getters report the OS's buffer sizes. _(Not measured.)_ |
| `dgram` `socket.ref()` / `unref()`, and the connected-socket API | `ref()` and `unref()` return the socket and change nothing. A socket that is bound -- explicitly, or by its first `send()` -- keeps a native receive pending, and that holds the event loop open, so `socket.send(...); socket.unref()` (the metrics-client pattern) keeps the process running until the socket is `close()`d. `connect()`, `disconnect()` and `remoteAddress()` are absent, so the connected form `send(msg[, cb])` with no port fails argument validation. _(source: the `dgram` `Socket` class in `js/node_compat.js` and `op_udp_recv` in `crates/oam_engine/src/node_ops.rs`)_ | `unref()` lets the process exit with the socket open (measured on Node v26.13.1: a `send()` then `unref()` script exits); `connect()` / `disconnect()` / `remoteAddress()` and the port-less `send()` work. |
| `process.setSourceMapsEnabled(val)` | Validates `val` as Node does (`ERR_INVALID_ARG_TYPE` for a non-boolean) and changes nothing: source maps stay on either way (divergence 25), and `process.sourceMapsEnabled` is absent. _(source: `js/node_compat.js`)_ | Turns source-map translation of stack traces on or off; `process.sourceMapsEnabled` reports it. |
| `vm.SourceTextModule` | Supported behind `--experimental-vm-modules`: compile, `link` (including async linkers and import graphs), `evaluate`, `namespace`, `status`, `error`, `dependencySpecifiers`, and the `context` option. Not implemented: `vm.SyntheticModule`, `createCachedData`, `cachedData`, `importModuleDynamically`, `initializeImportMeta`, and `evaluate`'s `breakOnSigint` (`timeout` is enforced). The linker receives empty attributes (`{ attributes: {} }`): import attributes are not passed to it, and links are keyed by specifier only, so `import a from 'x' with { type: 'json' }` and `import 'x'` in the same module are one link. _(attributes: source, `crates/oam_engine/src/vm_module.rs`)_ | Same, plus the above. The linker receives each request's attributes (measured on Node v26.13.1: `{"attributes":{"type":"json"},"assert":{"type":"json"}}`). |
| `vm` contexts: a strict-mode assignment to an undeclared name | Creates the property on the context object: `vm.runInContext("'use strict'; x = 1", ctx)` sets `ctx.x`. The global's setter cannot tell such a store from `this.x = 1` / `globalThis.x = 1` (the V8 binding oam pins exposes no `This()` on the property callback), so it stores every write. _(source: `named_setter` in `crates/oam_engine/src/vm_context.rs`; not run.)_ | Throws `ReferenceError: x is not defined` (measured on Node v26.13.1). |
| `vm` `breakOnSigint` | Accepted and ignored. `timeout` IS enforced (a watchdog terminates execution and throws `ERR_SCRIPT_EXECUTION_TIMEOUT`, matching node's message), on `runInContext`, `runInThisContext`, `runInNewContext` and `SourceTextModule#evaluate`. | Also interrupts on SIGINT. |
| `util.inspect(promise)` | `Promise {}` for every promise. | `Promise { <pending> }` / `Promise { 1 }` / `Promise { <rejected> Error... }`. |
| `crypto.createHash` | `md5`, `sha1`, `sha224`, `sha256`, `sha384`, `sha512`. Anything else throws with the supported list in the message. | Also `sha3-*`, `blake2*`, `shake*`, `ripemd160`, ... |
| `crypto.createMac` / `getMacs` (node 26) | **Every family node's `getMacs()` lists is real** (`crates/oam_engine/src/crypto_mac.rs`): HMAC, CMAC (AES-128/192/256-CBC and DES-EDE3-CBC), GMAC (AES-128/192/256-GCM, any IV length), KMAC128 / KMAC256 (`kmac-128` / `kmac-256` too) with `customization` and `outputLength`, keyed BLAKE2b / BLAKE2s with `salt`, `customization` and `outputLength`, SipHash-2-4 (64- or 128-bit), Poly1305. Tags, node's argument checks in node's order, and the OpenSSL-shaped errors for bad key, customization, salt and output lengths and wrong cipher modes (`ERR_OSSL_INVALID_KEY_LENGTH`, `ERR_OSSL_INVALID_MODE`, ... with `library` / `reason`) match v26.13.1, pinned by conformance case 681 and the e2e `crypto_node26_mac_argon2_uuidv7`. **What differs:** HMAC takes the six digests `createHmac` takes (`md5`, `sha1`, `sha224`, `sha256`, `sha384`, `sha512`); any other, `sha3-256` or `sha512-256` included, is `ERR_OSSL_EVP_UNSUPPORTED`, which node reports only for a digest OpenSSL lacks. CMAC and GMAC know the AES and 3DES ciphers only, so a cipher outside those (CAMELLIA, SM4, ARIA) is `ERR_OSSL_EVP_UNSUPPORTED`. A key that is a non-secret `KeyObject` is refused with node's error, but the message names oam's `KeyObject` class where node's names `PrivateKeyObject` / `PublicKeyObject`. | Every digest and block cipher OpenSSL provides. |
| `crypto.argon2` / `argon2Sync` (node 26) | Argon2d, Argon2i and Argon2id (RFC 9106, version 0x13) through RustCrypto's `argon2`, byte-identical to v26.13.1 with and without `secret` and `associatedData` and node's parameter checks in node's order (conformance case 682). **What differs:** `associatedData` longer than 32 bytes is refused with an `Error` (`argon2: associatedData longer than 32 bytes is not supported by oam`), the `argon2` crate's limit. `argon2()` derives on the calling thread before its callback is queued, as oam's `scrypt` / `pbkdf2` callbacks do, where node runs the job on the libuv pool. `subtle.deriveBits` with `Argon2*` is absent. | Associated data up to 2^32 - 1 bytes; the async form runs on the threadpool; WebCrypto Argon2. |
| `crypto.randomUUIDv7` (node 26) | RFC 9562 version 7: a 48-bit millisecond timestamp then random bits, with node's options checks (conformance case 682). `disableEntropyCache` is validated and otherwise has no effect: oam draws fresh random bytes for every UUID, which is what node does with the option set. | Batches random bytes for UUIDs unless `disableEntropyCache` is set. |
| `X509Certificate#signatureAlgorithm` / `#signatureAlgorithmOid` (node 26) | The certificate's outer signature algorithm: OpenSSL's long name (`sha256WithRSAEncryption`, `rsassaPss`, `ecdsa-with-SHA384`, `ED25519`, ...) and the dotted OID, matching v26.13.1 (conformance case 686). The name comes from a table of the signature OIDs OpenSSL 3.5 names (RSA, RSA-PSS, DSA, ECDSA, the SHA-3 variants, EdDSA, ML-DSA, SM2); an OID outside it reads `undefined`, where node would still name any OID in OpenSSL's full objects table. | OpenSSL's whole objects table. |
| node 26 crypto additions oam does not have | `crypto.encapsulate` / `decapsulate` (ML-KEM, RSA and DHKEM key encapsulation), `crypto.parsePKCS12`, `KeyObject#toCryptoKey`, and the `SubtleCrypto` additions (`SubtleCrypto.supports`, `encapsulateBits` / `encapsulateKey` / `decapsulateBits` / `decapsulateKey`, `getPublicKey`) are **absent**, not stubbed: oam exposes no ML-KEM to JS (its ML-KEM-768 serves only the TLS key exchange) and no PKCS#12 export, and `crypto.subtle` is a plain object with no `SubtleCrypto` interface or `CryptoKey` class behind `toCryptoKey`. `getHashes()` / `getCiphers()` keep listing what oam ships (node 26 added aliases such as `sha-256` and `aes-*-gcm-siv`, which oam does not implement). `crypto.constants.RSA_SSLV23_PADDING` (2) is exported; no oam RSA operation takes it, as OpenSSL 3 takes none either. | Present. |
| `crypto.generateKeyPairSync` | `rsa`, `ec`, `ed25519`, `x25519` (#489; PEM, DER and JWK encodings, Ed25519 and X25519 JWKs as node writes them). EC curves P-256 and P-384 only. | Also `dsa`, `dh`, `ed448`, `x448`; all named curves. |
| `crypto.diffieHellman({ privateKey, publicKey })` | `x25519` and `ec` key objects (P-256, P-384), the private key PKCS#8 or SEC1; a private key object is taken as the public key, as in node. The argument checks and their errors are node's (`ERR_INVALID_ARG_TYPE`, `ERR_INVALID_ARG_VALUE`, `ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE`, `ERR_CRYPTO_INCOMPATIBLE_KEY`), and so are OpenSSL's for two curves (`ERR_OSSL_MISMATCHING_DOMAIN_PARAMETERS`) and for an X25519 peer of small order (`ERR_OSSL_FAILED_DURING_DERIVATION`); pinned against v22.22.2 by the e2e `crypto_diffie_hellman_x25519_sec1_ed25519_match_node` (#489). An OKP JWK is checked field by field in node's order (`key.crv`, `key.x`, `key.d`), and an X25519 SPKI or PKCS#8 that does not parse is refused at import with node's errors, pinned by the e2e `crypto_okp_jwk_and_x25519_import_errors_match_node`; a well-formed Ed448 / X448 JWK is refused as unsupported. A P-521 key is a `TypeError` naming the curve. | Also `dh`, `x448` and every named curve. |
| ECDSA `sign` / `verify` (`crypto.sign`, `createSign`, `createVerify`) | The signature is DER by default and r\|\|s with `dsaEncoding: 'ieee-p1363'`, as in Node, and the curve is the key's. **Digests: `sha256` and `sha384` only**, and signing pairs each curve with its own digest: P-256 with `sha256`, P-384 with `sha384`. The private key may be PKCS#8 or SEC1 (`EC PRIVATE KEY`, what ssh2 makes of an ECDSA key file; its scalar read as an integer, so a leading zero byte is accepted, as OpenSSL accepts it), PEM or DER (#489). Signing a mixed pair (a P-384 key with `sha256`, a P-256 key with `sha384`) throws `ECDSA sign: a P-384 key with sha256 is not supported ...`; verifying accepts all four pairs. `subtle.sign` / `subtle.verify` (always r\|\|s) have the same limits. | Any digest with any curve. |
| `crypto.pbkdf2` / `hkdf` digests | The six `getHashes()` lists: `md5`, `sha1`, `sha224`, `sha256`, `sha384`, `sha512`. | Every digest OpenSSL provides. |
| `KeyObject#export()` on an asymmetric key, no options | Returns the key's PEM string. | Throws `ERR_INVALID_ARG_TYPE`: `options` (`type` and `format`, or `format: 'jwk'`) is required. |
| Encrypted private keys (`cipher` / `passphrase` in `generateKeyPairSync`'s `privateKeyEncoding` or `KeyObject#export`'s options; an encrypted PEM given to `createPrivateKey`) | **Refused**: encrypted PKCS#8 is not implemented, so any `cipher` or `passphrase` on a private-key encoding throws `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, and so does `createPrivateKey` of a `-----BEGIN ENCRYPTED PRIVATE KEY-----` or a legacy `Proc-Type: 4,ENCRYPTED` PEM. A request for encryption never returns a plaintext key. (TLS `key` / `pfx` options are a separate path; entry 42.) _(source: `encodeKeyPem` and `createPrivateKey` in `js/node_compat.js`)_ | Writes `-----BEGIN ENCRYPTED PRIVATE KEY-----` (measured on Node v26.13.1 with `aes-256-cbc`) and reads encrypted PEM given its `passphrase`. |
| Key encoding `type` (`generateKeyPairSync`'s `publicKeyEncoding` / `privateKeyEncoding`, `KeyObject#export`) | Honoured: RSA converts between PKCS#1 and PKCS#8 / SPKI, EC converts SEC1 to PKCS#8, and `pkcs1` / `sec1` on the wrong kind of key is Node's `ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS` (`The selected key encoding pkcs1 can only be used for RSA keys.`). One conversion is missing: an EC key held as PKCS#8 written as `sec1` throws `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`. _(source: `encodeKeyPem` in `js/node_compat.js`)_ | Writes every container for every key it holds; an EC private key exports as `-----BEGIN EC PRIVATE KEY-----` with `type: 'sec1'` (measured on Node v26.13.1). |
| Callback forms of `pbkdf2`, `scrypt`, `hkdf`, `generateKeyPair`, `generatePrime`, `checkPrime` | **Run on the JS thread.** Each one does its whole computation synchronously, inside the call, and only defers the callback, so a long derivation (a password hash at a high iteration count) blocks the event loop for its duration. Argument errors of `pbkdf2`, `scrypt` and `hkdf` throw at the call, in Node's order (`pbkdf2` and `scrypt` check the callback last, `hkdf` first); every argument error of `generateKeyPair` and `checkPrime`, arrive through the callback; `generatePrime` throws a bad `size` at the call and reports its other errors through the callback. _(source: `js/node_compat.js`)_ | The work runs on the libuv thread pool and the call returns at once; argument errors throw synchronously (measured on Node v26.13.1: `pbkdf2` with `-1` iterations throws `ERR_OUT_OF_RANGE`). |
| `crypto.Certificate` (SPKAC) | A stub: `exportChallenge` and `exportPublicKey` return an empty `Buffer` and `verifySpkac` returns `false` for every input, a valid SPKAC included. For input that is not an SPKAC these are Node's answers (measured on Node v26.13.1: `false` and a 0-byte buffer). _(source: `js/node_compat.js`)_ | Parses the SPKAC: its challenge, its public key, and a real signature check. |
| `crypto.subtle` key usages | Checked at use: an operation whose usage the key does not list is an `InvalidAccessError`. A secret key (AES-GCM, AES-CBC, AES-CTR, AES-KW, HMAC, PBKDF2, HKDF) is checked when it is made too: `importKey`, `generateKey`, `deriveKey` and `unwrapKey` throw Node's `SyntaxError`s for a usage its algorithm does not allow and for an empty list. What differs: an asymmetric key's usages are not checked when it is made (`generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, ['encrypt'])` succeeds), and the usage list is kept as given, duplicates and order included. _(source: `js/node_compat.js`)_ | Also refuses an unsupported usage on an asymmetric key (measured on Node v26.13.1: `SyntaxError` `Unsupported key usage for ECDSA key`), and removes duplicates and sorts the list (`['decrypt','encrypt','encrypt']` becomes `['encrypt','decrypt']`). |
| `crypto.setFips` | Always throws `Cannot set FIPS mode in this environment`; `getFips()` is pinned to `0`. | Settable in a FIPS build. |
| `zlib.brotliCompressSync` / `brotliDecompressSync` | Throw, pointing at the async forms. | Supported. |
| `zlib` inflate: corrupt compressed data | The error has node's `code` (`Z_DATA_ERROR`) and `errno` (`-3`), but its message is `invalid deflate data` for every defect inside the deflate data except a copy from before the start of the output, which reads `invalid distance too far back` as in Node. Header, trailer, checksum and truncation errors carry zlib's own text. The inflater is miniz_oxide's, which reports one failure for all of them. | zlib names the defect: `invalid block type`, `invalid code lengths set`, `invalid distance code`, ... |
| `zlib` deflate: the `dictionary` option | Used as in Node -- the window starts with the dictionary, so the data copies from it; a zlib stream sets `FDICT`, carries the dictionary's Adler-32 and, with the default `strategy` and `windowBits`, the header's level bits as zlib writes them (see the `strategy` / `windowBits` / `memLevel` row for the rest), and inflates only with that dictionary (gzip takes the option and ignores it, as in Node) -- but the compressed bytes and size are miniz_oxide's, not zlib's, as they are without a dictionary: for 15.9 KB of Markdown after a 4 KB dictionary of the same text, `deflateSync` at levels 1 / 6 / 9 gives 8397 / 6593 / 6593 bytes where Node gives 7055 / 6578 / 6579. Either runtime inflates the other's output. A zlib-identical deflater is not in the dependency tree: flate2's zlib-rs backend (a new package) writes zlib-ng's bytes, which differ from Node's too. | zlib's bytes. |
| `zlib` gzip header: the OS byte | 255 (unknown) on every platform, as flate2's encoder writes it: `gzipSync('abc')` starts `1f 8b 08 00 00 00 00 00 00 ff`. The rest of the header (no mtime, name or comment; XFL 4 at levels 0 and 1, 2 at 9) is Node's. | zlib's `OS_CODE` for the build platform: `0a` on Windows (Node v22.22.2). |
| `zlib` `Gzip` / `Gunzip` / `Unzip` `.call(this, options)` (the `_handle` a subclass drives, pngjs's pattern for `Inflate`) | The handle is the zlib-wrapped deflater or inflater: `Gzip`'s writes a zlib stream (`78 9c`), not a gzip member, and `Gunzip`'s and `Unzip`'s read only a zlib stream, so a gzip member is `Z_DATA_ERROR` `incorrect header check`. The `dictionary` option is validated for all three, used by `Unzip`'s and ignored by `Gzip`'s and `Gunzip`'s, as in Node. `new zlib.Gzip()` and the other stream and one-shot forms are not affected. | `Gzip`'s handle writes a gzip member; `Gunzip`'s and `Unzip`'s read one. |
| `zlib` deflate: `strategy`, `windowBits`, `memLevel` | Validated as in Node, then ignored: every deflater uses the default strategy, a 32 KiB window and the default memory level, so the zlib header is always the one zlib writes for those defaults and the level the stream starts at (`78 01`, `78 5e`, `78 9c`, `78 da`, as in Node) -- `deflateSync('hello world hello', { strategy: 2 })` (or `3` or `4`) gives `78 9c` where Node gives `78 01` (zlib sets FLEVEL 0 for `Z_HUFFMAN_ONLY`, `Z_RLE` and `Z_FIXED`), `{ windowBits: 9 }` gives `78 9c` where Node gives `18 95`, and with a `dictionary` both give `78 bb` where Node gives `78 3f` and `18 b4` respectively. The body differs too: `Z_HUFFMAN_ONLY` and `Z_RLE` still find matches. `zlib.constants` carries `Z_FILTERED`, `Z_HUFFMAN_ONLY`, `Z_RLE` and `Z_FIXED` (and Node's other `Z_*`, mode and `BROTLI_*` names, less `ZLIB_VERNUM` and the `BROTLI_DECODER_ERROR_*` codes), so those names validate and are then ignored like the numbers. `params(level, strategy)` changes the level but not the strategy. Either runtime inflates the other's output. | The strategy, window size and memory level shape the stream and its header. |
| `zlib` inflate: `finishFlush: Z_BLOCK` | Read like the other non-finishing flushes: a one-shot inflate returns everything it decoded and a stream ends with it. (`Z_FINISH`, the default, fails a stream that stops short with `Z_BUF_ERROR` `unexpected end of file`; `Z_NO_FLUSH`, `Z_PARTIAL_FLUSH`, `Z_SYNC_FLUSH` and `Z_FULL_FLUSH` return what decoded, as in Node.) | zlib stops at the first block boundary, so a one-shot inflate under `Z_BLOCK` returns no output. |
| `zlib` deflate: `finishFlush` | Validated as in Node, but the deflaters always finish the stream, so `deflateSync(data, { finishFlush: Z_SYNC_FLUSH })` returns a complete stream with its trailer. | Ends the output with that flush: a sync-flushed stream with no final block or trailer. |
| `zlib` inflate: `windowBits` | Validated as in Node (8..15, or 0 / `null` for `Inflate`, `Gunzip` and `Unzip`), then ignored: every inflater reads with a 32 KiB window, so `inflateSync(deflateSync(data), { windowBits: 9 })` returns the data. | An `Inflate` or `Unzip` given a zlib header that declares a larger window than `windowBits` fails with `Z_DATA_ERROR` `invalid window size`. |
| `zlib` Brotli: `params` | Validated as in Node (keys 0..8, each once; number or boolean values; `BrotliDecompress` refuses all but 0 and 1 with `ERR_ZLIB_INITIALIZATION_FAILED`), then ignored: the encoder always runs at quality 4 with a 22-bit window. | `BROTLI_PARAM_QUALITY`, `BROTLI_PARAM_LGWIN`, `BROTLI_PARAM_MODE`, `BROTLI_PARAM_SIZE_HINT` and the rest shape the output; the default quality is 11. |
| `zlib` Brotli: the `dictionary` option (node v26) | Validated as in Node (a Buffer, TypedArray, DataView or ArrayBuffer; anything else, `null` included, is `ERR_INVALID_ARG_TYPE` after the `params` check), then ignored: the encoder makes a stream that needs no dictionary, which either runtime decodes with or without one, and the decoder fails on a stream that refers to a dictionary. Node 22 took no such option at all. | Attached to the encoder and decoder as a raw shared dictionary (`BrotliEncoderAttachPreparedDictionary`): the output refers to it and decodes only with it. |
| `zlib.brotliCompress` / `brotliDecompress`: `maxOutputLength` | Fails with Node's `ERR_BUFFER_TOO_LARGE`, but checked on the finished buffer: the whole output is produced first, so the option does not bound the memory a brotli bomb takes. The zlib one-shot decoders stop as the output passes it, as Node's do. | Stops as the output passes the cap. |
| `zlib` Brotli decode: corrupt data | Fails with a plain `Error`, `brotli stream write: Invalid Data`, with no `code` or `errno`. A brotli stream that stops short, or empty input, fails as in Node: `Z_BUF_ERROR`, errno `-5`, `unexpected end of file`. | An `Error` with an `ERR__ERROR_FORMAT_*` code and its errno (`brotliDecompress(Buffer.from('ffffffff', 'hex'))` gives `ERR__ERROR_FORMAT_PADDING_2`, `-15`), message `Decompression failed`. |
| `zlib` one-shot forms (`deflateSync`, `gunzip`, `brotliCompress`, ...): stream options | Checked as Node's engine checks them (`highWaterMark` and its readable / writable forms, then a truthy `signal`), and a callback form honours its `signal`: an abort before the output calls back `AbortError` with the reason as `cause`. Nothing else in the options reaches a stream, because the work is not done by one: a `transform`, `flush` or `final` function in the options is not called. The `info` engine is built without the `signal`. | The call runs on a stream built from the options, so such functions replace the stream's own (`zlib.deflate('x', { transform(c, e, cb) { cb(null, Buffer.from('zz')) } }, cb)` calls back 4 bytes, not the 9 of the deflated `'x'`). |
| `zlib` stream `params()` with writes before its callback | The `Z_SYNC_FLUSH` and the new level take their place in the write order: every write made after the `params()` call compresses at the new level. Writes made from the callback (or later) behave as in Node. | The level changes when the callback runs, so a write queued behind the flush goes at the old level, and one in progress then fails the stream: `deflate.params(6, 0, cb); deflate.end(data)` is `Z_STREAM_ERROR` (errno `-2`) `stream error`, and the same on a `Gzip` is `Z_OK` `unexpected end of file`. |
| `zlib` Brotli stream `params()` | Validated as in Node, then a no-op: the stream carries on. | Node's `BrotliCompress` inherits `params()` from the zlib streams; after it, the stream fails with `ERR_BROTLI_COMPRESSION_FAILED` `Compression failed`. |
| `zlib` stream `flush()`, `reset()`, `close()` | Absent on oam's zlib and brotli streams (`params()` flushes internally). `destroy()` and `end()` work. The zstd streams have all three, as in Node. | Present. |
| `zlib` zstd: `params[ZSTD_c_enableLongDistanceMatching]` of `2` | Accepted, as in Node, but applied as `0` ("auto") rather than "disable": the binding oam drives libzstd through takes the parameter as a boolean. The two differ only where libzstd's auto mode turns long-distance matching on (strategy `ZSTD_btopt` or above with a window of 2^27 or more), and there the compressed bytes differ while the data still round-trips. Every other zstd parameter value reaches libzstd 1.5.7 as Node passes it, so the compressed bytes are Node's. | Disables long-distance matching. |
| `zlib` zstd: a chunk changed while it is being compressed | The handle copies each chunk once, when it starts on it, and reads that copy until the chunk is consumed, so a write to the caller's buffer between two of the stream's libzstd calls (possible only with the asynchronous forms, which run each call on the thread pool) is not seen. Reading the caller's buffer afresh on every call would mean copying the unconsumed rest of the chunk once per 16 KiB output window, which is quadratic in the chunk's size. | Reads the caller's buffer in place on every call, so a later call sees the change. |
| `TextDecoder` | **utf-8 and windows-1252 only** (`fatal` and `ignoreBOM` honored on utf-8; windows-1252 is total, so neither applies). Both take the full standard label set for their encoding, so `latin1` / `iso-8859-1` / `ascii` resolve to windows-1252 as the standard requires. Any other label throws a `RangeError` with `code: 'ERR_ENCODING_NOT_SUPPORTED'`. | Also utf-16le/be, the ISO-8859-* family, the CJK legacy encodings, ... |
| Web streams: start / pull / write / ready ordering | **Matches node** (no longer a divergence). The controllers follow the standard's algorithms in node's shape: a `ReadableStream` makes its initial pull once `start()` settles and fills to its high-water mark; a `WritableStream` honors its strategy (`desiredSize`, `ready`, backpressure) and writes one chunk at a time after `start()`; a `TransformStream`'s readable side defaults to a high-water mark of 0, so `transform()` waits for a read. `size()` is consulted and validated as node validates it. `pipeTo()` / `pipeThrough()` follow node's `readableStreamPipeTo`: each step waits for the destination's `ready` and starts its write without awaiting it, so the destination fills to its high-water mark; errors and closes on either side, and `options.signal`, shut the pipe down with node's actions. Pinned microtask for microtask by `conformance/cases/298-web-streams-initial-pull.mjs`, `299-web-streams-writable-transform-backpressure.mjs` and `343-web-streams-pipe-to.mjs`. | Same. |
| `MessageChannel` / `MessagePort` | **In-process only.** The globals are the constructors `node:worker_threads` exports, and a port is node's `NodeEventTarget` (#401): queued until started (a `'message'` listener of any kind, or `start()`), `on()` handed the data and `addEventListener` / `onmessage` a `MessageEvent`, a batch delivered from the loop's pending phase with every tick and microtask a listener queued run before the next message, ref'd while it has a `'message'` listener, `close()` reaching the other end behind what was already sent, and `receiveMessageOnPort` taking from the queue (`conformance/cases/417-abort-plumbing.mjs`). What differs: a port cannot be transferred -- a `MessagePort` in a port's transfer list is a `DataCloneError` -- so a channel cannot span two threads; the hold on the loop is a timer, so `process.getActiveResourcesInfo()` lists a `Timeout` where node lists a `MessagePort`; `eventNames()` lists the types with listeners, without node's own `newListener` / `removeListener` entries; and `util.inspect(port)` prints oam's `EventTarget` form, not node's `MessagePort [EventTarget] { active, refed, ... }`. A worker's `parentPort.close()` does not end the worker while its receive is pending (its last `'message'` listener going does, as in node). A `MessagePort` inside a posted message (or passed to `structuredClone`) without being in the transfer list is cloned into a broken stand-in where node throws `DataCloneError` ("Object that needs transfer was found in message but not listed in transferList"), and `structuredClone` clones host objects node refuses (`URL`, `Headers`, `Response`, `URLSearchParams`, a `Proxy`) and keeps prototypes. `MessagePort` and `MessageChannel` are function constructors with node's `length`, own members and refusals, but without own `arguments` / `caller` (no oam function owns them; see divergence 63), and the `NodeEventTarget` / `EventTarget` methods under them are not enumerable as node's are. The abort `Event` (what `util.aborted` resolves with) has `isTrusted` false. | Ports transfer between threads; a native handle. |
| An error whose stack cannot be built; `util.format('%s')` | Inspecting an error whose `name` is a Symbol or a throwing getter prints `[object Error]` with its keys, as node's `formatError` does (#401), and `%s` inspects what node's `hasBuiltInToString` calls built in. What differs: thrown uncaught, such an error is reported as that inspect form (`[object Error] { name: Symbol(q) }`) where node prints `: s`; and the inspect form `%s` hands on still differs where `util.inspect` does -- a settled Promise at depth 0 `Promise {}` (node `Promise { 1 }`), and `Headers`, `AbortSignal`, `TextEncoder` and an `EventEmitter` print oam's internal fields. | Same as `util.inspect`. |
| `worker_threads.moveMessagePortToContext` | Throws `not supported in oam`. | Supported. |
| `new Worker(source, { eval: true })` | Throws `new Worker(source, { eval: true }) is not supported in oam` from the constructor. (Before #287 the source was resolved as a path and the constructor threw `worker script not found`.) A `data:` URL entry is not run either: it throws `ERR_INVALID_URL_SCHEME`. | Runs the source (or the `data:` URL) as the worker's script. |
| A Worker's JS stack depth (#395) | **A quarter to a third of node's worker depth.** Since #395 a worker thread has node's 4 MiB stack, so deep recursion through a sync op on a worker ends in a catchable `RangeError` and never aborts the process (conformance case 571). V8's JS limit on that thread is its default, ~984 KiB below where the isolate starts, as on the main thread. Measured on Windows 11 arm64, a bare `function r() { n++; r(); }` reaches 10,100-15,000 levels in an oam worker (it varies from run to run, debug and release alike) and 41,588 in a node v22.22.2 worker, every run. Matching it means handing V8 the thread's real stack bounds when the isolate is made (`CreateParams::set_stack_limit`, an `unsafe` call the v8 crate exposes, against the unsafe budget), so it waits on that decision. `resourceLimits.stackSizeMb` is not honoured either: every worker gets 4 MiB. | The worker thread is 4 MiB (`resourceLimits.stackSizeMb`), and V8's limit is moved to 192 KiB above the stack's end, so worker JS has ~3.8 MiB to recurse in. |
| Where deep JS recursion runs out (#395) | **Not at node's depth.** V8 sets the JS limit (~984 KiB below where the isolate starts) in both, but oam's frames for the same JS are not node's: on Windows 11 arm64 a bare `function r() { n++; r(); }` on the main thread reaches 10,100-11,700 levels in oam (varying from run to run) against node v22.22.2's 9,180 (every run). So JS-recursive walks that run out in node can finish in oam. `fs.cpSync(src, dst, { recursive: true, filter })` of a directory chain 1500 deep completes in oam where node throws `RangeError: Maximum call stack size exceeded`; at 2500 and 3000 deep both throw it. `fs.rmSync(dir, { recursive: true })` of a chain 1500 or 3000 deep completes in oam, whose removal is native and iterative, where node's JS rimraf (`internal/fs/rimraf`) throws `RangeError`. Without a `filter`, `cpSync` of either depth completes in both. What oam guarantees, as node does, is that running out ends in a catchable `RangeError` and never kills the process (conformance cases 570 and 571, and, on Windows, the e2e test of a 2500-deep `cpSync` with a filter, whose ~5000-character path is past PATH_MAX on macOS and Linux). | The JS-recursive walks (`cpSync` with a `filter`, `rmSync` recursive) throw `RangeError` once a chain is deep enough for node's frames, 1500 levels on Windows. |
| `new Worker(filename)`: how the entry runs | Found and run as Node does (#287, `conformance/cases/413-worker-entry-resolution.mjs`): `ERR_WORKER_PATH` for a string that is not absolute or `./` / `../`-relative; a missing entry makes the Worker, which emits `'error'` with `MODULE_NOT_FOUND` and exits 1; `.js` and a directory's index are searched; an unknown extension (`x.txt`, `x.js.`) runs as CommonJS, or fails `ERR_UNKNOWN_FILE_EXTENSION` in a `"type": "module"` package or when it has module syntax. A directory entry reads its package.json as Node's does: one that is not a JSON object fails `ERR_INVALID_PACKAGE_CONFIG`, and a `main` that resolves to nothing, with no index, fails `MODULE_NOT_FOUND` with Node's "Please verify that the package.json has a valid \"main\" entry" message and `path` / `requestPath`. Five differences remain: an extensionless entry (`bin`, `.hidden`) that Node runs as an ES module (in a `"type": "module"` package, or for its syntax) fails `unsupported module type`, oam's ES module host loading no extensionless file; a `.json` entry in a `"type": "module"` package runs (and does nothing) where Node fails `ERR_IMPORT_ATTRIBUTE_MISSING`; and a Windows `\\?\` entry path runs the file it names, where Node's main-entry realpath fails it with `EISDIR` `lstat 'C:'`; a bad `main` that falls back to the index runs it without Node's `DEP0128` deprecation warning (oam's `require()` of such a directory does not emit it either); and an entry run as CommonJS (`.cjs`, and the `x.txt` / `x.js.` / extensionless files #287 made runnable) has no dynamic `import()`: it rejects `oam: dynamic import('...') is not wired up on this entry path`, where Node's resolves. An error the entry's own code throws reaches `'error'` as an `Error` carrying oam's diagnostic text, not as the thrown object's class and properties. | The worker's error object, serialized, in every case. |
| `process.stdout` / `process.stderr`: the reader goes away (`EPIPE`) | The program exits 0, quietly -- including when a Windows pipe server disconnects (`ERROR_PIPE_NOT_CONNECTED`, which node names `EPIPE`). | `'error'` with `EPIPE`; with no listener the program dies of it. |
| `process.stdout` / `process.stderr`: other write errors | Reported with node's `code`, `errno` and `syscall`, in `fs.writeSync`'s shape everywhere: message `EBADF: bad file descriptor, write`, keys `errno, syscall, code`. A read-only pipe as stdout on Linux / macOS is `EBADF`. | On a terminal or a unix pipe or socket, the stream's shape: `write EPIPE`, keys `errno, code, syscall`. A read-only pipe as stdout is `EPIPE` (libuv refuses a stream it cannot write). |
| `process.stderr` that refuses writes, Linux / macOS | Silent: Rust's stderr reports `EBADF` as success. | `EBADF` on the write callback and as `'error'`. |
| `console.log` on a stdout that refuses writes | Quiet every time: console writes to the descriptor directly and never raises. | The first failure is swallowed; on a stdout that fails synchronously the next `console.log` raises an unhandled `'error'` and ends the process. |
| `fs.writeSync(1)` on a full non-blocking pipe, Linux / macOS | Waits for the reader and writes everything. | Returns a short count (65536 measured), or throws `EAGAIN` when the pipe is already full. |
| `fs.Stats` | **Complete.** Every field node reports is populated — `dev`, `ino`, `nlink`, `uid`, `gid`, `rdev`, `blksize`, `blocks`, `mode`, `ctimeMs` — from `st_*` on POSIX and from the file handle on Windows (`uid`/`gid`/`rdev` are 0 there, as they are in node). Verified byte-identical to node on win32 for values, key order, `for...in`, inspect and `JSON.stringify`. **Matches node** (no longer a divergence) for `bigint: true` too, in every stat form: a `BigIntStats` with exact 64-bit fields and the `*Ns` times, and the `*Ms` times keep node's sub-millisecond fraction (#392). | Same. |
| `fs.lstat` of a symlink, Windows | `size` is 0 (both forms). | `size` is the byte length of the link target. |
| `fs.watchFile` | The listener fires only when `mtimeMs` changes; a chmod, and the file being deleted, report nothing. `persistent: false`, `ref()` and `unref()` are honoured (they move the poller's timer). The return value is a plain object with `close` / `ref` / `unref`, one per call. | libuv's fs_poll fires on any change to the stat (mode, size, ctime, ...), and on deletion with an all-zero `curr`. The return value is a `StatWatcher`, an `EventEmitter` shared by every `watchFile` of the same path, with the listener on its `'change'` event. |
| `process.resourceUsage()` | Three of the sixteen fields are measured: `userCPUTime` and `systemCPUTime` are `process.cpuUsage()`'s (microseconds), and `maxRSS` (kilobytes) is the largest resident set a `resourceUsage()` call has read so far -- the current set at each call, so a lower bound of the real peak. The other thirteen (page faults, `fsRead` / `fsWrite`, context switches, ...) are 0. | All sixteen from `uv_getrusage`: `maxRSS` is the kernel's peak, and the counters the platform keeps are live (on Windows: the CPU times, `maxRSS`, `majorPageFault`, `fsRead`, `fsWrite`). |
| `process.report` | **Not implemented**, and it does not say so: `getReport()` returns `{}` and `writeReport()` writes no file and returns `""`. The settings properties (`directory`, `filename`, `compact`, `signal`, `reportOnFatalError`, `reportOnSignal`, ...) are fixed values with nothing behind them. _(source: `js/node_compat.js`)_ | `getReport()` returns the diagnostic report object and `writeReport()` writes the report and returns the file name. |
| `process.memoryUsage().arrayBuffers` | Always `0`: oam has no counterpart to the ArrayBuffer allocator Node reads it from. `rss`, `heapTotal`, `heapUsed` and `external` are measured. _(source: `js/node_compat.js`)_ | The bytes held by ArrayBuffers and SharedArrayBuffers. |
| `process.threadCpuUsage()` | Process-wide: it returns `process.cpuUsage()`'s figure, so in a worker thread, and on the main thread of a process with busy workers, it counts every thread's CPU time. The `prevValue` argument is validated as `cpuUsage`'s is. _(source: `js/node_compat.js`; there is no per-thread CPU clock native.)_ | The calling thread's own CPU time. |
| `process.availableMemory()` / `process.constrainedMemory()` | `availableMemory()` is `os.freemem()`; `constrainedMemory()` is 0. No cgroup limit is read, so in a memory-limited Linux container both are the host's view. | `uv_get_available_memory` / `uv_get_constrained_memory`. `availableMemory()` equals `os.freemem()` outside a cgroup limit (measured on Windows and on Linux) and is the cgroup's remaining allowance inside one. `constrainedMemory()` is 0 on Windows; on Linux it is the cgroup limit, and 18446744073709552000 (no limit) was measured on v22 under WSL. |
| `fs.fstat` on a closed but in-range descriptor | `EBADF` reaches the callback on the next tick, ahead of stats queued earlier, with a multi-line stack. | `EBADF` arrives from the threadpool in submission order, with a one-line stack. |
| `fs.openAsBlob` / `fs.openAsBlobSync` | **Matches node** (#373, #374; v26.13.1) apart from the one case here: the call validates (`options.type` defaulted only when absent) and stats the file synchronously, so every failure throws at the call -- the stat's own system error (`ENOENT ... stat '<path>'`), a `--permission` denial its own `ERR_ACCESS_DENIED`; the Blob is file-backed, read only when it is, and each read fails `NotReadableError` once the file's size or the nanosecond part of its mtime differs from the call's stat (node's `CheckModified`); slices, Blobs made of it and bodies keep the file part; `\\.\NUL` is a 0-byte Blob (#383). Conformance cases 77, 407, 521, 522 and 524. What differs: a bare DOS device name given as a relative path (`openAsBlob('NUL')`, Windows) is resolved against the working directory, as `fs.statSync` resolves it in both runtimes. | node's binding stats that path unresolved, so `openAsBlob('NUL')` is the NUL device's 0-byte Blob. |
| `os.cpus()[n].times` | **Matches node** (#441). Each entry's `times` are the cumulative milliseconds per state libuv reports: on Windows from `NtQuerySystemInformation(SystemProcessorPerformanceInformation)` (system time is kernel time minus the idle it includes; `nice` is 0), on Linux from the `cpuN` lines of `/proc/stat` (user, nice, system, idle and irq at 10 ms a tick; iowait, softirq and steal are not added), on macOS from `host_processor_info` (`irq` is 0). The entry count is the OS's online CPU list, as in node, where the old array was sized by `os.availableParallelism()` (on Linux the affinity- and cgroup-aware count). Conformance case 576. What differs is in `model` and `speed` only: on Linux, `speed` falls back to `/proc/cpuinfo`'s "cpu MHz" where cpufreq is absent (most VMs), every CPU reports its own block's model, whole, and the model markers libuv compiles in per architecture are all tried, so an aarch64 block that also carries a "model name" line is named from it; on Windows a CPU whose registry key is unreadable reuses CPU 0's model and speed (CPU 0 itself falls back to the `PROCESSOR_IDENTIFIER` environment string and speed 0); on Apple Silicon, `speed` is the frequency sysinfo finds (the power manager's top voltage state) _(source)_. | Same counters. On Linux, `speed` is 0 without cpufreq, every CPU carries the first block's model and a name is cut at 63 bytes; on aarch64 Linux a core is named only when libuv's part table lists it ("unknown" otherwise -- oam uses the same table); on Windows one unreadable key makes the whole call return `[]`; on Apple Silicon, `speed` is a hard-coded 2400. |
| `os.loadavg()` | **Matches node** (#441): the 1, 5 and 15 minute averages, from `/proc/loadavg` on Linux and `getloadavg` on macOS, and `[0, 0, 0]` on Windows, where libuv cannot compute one either. Conformance case 577. | Same. |
| `node:v8` `serialize`/`deserialize` | **The value round-trips; the bytes are not V8's.** The buffer is the two V8 header bytes followed by oam's own JSON description of the value graph, so `v8.deserialize(v8.serialize(x))` gives what node's gives -- `Map`, `Set`, `Date`, `RegExp`, `BigInt`, `undefined`, `NaN` / `-0`, typed arrays, `Buffer`, `ArrayBuffer`, boxed primitives, errors, array holes, cycles and shared references, a class instance as a plain object -- and a function, symbol, `Promise` or `WeakMap` throws `<value> could not be cloned.` as node's does. What differs: a buffer written by node's `v8.serialize` cannot be read (`deserialize` throws `Unable to deserialize cloned data: the buffer was not written by oam's v8.serialize`), and node cannot read oam's; the buffer is larger than V8's (binary data is base64 inside JSON); `Serializer` / `Deserializer` have `writeHeader` / `writeValue` / `releaseBuffer` and `readHeader` / `readValue` only (no raw `writeUint32` / `readDouble` family, no `_writeHostObject` hooks), and `DefaultSerializer` / `DefaultDeserializer` are not exported; own non-index properties of an array, and properties added to a `Map`, `Set` or error, are not carried. (Before this the payload was plain `JSON.stringify`: a `Map` came back `{}`, a `Date` a string, a typed array an index object, silently; a buffer an older oam wrote that way is still read.) | V8's ValueSerializer wire format, readable by any node with a compatible V8. |
| `v8.getHeapSpaceStatistics()` / `v8.getHeapCodeStatistics()` | **Not measured**: `[]` and three zero fields (`code_and_metadata_size`, `bytecode_and_metadata_size`, `external_script_source_size`; node's fourth, `cpu_profiler_metadata_size`, is absent). `v8.getHeapStatistics()` is V8's own. | V8's per-space and code statistics. |
| `v8.cachedDataVersionTag()` | An integer derived (FNV-1a) from the linked V8 version, the architecture and the platform -- it changes when a V8 upgrade would invalidate cached data, which is all the tag is for, but it is not V8's own tag and does not reflect V8 flags or CPU features. | V8's `ScriptCompiler::CachedDataVersionTag`. |
| `vm.Script#createCachedData()`, the `cachedData` / `produceCachedData` options | No code cache is produced or consumed: `createCachedData()` returns an empty `Buffer`, the options are ignored, and `script.cachedDataRejected` / `cachedDataProduced` are never set. | A V8 code cache, accepted or rejected on the next compile. |
| `vm.measureMemory()` | Resolves at once with `total.jsMemoryEstimate` = the isolate's used heap (`v8.getHeapStatistics().used_heap_size`) and `jsMemoryRange` = `[0, that]`: a measured upper bound for any one context, not V8's per-context measurement. `mode` and `execution` are ignored (no `current` / `other` breakdown), and no `ExperimentalWarning` is emitted. | V8's `MeasureMemory`, resolved after the next GC (or at once with `execution: 'eager'`). |
| `v8.startupSnapshot` | oam does not build userland startup snapshots, so `isBuildingSnapshot()` is `false` and `addSerializeCallback`, `addDeserializeCallback` and `setDeserializeMainFunction` throw `ERR_NOT_BUILDING_SNAPSHOT`, as node's do outside `--build-snapshot`. `--build-snapshot` / `--snapshot-blob` are not implemented (`docs/design/app-startup-snapshot.md`). | The same refusals in a normal run; real snapshot building under `--build-snapshot`. |
| `perf_hooks.performance.eventLoopUtilization()` | **Not measured**: always `{ idle: 0, active: 0, utilization: 0 }`. The loop does not account its idle time. (node returns the same zeros only before the loop has started.) | libuv's idle-time accounting. |
| `perf_hooks` `PerformanceObserver` delivery and `supportedEntryTypes` | **Synchronous, one entry per call.** The callback runs inside `performance.mark()` / `measure()`, with a list holding that one entry, so code that reads what it collected in the same tick sees it; with `buffered: true` the callback runs inside `observe()` with the buffered entries. `PerformanceObserver.supportedEntryTypes` is `['mark', 'measure']`. The oam e2e tests `perf_hooks_observer`, `perf_hooks_observer_buffered` and `perf_hooks_observer_entry_types_buffered` pin this delivery. _(source: `_notifyObservers` in `js/node_compat.js`)_ | Queued and batched: nothing is delivered in the tick of the `mark()`, and the entries arrive later in one callback (measured on Node v26.13.1: 0 callbacks in the same tick, then one callback with all 4 entries of a mark / mark / measure / mark sequence; a `buffered` callback also runs after `observe()` returns). `supportedEntryTypes` is `dns, function, gc, http, http2, mark, measure, net, quic, resource`. |
| `perf_hooks.createHistogram()` / `monitorEventLoopDelay()` | Real, with node's surface (`record`, `recordDelta`, `add`, `count`, `min`, `max`, `mean`, `stddev`, `exceeds`, `percentile()`, `percentiles`, `reset`, the `BigInt` forms, `enable()` / `disable()`) over an exact value-to-count table. For the same recorded values the statistics equal node's wherever node's HdrHistogram (three significant figures) is exact -- values up to a few thousand; past that node's `min` / `max` / percentiles are bucket-rounded and oam's are the recorded values. `monitorEventLoopDelay` samples with an unref'd `setInterval` at `resolution` ms and records the nanoseconds between firings, as node's timer does. `createHistogram`'s `lowest` and `figures` options are ignored (`highest` is honoured: larger values count in `exceeds`). The classes are not exported and a histogram cannot be posted to a worker. | HdrHistogram-backed; cloneable across threads. |
| `perf_hooks.createSlidingWindowHistogram` / `timerify` / `eventLoopUtilization` / `importHistogram` (node 26) | `createSlidingWindowHistogram` is real: a ring of `chunks` histograms rotated every `recordsPerChunk` records or every `chunkDuration` ms (a time window's elapsed chunks expire on `record()` and on `snapshot()`), with node's option and record checks; `snapshot()` merges the live chunks into a plain `Histogram` with the exact-table statistics of the row above. `timerify` (top level and on `performance`) is node's: the fixed name / length, construct forwarding, promise pass-through, nanoseconds rounded up into `options.histogram`, and a `'function'` entry whose detail and indexed properties are the call's arguments; the entry is an own-property `PerformanceEntry` delivered to observers synchronously, as oam's mark / measure entries are, where node's is a `PerformanceNodeEntry` delivered on a later tick. `eventLoopUtilization` at the top level is `performance.eventLoopUtilization` (not measured, row above). Pinned by conformance case 685. **`importHistogram` is absent**, as are node 26's new `Histogram` statistics members (`export`, `ksTest`, `qrde`, ...): `importHistogram` reads node's CBOR serialization of an HdrHistogram's buckets, which oam's exact-value histogram does not have. | HdrHistogram-backed windows, `export()` / `importHistogram()`. |
| `os.constants.dlopen` | Absent: `os.constants` has `UV_UDP_REUSEADDR`, `signals`, `errno` and `priority`, but no `dlopen` group, since oam has no `dlopen` to pass `RTLD_*` flags to (`process.dlopen` loads N-API addons only; divergence 2). _(source: `js/node_compat.js`)_ | `dlopen` holds the host's `RTLD_*` flags (an empty object on Windows; measured on Node v26.13.1). |
| `detached: true` on Linux and macOS (`spawn`, `spawnSync`) | **Honoured**: the child starts a new session (`setsid` in the `pre_exec` hook), its own process group and no controlling terminal, as under Node. Terminal signals sent to oam's process group (Ctrl+C's `SIGINT`, the hangup `SIGHUP`) do not reach it, and a child that keeps the terminal's descriptors (`stdio: 'inherit'`) has no controlling terminal to open — `/dev/tty` answers `ENXIO` instead of the child landing in the terminal's background process group and stopping on a tty read. The extra-fd/argv0 spawn path (`child_unix.rs`) does the same, inside its existing `pre_exec` hook. _(On Windows `detached` is honoured fully; see divergence 53 for the console.)_ | `setsid()`s the child (a new session and process group), so terminal signals sent to the parent's process group do not reach it, and a detached child has no controlling terminal. |
| `child.ref()` / `child.unref()` (`child_process`) | **Honoured** for the child's parked wait: `unref()` takes it out of the event loop's reference count, so `spawn(cmd, { detached: true, stdio: 'ignore' }).unref()` lets the parent exit while the child runs, and `ref()` puts it back. A piped child still holds the loop through its stdio reads, as node's does (measured on node v26.15.1). What differs: `process.getActiveResourcesInfo()` (and `_getActiveHandles()`) never lists a child -- node shows `ProcessWrap` while it is referenced and drops it on `unref()`, and flips its `PipeWrap` entries for piped stdio; oam lists neither, so a program that inspects the active-resource list to see a child's ref state sees nothing either way. | `unref()` takes the child out of the loop's reference count. |
| `node:v8` heap snapshots | **Real.** `getHeapSnapshot()` is a `HeapSnapshotStream` (a `Readable` of Buffers) and `writeHeapSnapshot()` writes the file and returns its name as node's does -- node's generated `Heap.<date>.<time>.<pid>.<threadId>.<seq>.heapsnapshot` in the cwd, its `seq` one process-wide counter, and inside a worker too. The JSON is V8's own serializer's, so Chrome DevTools loads it; oam links V8 15, so the document is V8 15's where node 22 writes V8 12.4's: `snapshot` carries an extra `extra_native_bytes`, `meta.node_fields` has no `trace_node_id` (six fields per node, not seven), and `meta.location_fields` adds `script_object_index`. A consumer that reads the layout from `meta`, as DevTools does, loads both; one that hardcodes seven fields per node misreads oam's. What differs: the `exposeInternals` and `exposeNumericValues` options are validated as node validates them and then ignored -- the v8 crate takes every snapshot with V8's default options -- and `worker.getHeapSnapshot()` rejects a running worker with `ERR_METHOD_NOT_IMPLEMENTED` (one not yet online, terminated or exited with node's `ERR_WORKER_NOT_RUNNING`): node interrupts the worker's isolate from the parent, and oam's worker has no cross-thread request to do that with. `v8.setHeapSnapshotNearHeapLimit()` and the `--heapsnapshot-signal` / `--heapsnapshot-near-heap-limit` flags are not implemented: the export is missing (it is on the surface-gaps list), and oam's CLI rejects both flags as unknown options rather than accept them and write nothing. Conformance case 425. | Both options honoured; `worker.getHeapSnapshot()` streams the worker's heap; the near-limit API and both flags write snapshots. |
| `node:inspector` `Session` | **Not backed in-process.** `post()` fails the request with `ERR_INSPECTOR_NOT_AVAILABLE` rather than invoking the callback with an empty CDP result — a fabricated success is worse than a refusal, because the caller reads it as "the command ran and returned nothing". `url()` no longer answers a fixed `ws://127.0.0.1:9229/0` for a socket that was never bound. The real inspector is a CLI flag: `oam run --inspect` / `--inspect-brk`. | Full CDP over the in-process session. |
| `inspector.DOMStorage` (node 26) | Absent: it is a CDP domain of the in-process inspector, which oam does not back (row above). | Present. |
| Web Storage: `localStorage`, `sessionStorage`, `Storage` (node 26) | **Off by default**, because oam has no SQLite: node backs Web Storage with SQLite and defaults `--experimental-webstorage` to whether it was built with it, so oam behaves as node built without SQLite -- no `Storage`, `localStorage` or `sessionStorage` global at all (`'sessionStorage' in globalThis` is `false`; node's own `test/common` counts `sessionStorage` as a leaked global unless `common.hasSQLite`). `--experimental-webstorage` / `--webstorage` (argv, `NODE_OPTIONS`, a Worker's `execArgv`; the last toggle wins, as in node) turn on an in-memory `sessionStorage`, an oam extension such a node cannot provide: a `Storage` for the life of the process with node's semantics measured on v26.13.1 -- string keys and values, named properties (shadowed by names the prototype chain has), keys in node's SQLite order (UTF-16LE bytes), a 5 MiB key-plus-value quota counted in UTF-16 code units whose overflow is a `QuotaExceededError` that leaves the old value, node's arity and brand errors, and a replaceable global (conformance case 683, which runs both runtimes with `--webstorage` and `--no-webstorage`). `localStorage` is then `undefined` with node's one-time `ExperimentalWarning`, which is what node does without `--localstorage-file`: oam has no `--localstorage-file`, so it has no persistent `localStorage` at all. The instances are Proxies over a `Storage.prototype` object, so `util.types.isProxy(sessionStorage)` is `true` (node's are interceptor objects); `util.inspect` renders them as node does. | On by default (built with SQLite): `sessionStorage` in memory, `--localstorage-file` gives a SQLite-backed persistent `localStorage`; `--no-webstorage` removes all three. |
| `worker_threads.locks` / `navigator.locks` (Web Locks, node 26) | **Absent.** node's `LockManager` is process-wide -- one lock table every worker thread shares, which is what makes it useful for coordinating workers -- and oam has no cross-isolate lock table to put behind it. A per-thread `LockManager` would let two workers each hold the same exclusive lock with no error, so oam does not ship one. `Navigator` has no `locks` getter for the same reason. | Present. |
| `node:test` `expectFailure` / `getTestContext` (node 26) | Both are real in oam's TAP-lite runner: `test.expectFailure()` and the `expectFailure` option (`true`, a label string, a matcher -- function, `RegExp` or an object validated as `assert.throws` validates -- or `{ label, match }`), inherited from a `describe`'s option; a matching failure passes and a pass or a mismatched failure fails, reported with node's `# EXPECTED FAILURE[ label]` TAP directive. `getTestContext()` is the running test's context across its awaits (an `AsyncLocalStorage`), `undefined` outside a test. A `describe` carrying `expectFailure` is not itself reported (oam's runner does not report suites), so node's suite-level `test was expected to fail but passed` line has no counterpart. | Also reports the suite. |
| `node:sqlite`, `node:ffi`, `node:sea` | **Absent.** `import()` rejects with oam's `OAM-MOD0006` error (`'node:sqlite' is a Node builtin module that oam does not implement yet`; `node:ffi` reads as an unknown builtin) and `require()` throws `MODULE_NOT_FOUND`, where node 26 would throw `ERR_UNKNOWN_BUILTIN_MODULE` for a builtin it lacks. `node:sqlite` would need SQLite itself linked in; `node:ffi` is raw `dlopen` / `dlsym` and pointer access, which oam's permission model and its no-new-`unsafe` budget do not admit; `node:sea` reads a single-executable blob that `oam compile` does not produce in node's format (`oam compile` is oam's own single-file binary). | Present; `node:ffi` loads without a flag on v26.13.1 (with an `ExperimentalWarning`) and `--no-experimental-ffi` removes it. |
| `v8.setHeapProfileNearHeapLimit`, `v8.startCpuProfile`, `v8.startHeapProfile` (node 26) | Absent: they hand back V8 CPU / sampling-heap profiles through node's inspector-side profiler plumbing, which oam does not have. `v8.writeHeapSnapshot` / `getHeapSnapshot` are real (row above). | Present. |
| `zlib` ZIP archives (node 26: `ZipFile`, `ZipEntry`, `ZipBuffer`, `createZipArchive` / `createZipArchiveSync`, `zipFiles`, `getMaxZipContentSize` / `setMaxZipContentSize`) | Absent. | Present. |
| `URLPattern` (node 26 global and `url.URLPattern`) | Real: the WHATWG parser is denoland's `urlpattern` crate and matching runs the spec's per-component regular expressions on V8's RegExp with the `v` flag. Over the 352 entries of the WPT URLPattern data the crate ships, the pattern strings, `test()` and `exec()` results equal v26.13.1's for 351 (conformance case 687 pins the argument handling, result shape and errors). **What differs:** a component's `groups` object lists the groups in pattern order (the spec's ordered map); node's come out in its hash map's order, so `/:product/:endpoint` gives `{ endpoint, product }` there and `{ product, endpoint }` here -- the same keys and values. That hash order is itself platform-dependent (measured on v26.13.1: win32 insertion order, darwin and linux different permutations of the same keys), which is why case 687 sorts the keys before printing. URLs are parsed by the `url` crate rather than ada; both are WHATWG URL parsers. | ada's URLPattern. |
| `process.on('SIG...')` | **Nine signals on POSIX**: `SIGINT`, `SIGTERM`, `SIGHUP`, `SIGQUIT`, `SIGUSR1`, `SIGUSR2`, `SIGWINCH`, `SIGCONT`, `SIGTSTP`. A listener for any other real signal (`SIGPIPE`, `SIGALRM`, `SIGCHLD`, `SIGTTIN`, `SIGXCPU`, ...) is accepted and never called, and the signal keeps its OS default action -- `process.on('SIGALRM', fn)` does not stop a `SIGALRM` from ending the process. On Windows the set is libuv's: `SIGINT` (Ctrl+C), `SIGBREAK` (Ctrl+Break) and `SIGHUP` (console close). | Every signal libuv can watch runs its listener in place of the default action. |
| `node:trace_events` | `createTracing().enable()` succeeds but `getEnabledCategories()` stays empty — there is no trace backend. | Real tracing. |
| `node:repl` | Importable for inspection (`REPLServer`, `builtinModules`), but there is no in-process REPL: `repl.start()` throws `ERR_METHOD_NOT_IMPLEMENTED`. The interactive REPL is the `oam repl` command. | A full REPL server. |
| `node:readline` | `createInterface` / `Interface` (lines, `question()`, the async iterator), `clearLine` / `clearScreenDown` / `cursorTo` / `moveCursor`, and `emitKeypressEvents`, which decodes a stream's data into node's `'keypress'` `(str, key)` events by node's key tables. Not node's full line editor (no history and no `completer`). `emitKeypressEvents` decodes each chunk on its own: an escape sequence split across two reads is not rejoined, and an `ESC` ending a chunk is reported as `escape` at once where node waits 500 ms for the rest of a sequence. | Full. |
| Web globals | Missing vs Node 26: `CompressionStream`, `DecompressionStream`, `Crypto`, `CryptoKey`, `SubtleCrypto`, `Performance`, `PerformanceObserver` (and the `Performance*` entry classes), and the `ReadableStream*`/`WritableStream*`/`TransformStream*` controller and reader constructors. The lowercase instances (`crypto`, `performance`) are present, `Navigator` is node 26's interface behind `navigator` (with oam's own `userAgent`, `oam/<version>`), and `getReader()` works — only the constructors are unexposed. | Present. |
| `ReadableStream` byte streams | `new ReadableStream({ type: 'bytes' })` queues as node's byte controller does -- a high-water mark of 0 unless the strategy names one, `desiredSize` counted in bytes, a chunk that is not an `ArrayBufferView` refused with node's `ERR_INVALID_ARG_TYPE` before anything is queued (the stream stays readable, and a read already waiting is not handed it), and every chunk handed to a reader a `Uint8Array` over the enqueued view's bytes -- so it pulls exactly when node's does and reads what node's reads. BYOB reads are node's (#372): `getReader({ mode: 'byob' })` gives a reader whose `read(view, { min })` transfers the view's buffer and is filled from the queue -- at most the view, across chunks, the rest left queued, whole elements only -- or waits for an enqueue or for the source's answer through `controller.byobRequest` (`view`, `respond()`, `respondWithNewView()`); a close with a read pending leaves it for `respond(0)`, as node's does, and `tee()` of a byte stream is node's `ReadableByteStreamTee` (two byte streams, a copy for the other branch). Conformance case 520. What it lacks: `source.autoAllocateChunkSize` is read and 0 refused as node refuses it, but a default read is given no `byobRequest` to fill; an enqueued view's buffer is not transferred (node detaches it, so the caller's view reads `byteLength` 0 afterwards), so the chunk a reader gets shares memory with the enqueued view, and an enqueued `Uint8Array` is handed on as the same object where node hands on a new view; a zero-length chunk is accepted where node throws `ERR_INVALID_STATE` (`chunk ArrayBuffer is zero-length or detached`); and the reader, request and controller classes are not globals (the row above). The byte streams the runtime builds -- `fetch` response bodies, `Response`/`Request` bodies (but for one made from an async iterable, a default stream in node v26.13.1's undici 8, so a BYOB reader of it is refused there as here), `Blob#stream()`, `fsPromises.FileHandle.readableWebStream()` -- are byte streams in this sense, as node's are, so none of them reads before a read asks; default-reader and `for await` consumption match byte for byte (`readableWebStream()` on node's 16384-byte `autoAllocateChunkSize` boundaries, from the handle's current cursor), and a BYOB read of `readableWebStream()` reads into the view, as node's does. | `autoAllocateChunkSize` and buffer transfer on enqueue. |

### 58. `worker_threads`: a Worker's options and its fatal exit, what still differs

Matching node v22.22.2 (no longer divergences; conformance cases 490 and 491):

- **A Worker's process flags (#370).** A Worker given neither `env` (other than `SHARE_ENV` or
  `process.env` itself) nor `execArgv` shares its creator's options (the creating worker's own,
  when a worker creates it); given either, it starts from
  node's defaults, takes `NODE_PENDING_DEPRECATION` and `NODE_OPTIONS` from the environment it is
  given (its creator's, when it is given none), then its `execArgv` (its creator's
  `process.execArgv`, when it is given none). `NODE_NO_WARNINGS` is read from the worker's own
  `process.env`. This covers the per-environment flags oam has: `--no-warnings`,
  `--no-deprecation`, `--pending-deprecation`, `--disable-warning`, `--redirect-warnings`,
  `--trace-require-module`, `--[no-]webstorage` / `--[no-]experimental-webstorage` and the
  `--tls-min/max-v1.x` defaults. `--title` and
  `--zero-fill-buffers` are the whole process's.
- **`stderr: true` (#370).** What the worker writes to `process.stderr`, the default warning
  printer included, goes to `worker.stderr`.
- **A fatal run (#399 items 3 and 4).** The worker emits `'exit'` with 1 on its own `process`
  before the parent's `'error'` (nothing an `'exit'` listener queues runs; the thread exits with
  the `exitCode` the listeners leave; no `'exit'` when an `'uncaughtException'` listener threw),
  the parent's `'error'` carries the error that ended the run (not a failed `import()`, or
  `require()` of an ES module, that the worker caught) as node's error serializer rebuilds it, a
  cause chain of any depth included, and nothing is printed.

What still differs, measured on Windows:

- **An `execArgv` flag node refuses.** node's constructor throws `ERR_WORKER_INVALID_EXEC_ARGV`
  for a flag that is not a per-environment option (`--title=x`, `--expose-gc`) or that it does not
  know (`--bogus-flag`). oam starts the worker; the flag appears in its `process.execArgv` and has
  no effect. Only the per-environment flags above, read with the same allowlist as `NODE_OPTIONS`
  (section 5), take effect.
- **Values the V8 serializer would keep.** JSON stands in for it, as for `postMessage`: an error
  property or a thrown object that holds a `Map`, `Set`, `Date`, typed array or `undefined` member
  reaches the parent as its JSON form (a cyclic one as its `util.inspect` string). Top-level
  `undefined`, a `BigInt` and a non-finite number are kept. The `UnhandledPromiseRejection` error
  for a non-`Error` rejection names an object reason `#<Constructor>`, which is what V8's
  NoSideEffectsToString gives for a plain object, and its `stack` lists oam's frames, not node's.
- **A thrown `DOMException`, and an `AggregateError`'s `errors`.** node's parent gets a
  `DOMException` back as an `Error` with message `''` and one own key, `stack`; oam's parent gets
  the plain object `{ name: 'AbortError' }` (an `Object`, `message` undefined), since a
  `DOMException` is not `[object Error]` to the serializer. An `AggregateError` arrives as one in
  both, but node's `errors` entries are rebuilt `Error`s (own keys `stack,message`) where oam's are
  empty plain objects, the JSON form of an `Error`. Both follow from JSON standing in for the V8
  serializer (the item above).
- **Messages and `workerData` are JSON, not a structured clone.** `worker.postMessage()`,
  `parentPort.postMessage()` and the `workerData` option are sent as `JSON.stringify` text and
  parsed on the other thread, where node runs the structured clone algorithm (the in-process
  `MessageChannel` does use `structuredClone`). So a `Buffer` arrives as
  `{ type: 'Buffer', data: [...] }` and any other typed array as a plain object keyed by index, a
  `Date` as its ISO string, a `Map`, `Set` or `RegExp` as `{}`, and an `Error` as `{}`;
  `undefined` members, functions and symbols are dropped where node keeps `undefined` and throws
  `DataCloneError` for the other two; a `BigInt` or a cyclic value makes `postMessage` throw a
  `TypeError` where node clones it; a `toJSON` method is called; and the `transferList` argument
  is ignored, so an `ArrayBuffer` is neither transferred nor detached and a `SharedArrayBuffer`
  is not shared. Send bytes as a base64 or hex string, or as an array of numbers, and rebuild
  them on the other side.
- **`worker.terminate()` does not stop the thread.** The promise resolves with 1, `'exit'` is
  emitted once with 1 and `worker.stdout` / `worker.stderr` end, as in node, and nothing the
  worker sends afterwards is delivered. But oam has no cross-thread interrupt (the same limit as
  `worker.getHeapSnapshot()`), so the exit is reported on the next tick while the thread itself
  runs on until it next goes idle: its `parentPort` is closed, so a worker held open only by a
  `'message'` listener ends, while one in a synchronous loop or holding a timer keeps running.
  node stops the thread, mid-loop included, before `'exit'`.
- **`worker.stderr` without `stderr: true`.** node pipes the worker's stderr through
  `worker.stderr` to `process.stderr`, so a parent listening for `'data'` on it sees the output
  too (measured: `console.error('ce3')` in a worker, parent collects `"ce3\n"`). oam writes the
  worker's stderr straight to the process's stderr; the text is printed but `worker.stderr` emits
  nothing. This predates #370, which only changed `stderr: true`.
- **A synchronous throw from a CommonJS worker entry's top level.** node runs the ticks queued
  before the throw first, then handles the throw, and calls each of the worker's
  `'uncaughtException'` listeners twice for it (measured: `tick 1 | caught #1 | caught #2`, then
  the promise jobs). oam handles it at once and calls each listener once; on a fatal throw the
  queued ticks do not run. A throw from an ES module entry, a timer or a promise job matches.
- **`process.exit()` inside a worker ends the whole process.** node ends only the worker's thread
  (its `'exit'` event gets the code, and a fatal run whose `'exit'` listener calls
  `process.exit(4)` exits 4 with no `'error'` event). oam's `process.exit` is the process's
  `exit`, from any thread. Not addressed by #370 or #399; needs its own change (stopping a
  worker's isolate from inside an op).

### 34. `tls.TLSSocket` is a `net.Socket` by brand, not by prototype

In Node `tls.TLSSocket extends net.Socket`. In oam the two cannot share a base: `net.Socket`
is a hand-rolled `EventEmitter` over the TCP natives, `tls.TLSSocket` a real `stream.Duplex`
over the TLS natives. A TLS socket carries the `net.Socket` surface (every public member of
oam's own `net.Socket`, prototype and instance fields, checked mechanically by
`conformance/cases/100-tls-socket-net-api.mjs` against a `tls.connect()` socket, byte-identical
with Node), and `tlsSocket instanceof net.Socket` is true, because `net.Socket` answers
`instanceof` for its kin through a `Symbol.hasInstance` that recognises a brand symbol a
`TLSSocket` carries. What differs from Node:

- **The chain itself.** `Object.getPrototypeOf` walks from a `TLSSocket` reach `Duplex`, never
  `net.Socket.prototype`, and `net.Socket.prototype.method.call(tlsSocket)` is not a
  supported way to reach a socket method. The other direction holds too: a `net.Socket` is not
  a `stream.Duplex` here, so `netSocket instanceof stream.Duplex` is false where Node says
  true.
- **Node members absent from both classes**, which the mechanical walk cannot see by
  construction: `destroySoon`. (`resetAndDestroy` is on both now, the same function as in
  Node -- entry 47.) `net.Socket` has had `read()`,
  `'readable'` and `push()` since 0.16.3 (below); a `TLSSocket`, being a Duplex, always had
  `read`.
- **A bare `connect()` handshakes.** `new tls.TLSSocket(null, opts).connect(port, host)` runs
  the TLS handshake inside oam's native connect and fires `'connect'`, `'ready'` and
  `'secureConnect'`; in Node that `connect()` only opens the transport, and only
  `tls.connect()` starts the handshake. oam is a superset here.
- **`tls.connect`'s socket emits no `'connect'` before the handshake.** In Node the socket
  emits `'connect'` and `'ready'` once the TCP connection is up and `'secureConnect'` when
  the handshake is done; oam's native connect does both in one operation, so the three
  fire back to back once the handshake is done, and a handshake that fails (a server that
  accepts and then resets) gives only `'error'` and `'close'`, with `remoteAddress` /
  `remotePort` never set, where Node emitted `'connect'` first. Code that times the TCP
  connect, or takes `'connect'` as "the host is reachable", hears it late or not at all.
  Over a given socket (`tls.connect({ socket })`) the wrapped socket's `'connect'` is
  passed on before the handshake, as in Node. _(probed: Node v22.23.5 vs oam, a TCP
  server that resets 300 ms after accepting.)_
- **A TLS session is checked, never resumed.** `setSession()` and the `session` option of
  `tls.connect` / `new tls.TLSSocket` accept and refuse what Node does, in Node's order
  (`Session must be a buffer` from the constructor, after the secure context and before
  any connect, so ahead of DEP0123 and of a non-string `servername`;
  `conformance/cases/649-tls-set-session-and-servername.mjs`), but the bytes are not used:
  every handshake is a full one.
- **A `servername` that is not a DNS name goes out without SNI.** rustls puts only a valid
  DNS name in the SNI extension, so for a `servername` it takes as neither a DNS name nor
  an IP address -- `127.1`, `5`, `0x7f.1`, a fullwidth `ｌｏｃａｌｈｏｓｔ`, `a/b`, `x..y`,
  `-x`, `1.2.3.4.5` -- oam's ClientHello carries no SNI where Node's OpenSSL sends the name
  as given (a server's `SNICallback` sees it in Node). The certificate is still judged as
  Node judges it: `checkServerIdentity` runs on the name as given, so `127.1` is
  `ERR_TLS_CERT_ALTNAME_INVALID` "Host is a non-canonical IP address" and a fullwidth
  `localhost` matches `DNS:localhost`, as in Node v22.23.5. Up to 0.20 such a connect
  failed before the handshake with no code ("invalid server name '127.1': invalid dns
  name"). An IP-address `servername` sends no SNI either, where Node sends it; the DEP0123
  warning Node's `tls.connect` gives for one (once per process, and also for one reaching
  it from `https.request` or `http2.connect`) oam gives as Node does (case 648; up to 0.20
  oam gave none).
- **TLS over an existing socket runs over a pipe.** `tls.connect({ socket })` -- the
  STARTTLS shape (`pg` and `mysql2` with `ssl`, `nodemailer`, `ldapjs`), a CONNECT tunnel
  (https-proxy-agent), TLS in TLS (an https proxy) -- works as in Node, over a net.Socket,
  a TLSSocket or any JS Duplex: no `'connect'` of its own for a connected socket (its
  `'connect'` is handed on for one still connecting), that socket's addresses, `'secure'`
  after `'secureConnect'`, the certificate checked against `servername`, else `host`, else
  the name the socket connected to, and the socket closed with the TLS socket
  (`conformance/cases/125-tls-connect-over-a-socket.mjs`). Node moves the socket's handle
  into the TLS layer; oam runs rustls over an in-memory pipe whose other end JS pumps to
  and from the socket. What that shows: `_handle` is a stand-in with `_parentWrap` (the
  wrapped socket, or a `JSStreamSocket` over a JS stream, as in Node) and `_parent`, not a
  TLSWrap; the wrapped socket still emits its own `'data'` / `'end'` (the ciphertext) to
  anyone else listening, where Node's stops once TLS owns its handle; and when the peer
  ends the connection first, oam's own close_notify may not reach it before the socket is
  destroyed. `new tls.TLSSocket(socket)` without `tls.connect()` starts no handshake, as
  in Node; a server-side wrap (`isServer: true`) is still not supported. Up to 0.16.2 every
  wrapped socket was refused with `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`.
- **`minVersion` / `maxVersion` / `secureProtocol` are honoured** by `tls.connect`,
  `tls.createServer`, `https.createServer` and `https.request` (#144) -- which sends a
  request carrying any of them, or `ca`, a client certificate, `servername`,
  `checkServerIdentity`, a `secureContext` or `rejectUnauthorized: false`, in its own
  options or its agent's (`https.globalAgent.options` included), over `tls.connect` (entry
  43; #146, `conformance/cases/179-https-request-tls-options.mjs`) --
  with Node's synchronous `TypeError`s and its asynchronous codes
  (`ERR_SSL_NO_PROTOCOLS_AVAILABLE`, `ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION`), pinned by
  `conformance/cases/109-tls-protocol-version.mjs`. `tls.connect` calls a
  `checkServerIdentity` after the chain check, as Node does, and destroys the socket with
  its error before `'secureConnect'`. Up to 0.16.2 a verifying `https.request` went through
  one shared client that applied none of these (a version pin printed a `Warning`), and
  `tls.connect` never called `checkServerIdentity`. A pinned TLS 1.2 handshake negotiates
  `ECDHE-RSA-AES128-GCM-SHA256`, as between two Node peers: oam offers its suites in
  `tls.DEFAULT_CIPHERS`' order (under TLS 1.2 the ECDHE AES-128-GCM suites before AES-256-GCM,
  CHACHA20 last; under TLS 1.3 AES-256, CHACHA20, AES-128) on every client and server, and a
  server picks by its own list unless `honorCipherOrder` is given falsy. `tls.DEFAULT_MIN_VERSION`
  / `DEFAULT_MAX_VERSION` are the live defaults of the two options -- assignable, set at
  startup by `--tls-min-v1.x` / `--tls-max-v1.x` (argv or `NODE_OPTIONS`, Node's precedence
  when several are given) -- and are validated as Node validates them; `TLS_method` ignores
  them and `SSLv23_method` keeps the default floor (`conformance/cases/178-tls-cipher-order-and-version-defaults.mjs`).
  They reach `fetch()` and an option-less `https.get()` -- the requests oam sends over its
  shared transport -- as they reach Node's, whose undici and https agent connect through
  `tls.connect`: the handshake runs in the range the defaults name, an empty range fails
  with `ERR_SSL_NO_PROTOCOLS_AVAILABLE` (a fetch's cause) and a floor above the server's
  ceiling with `ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION`. Up to 0.16.4 rustls's own order put
  AES-256 first (`ECDHE-RSA-AES256-GCM-SHA384`), `honorCipherOrder` was ignored, the
  defaults were inert constants, the flags were rejected as unknown arguments, and the
  shared transport was built once with every version. What still differs:
  - The **`write EPROTO` a refused handshake turns into** carries rustls's text (`write
    EPROTO received fatal alert: ProtocolVersion`) where Node's carries OpenSSL's. The shape
    is Node's: a server answering the ClientHello with the `protocol_version` alert fails a
    socket that had nothing queued with `ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION`, and one
    with a write queued behind the handshake -- `tls.connect(o); s.write(x)`, an `https`
    request whose head was written by `end()`, `write()` or `flushHeaders()`, any request
    on the shared transport -- with that write's `write EPROTO` (errno, code, syscall) on
    the socket's error and every queued write's callback (#146,
    `conformance/cases/179-https-request-tls-options.mjs`). `end()` with no data queues no
    write. An empty range fails with `ERR_SSL_NO_PROTOCOLS_AVAILABLE` on both.
  - **A `TLSv1` / `TLSv1.1` floor is raised to TLS 1.2** -- rustls offers nothing lower --
    which is observationally what Node negotiates too (OpenSSL 3 cannot build a legacy hello
    either: an explicit sub-1.2 range fails with `ERR_SSL_NO_PROTOCOLS_AVAILABLE` on both).
  - The **asynchronous error messages** are rustls's (`no protocols available for the
    requested TLS version range`, `received fatal alert: ProtocolVersion`); Node's are OpenSSL
    diagnostics carrying its build path. Only the `code` is matched.
  - The **`ciphers` option is still ignored** (entry 42), so a list that reorders or narrows
    the suites changes nothing, and `tls.DEFAULT_CIPHERS` is absent; only the nine suites
    rustls implements are ever offered, in the order above, and `tls.getCiphers()` lists
    those nine (in Node's lowercase spelling) where Node lists OpenSSL's 62.
  - **Key exchange: the same default groups, fewer of the rest.** oam offers what Node
    v26's OpenSSL 3.5 offers first -- the hybrid post-quantum `X25519MLKEM768`, then
    `X25519`, with key shares for both in one ClientHello -- so oam and Node agree the
    hybrid in either direction and `getEphemeralKeyInfo()` reports `{ type: 'TLSGroup',
    name: 'X25519MLKEM768' }` as Node's does; a peer without it gets X25519 with no
    HelloRetryRequest, and a TLS 1.2 handshake X25519 (the hybrid is TLS 1.3 only). rustls's
    `ring` provider has no ML-KEM (`aws-lc-rs`, which has, does not build under MSVC on
    ARM64), so oam builds the group from RustCrypto's `ml-kem` (FIPS 203) and ring's X25519
    (`crates/oam_core/src/tls/mlkem_kx.rs`; up to 0.21.1 oam agreed X25519 where Node agreed
    the hybrid). What still differs: past those two, oam has only P-256 and P-384, where
    Node also has X448, P-521 and the FFDHE groups, so a peer limited to one of those fails
    the handshake with oam (`NoKxGroupsInCommon`); and an oam server takes the first group
    in the *client's* list that it has, where an OpenSSL server goes by its own preference
    -- a Node client with `ecdhCurve: 'P-384:X25519'` agrees P-384 with an oam server and
    X25519 (after a HelloRetryRequest) with a Node one. With every default in place the two
    agree. Before the handshake starts, Node v26.13.1 crashes in `getEphemeralKeyInfo()` (an
    access violation on Windows); oam answers `{}`.
  - **`tls.getCertificateCompressionAlgorithms()` is `[]`**: rustls is built without
    certificate compression (RFC 8879), where Node v26's OpenSSL lists `zlib`, `brotli`
    and `zstd`.
  - A **`_server_method` name on a client** (or `_client_method` on a server) is taken as its
    base method here; Node's OpenSSL accepts the name and then fails the handshake with
    `ERR_SSL_CALLED_A_FUNCTION_YOU_SHOULD_NOT_CALL`, a misuse it does not check up front.
- **A fatal alert from the server is named with Node's code** on every client (#196):
  `tls.connect`, `https.request`, an option-less `https.get`, `fetch` and an
  `http2.connect` session and its streams -- `ERR_SSL_` and OpenSSL 3's reason for the
  alert, uppercased (`ERR_SSL_SSL/TLS_ALERT_HANDSHAKE_FAILURE`,
  `ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL` when the server has none of the offered
  ALPN protocols, `ERR_SSL_TLSV13_ALERT_CERTIFICATE_REQUIRED` when a TLS 1.3 server that
  requires a client certificate gets none, which arrives after `'secureConnect'`), with
  `library` and `reason` ahead of `code`, answering the handshake or after it. The `write
  EPROTO` rule above holds for every alert answering the handshake on `tls.connect` and
  `https.request` (an `https.get` with no TLS option of its own reports it the same way);
  `fetch` keeps the alert's code as its `cause` instead, as Node's does; a description Node
  cannot name (255) is its disconnect (`ECONNRESET`, "Client network socket disconnected
  before secure TLS connection was established", with `path`, `host`, `port` and
  `localAddress`) on a socket with nothing queued, as the transport closing during the
  handshake is on any; a warning-level alert is ignored. A write queued behind a handshake
  that ends otherwise gets Node's error on its callback too: `write ECANCELED Canceled
  because of SSL destruction` when the transport closes, `write EBADF` when the verifier
  refuses the certificate on POSIX (measured on linux and darwin, Node v22.23.2 and
  v26.13.1 alike; `write EPIPE` on Windows, v26.13.1), a detail-less `write EPROTO` when
  the version range offers
  nothing (a second queued write gets the socket's error, as a buffered write does on
  `destroy()`). oam reports that platform's own code: v0.21.1 hard-coded `EBADF` (right
  only on POSIX), a commit in the 0.21.2 cycle swapped it to `EPIPE` from a Windows-only
  measurement of the split, and 0.21.2 ships the split itself. Measured for every
  description on Node v22.22.2 (OpenSSL 3.5.5), the same
  on v22.23.5 (OpenSSL 3.5.9), and pinned by `conformance/cases/180-tls-alert-codes.mjs`
  and 145. Up to 0.16.4 every alert but `protocol_version` failed a `tls.connect`-based
  client (`tls.connect`, `https.request`, `http2`) with `EIO` and left an option-less
  `https.get` / `fetch` with a bare `socket hang up`, and a queued write got
  `ERR_SOCKET_CLOSED_BEFORE_CONNECTION` whatever ended the handshake. What still differs:
  - The **message is rustls's** (`received fatal alert: HandshakeFailure`) where Node's is
    OpenSSL's diagnostic (`...:error:0A000410:SSL routines:ssl3_read_bytes:ssl/tls alert
    handshake failure:...`), which carries its build path.
  - **A fatal alert the server sends AFTER the handshake over the shared transport** -- an
    option-less `https.get` or a `fetch` to a TLS 1.3 server that requires a client
    certificate -- is `ECONNRESET` `socket hang up`, not the alert's code: hyper collapses
    a post-handshake read failure to a connection-closed, so oam cannot recover the alert
    there. `tls.connect`, `https.request` and an `http2` stream (which read the alert
    themselves) do report it.
  - **A server that answers the ClientHello with something that is not TLS** fails oam's
    client with `EIO` and rustls's message; Node v22.23.5 reports
    `ERR_SSL_WRONG_VERSION_NUMBER` for a cleartext HTTP answer (or `write EPROTO`, with a
    write queued). v22.22.2 (OpenSSL 3.5.5) said `ERR_SSL_PACKET_LENGTH_TOO_LONG` there:
    it checked the record fit its buffer before validating the header, an order OpenSSL
    3.5.6 reversed (openssl/openssl c5c5c9b1ef).
  - **An alert Node cannot name, sent after the handshake**, is `EPROTO` with no syscall
    and rustls's message on oam; Node's shape for it was not measured.
- **`tls.setDefaultCACertificates()` replaces the default trust store** (Node 22.15+,
  #199): a connection made after it with no `ca` of its own verifies against the given
  certificates -- an empty array trusting nothing -- and `tls.getCACertificates('default')`
  reads them back. A server created after it with `requestCert` and no `ca` verifies its
  clients' certificates against them too (measured on v22.22.2: a client certificate under
  the override's CA is `authorized`, where the same server created before it is not), and
  the chains a context without `ca` completes -- the one sent for a certificate given alone,
  `getPeerCertificate(true)`'s issuers -- are built from them; up to 0.19.5 only client
  connections followed the override. The argument is validated as Node validates it (`ERR_INVALID_ARG_TYPE`
  for a non-array or a non-string, non-`ArrayBufferView` element; `ERR_CRYPTO_OPERATION_FAILED`
  when nothing in a non-empty array parses, the store left as it was), duplicates are
  dropped, and `'bundled'` / `'system'` / `'extra'` stay what they are. The one difference:
  a connection refused by an EMPTY override reports `UNABLE_TO_VERIFY_LEAF_SIGNATURE` (the
  code an empty `ca: []` gives on both runtimes) where Node reports
  `SELF_SIGNED_CERT_IN_CHAIN` -- Node classifies an empty default store differently from an
  empty `ca` option, a distinction oam does not draw.
- **`tls.getCACertificates('bundled')` is the Mozilla store oam's client trusts**, which is
  webpki-roots' release of it, not Node's own copy: the two lists hold different numbers of
  certificates. `'system'` is the operating system's store as rustls-native-certs reads it
  (the current user's Root store on Windows, the keychains' trust settings on macOS, the
  OpenSSL-layout bundle elsewhere); Node reads a different set of Windows stores, and lists
  the duplicates among them. Neither list is used to verify anything unless it is passed as
  `ca`: oam has no `--use-system-ca`. A refusal for a missing trust anchor
  (`DEPTH_ZERO_SELF_SIGNED_CERT`, `UNABLE_TO_VERIFY_LEAF_SIGNATURE`,
  `UNABLE_TO_GET_ISSUER_CERT`) carries Node v26's hint all the same (`; if the root CA is
  installed locally, try running Node.js with --use-system-ca`), as Node's does when run
  without the flag; `SELF_SIGNED_CERT_IN_CHAIN` and `UNABLE_TO_GET_ISSUER_CERT_LOCALLY`
  carry none there either (measured on v26.13.1).

_(probed)_ Node v22.22.2 and oam on the same fixtures: `instanceof` both true; chains as
described; the bare-`connect()` and `socket`-option shapes as described. A refused name's
`ERR_TLS_CERT_ALTNAME_INVALID` now carries the peer certificate as Node's `err.cert` (#198):
the verifier hands the chain it refused out of the handshake, and `tls.connect`'s error path
builds the certificate from it exactly as `getPeerCertificate(true)` does, `issuerCertificate`
linked. A chain-build failure (`UNABLE_TO_VERIFY_LEAF_SIGNATURE`) leaves `err.cert` undefined
(no `cert` key, the error's own keys being `[code]`), as Node does.

### 56. `tty.ReadStream` / `tty.WriteStream` are `stream.Duplex` with a `net.Socket` brand (#391)

node's are `net.Socket` subclasses over a libuv TTY handle. They are node's constructors
in oam -- callable without `new`, `ERR_INVALID_FD` for a descriptor that is no int32 >= 0,
`ERR_TTY_INIT_FAILED` (uv_tty_init's errno: on Windows EBADF for anything that is not a
console, an msys/cygwin pty pipe included, and EPERM for a console whose access libuv cannot
use -- write-only, or a screen buffer opened without write access (#381); EINVAL elsewhere
for a file, the null device or an unopened descriptor, a pipe or socket taken on POSIX),
node's prototype surface, and on a terminal `process.stdout`, `stderr` and `stdin` are
instances (`conformance/cases/418-tty-stream-classes.mjs` and `550-tty-closed-and-null-descriptors.mjs`,
and the ConPTY tests `stdio_on_a_console_are_the_tty_stream_classes` and
`tty_streams_over_a_console_opened_by_name_init_as_node`). oam's `net.Socket` is the TCP-native
`EventEmitter` of entry 34, so these cannot extend it. What differs:

- **The chain.** `Object.getPrototypeOf(tty.WriteStream.prototype)` is `stream.Duplex.prototype`,
  not `net.Socket.prototype`, and `Object.getPrototypeOf(tty.WriteStream)` is `stream.Duplex`.
  `instanceof net.Socket` holds anyway, by the entry-34 brand, for instances and for
  `Object.create(tty.WriteStream.prototype)`. `ref()` / `unref()` are own non-enumerable
  methods rather than `net.Socket.prototype`'s.
- **`columns` / `rows` are live accessors**, reading the terminal on each access, where
  node's are data properties its SIGWINCH handler refreshes; assigning one turns it into a
  data property, as in node. `'resize'` on `process.stdout` / `stderr` comes from a
  250 ms poll that runs while a `'resize'` listener is attached, started by an internal
  emitter hook and so adding no listeners of its own; node's comes from a `SIGWINCH`
  listener on `process`, which oam does not add. As in node, a WriteStream a program
  makes never emits `'resize'`.
- **Descriptors above 2.** A stream over one (a pipe on POSIX, a terminal opened by name)
  reads and writes through the descriptor table, synchronously for writes as node's
  `setBlocking(true)` makes them. Destroying it does not close the descriptor, a read in
  flight holds the event loop until it completes, and `setRawMode` on any descriptor but 0
  emits `ENOTSUP` rather than switching it. The size is read from the terminal the table
  entry holds (oam's descriptor numbers are its own table's, the lowest free number from 3
  up, and not the OS's — entry 19).
- **Never-read sides.** A WriteStream's readable side never reads (node's starts
  `manualStart` and would read the terminal if asked); stdin's writable side writes to
  descriptor 0 through the table.
- **Internal state.** `emitClose` is on (node's `net.Socket` turns it off and emits
  `'close'` itself), so `'close'` follows a destroy either way; node's internal `'end'`
  listeners are absent.
- **Not yet ported** (tracked as follow-ups): `console.log` does not colourise on a TTY or
  under `FORCE_COLOR` (node's `colorMode: 'auto'`), nor print the `NO_COLOR` warning from
  there; and `readline.createInterface` on a TTY stdin neither switches it to raw mode nor
  adds a `'keypress'` listener, `rl.close()` does not pause it, and `rl.getCursorPos` is
  missing.

### 35. `http` and `fetch` to a refused port — FIXED, no longer a divergence (#143)

This entry used to record two `http` / `fetch` gaps that `net.connect` and `tls.connect` had
already closed (#137). On Windows a refused loopback connect took about 2 s, because Windows
retransmits the SYN to a closed loopback port before it reports the refusal and reqwest's
connector could not set the option libuv uses to stop that (`SIO_TCP_INITIAL_RTO`). And the
error named the URL's host as written: reqwest did not say which resolved address was
refused, so `fetch('http://localhost:8080/')` failed with one `Error` carrying
`address: 'localhost'` where Node names each address it tried.

`fetch`, `http.request` and `https.request` now dial through the connector `net.connect`
and `tls.connect` use (an `http2.connect` session dials with `net.connect` / `tls.connect`
themselves, entry 44): Node's connect algorithm
(`lookupAndConnect`: an IP literal as written, a name's addresses interleaved by family, and
every attempt but the last bounded by the 250 ms attempt timeout from
`net.getDefaultAutoSelectFamilyAttemptTimeout()`) on a libuv-style socket per attempt. A
refusal reports what Node reports: `connect ECONNREFUSED <resolved address>:<port>` with
`errno`, `code`, `syscall`, `address` and `port` in Node's order, and when every address of
a name fails, Node's `AggregateError` (`code` its only enumerable key, one error per attempt
in `errors`, a stack header `AggregateError [ECONNREFUSED]: `). `fetch` rejects with the
bare `TypeError: fetch failed` carrying it as `cause`; `http.request` emits it.

Measured on Windows, a port that was listening a moment before, three runs each:

| target | Node v22.22.2 (`fetch` / `http.get`) | oam 0.16.1, reqwest | oam now |
|---|---|---|---|
| `127.0.0.1` | 2-14 ms / 1-6 ms | 2024-2049 ms / 2036-2044 ms | 1-3 ms / 1-3 ms |
| `localhost` | 2-14 ms / 2-3 ms, `AggregateError` (`::1`, `127.0.0.1`) | 2354-2459 ms / 2346-2389 ms, one `Error` naming `localhost` | 2-11 ms / 2 ms, `AggregateError` (`::1`, `127.0.0.1`) |
| `[::1]` | 1-4 ms / 1-3 ms | 2034-2051 ms / 2020-2042 ms | 1 ms / 1 ms |

(oam timings are from debug builds.) Pinned by
`conformance/cases/110-connect-refused-shapes.mjs` (`net`, `tls`, `http.get` in the URL and
options forms, `https.get` and `fetch`, against `127.0.0.1`, `::1` and `localhost`: the
timing class everywhere, and the full `localhost` shape on Windows) and
`102-fetch-http-refused-error-shape.mjs`, both byte-identical with Node. A failure that
`connect(2)` reports at once carries Node's ` - Local (address:port)` detail, read from the
attempt's own socket.

Two things this moved rather than removed:

- **Off Windows `localhost` could resolve differently** (entry 37, closed after 0.18.0): oam
  did not pass `AI_ADDRCONFIG`, so case 110 printed only shape invariants there. It prints the
  full shape everywhere now.
- **A request to `localhost` now tries `::1` first**, which is Node's order. reqwest's
  client carried an IPv4-first override for `localhost`; the owned transport does not. Against
  a listener that is IPv4 only (every oam `listen(port)` was, up to 0.17.1: entry 36) the
  first request pays the refused `::1` attempt. Measured on Windows, cold first `fetch` through
  `localhost`, six runs: 8.9-28.8 ms now against 4.1-7.8 ms before (Node: 22.8-28.3 ms);
  through a dual-stack `::` listener, 8-22 ms now against 305-326 ms before, when reqwest
  waited out its happy-eyeballs delay (Node: 20-33 ms). Pooled requests do not change.

### 36. `listen(port)` without a host: closed in 0.17.2

Node's `server.listen(port)` with no host binds dual-stack `::` (falling back to `0.0.0.0`
where IPv6 is unavailable), `listen(port, '::')` is dual-stack too unless `ipv6Only`, and
`server.address()` reports the family of the address bound. Since 0.17.2 oam's net, tls,
http, https and http2 servers do the same (`crates/oam_core/src/tcp.rs` `bind_listener`,
`conformance/cases/229-listen-default-dual-stack.mjs`): an IPv4 client of a dual-stack
listener is `::ffff:a.b.c.d` on the server's side, `net.connect(port)` (default host
`localhost`, as Node's) reaches it over `::1` with no refused attempt, and a listen error is
Node's (`listen EADDRINUSE: address already in use :::8080`, with `syscall`, `address` and
`port`). Up to 0.17.1 net and tls bound `0.0.0.0` and http, https and http2 `127.0.0.1` --
an http server started without a host was unreachable from any other machine -- an explicit
`::` was IPv6-only, and `address()` said `IPv4` for all of them.

Under `--permission`, a `listen()` without a host is checked against the net grant as
`0.0.0.0:<port>` (every interface), on every server kind; an http server's used to be checked
as `127.0.0.1:<port>`, which no longer describes what it binds.

_(probed)_ Node v22.22.2 and oam on the same `createServer().listen(0)` + `connect(port)`
program, for each server kind.

### 37. Name resolution did not pass `AI_ADDRCONFIG` off Windows: closed after 0.18.0

Up to 0.18.0 `net.connect`, `tls.connect`, `http.request` and `fetch` resolved a name through
the system `getaddrinfo` (tokio's `lookup_host`) with no flags, where Node's `net` passes
`dns.ADDRCONFIG` off Windows (`lib/net.js` `lookupAndConnect`) for a connect given no
`family` and no `hints`, which drops a family the host has no configured address for. On a
Linux or macOS host with no routable IPv6 address Node resolved `localhost` to `127.0.0.1`
alone while oam also got `::1`: a refused connect there was a plain `Error` in Node and an
`AggregateError` over both addresses in oam, and a successful one could try `::1` first.

Since the release after 0.18.0 (#165) oam's own resolver is `getaddrinfo` with the hints
Node's would get -- the connect's default (`AI_ADDRCONFIG` off Windows, nothing on it), or
the caller's `hints` -- and the family, as libuv hands them (`crates/oam_core/src/net_connect.rs`
`getaddrinfo`, through the `dns-lookup` crate: no new `unsafe`). `dns.lookup` is the same
call, so `dns.ADDRCONFIG` in a caller's `hints` is applied too (up to 0.18.0 it was accepted
and dropped), and `net.connect` and `http.request` validate `hints` and then `family` as `dns.lookup` does,
throwing `ERR_INVALID_ARG_TYPE` / `ERR_INVALID_ARG_VALUE` out of `connect()` or
`http.request()` before anything is looked up (up to 0.18.0 any value connected, and
`dns.lookup` itself accepted any `family`). An `http.request` with `hints` or `family` resolves
with them, through the agent's socket as Node's does (up to 0.18.0 it ignored both, so
`family: 6` to `localhost` also tried `127.0.0.1`). A `listen()` on a hostname resolves with no flags, as
Node's `lookupAndListen` does. A resolver failure is classified from the code `getaddrinfo`
returned, as libuv does (`EAI_AGAIN` for a temporary failure; `ENOTFOUND` with libuv's
`-3007` for `EAI_NODATA` and `-3008` for `EAI_NONAME`), where `dns.lookup` used to report
every failure as `ENOTFOUND`. `conformance/cases/110-connect-refused-shapes.mjs` prints the
full `localhost` shape on every platform (up to 0.18.0 only on Windows), and
`228-dns-lookup-hints.mjs` pins the `ADDRCONFIG` answer and `net.connect`'s validation.

A `lookup` hook (`net.connect({ lookup })`, `tls.connect`, `http.request`, undici's
`connect.lookup`, or a replaced `dns.lookup`) is called with Node's arguments, `hints`
included and unvalidated: `0` on Windows, the platform's `AI_ADDRCONFIG` value elsewhere
(`1024` on macOS, `32` on glibc Linux; measured against Node v22.22.2 on each). `dns.ADDRCONFIG`,
`dns.V4MAPPED` and `dns.ALL` are the platform's `AI_*` values since 0.17.2 (`1024`, `2048`,
`256` on Windows, macOS, the BSDs and Android; `32`, `8`, `16` on Linux; up to 0.17.1 all three
were `0`), and `V4MAPPED` (with or without `ALL`) on a `family: 6` lookup answers IPv4
addresses as `::ffff:a.b.c.d`, the resolver's own answer since 0.18.0.

_(source: `crates/oam_core/src/net_connect.rs`, `dns.rs`, `js/node_compat.js`
`registry.factories.dns`; the `dns` constants probed on Windows; cases 110 and 228 run against
Node on Windows and on Linux (WSL, no routable IPv6: `localhost` resolves to `127.0.0.1` alone
on both runtimes).)_

### 57. A server's `listen()` binds asynchronously: `listening` and `address()` wait for it (#387)

Node binds a `listen()` given no host -- `listen(port)`, `listen()`, `listen(path)` --
synchronously, inside the call: on the next line `server.listening` is `true` and
`server.address()` answers the port. Every oam server (net, tls, http, https, http2) binds on
the runtime's I/O thread, so between `listen()` and `'listening'` oam answers `false` and
`null`, as Node does for a `listen(port, host)`, which looks the host up first. Read them in
the `listen()` callback or on `'listening'`, which both runtimes reach the same way.

What a server does in that window is Node's since #387: a `close()` before the bind lands
closes it -- no `'listening'`, `'close'` and the `close(cb)` callback as Node gives them (`cb`
called with nothing for a host-less `listen()`; `ERR_SERVER_NOT_RUNNING` for a `listen()` with
a host, whose lookup Node abandons, or a bind that fails, whose `'error'` is still emitted
first), and the port free again once `'close'` has come. A second `close()` in that window
gets `ERR_SERVER_NOT_RUNNING` and a second `'close'`, both after the first. A `listen()` after
the `close()` -- in the same tick or later -- binds the port again: its bind waits for the
closed one to land and let the port go. A failed bind's `'error'` with no listener is an
uncaught exception, and `'close'` and `cb` still follow it. A second `listen()` throws
`ERR_SERVER_ALREADY_LISTEN` as Node's does, except during a host lookup, which it supersedes.
Up to 0.19.0 a `close()` in that window closed nothing: the bind landed afterwards and the
server listened and served (net, http, https, http2) or kept the port bound with nothing
accepting (tls), and `close(cb)` never called back (#369).

What still differs comes from the bind being asynchronous, for a `listen()` with no host:

- **When `'close'` comes.** Node emits it, and runs `close(cb)`'s `cb`, on the next tick; oam
  emits it when the bind lands, a later turn of the event loop. A `setImmediate` (and on net a
  `setTimeout(..., 0)`) queued in the same tick runs before it under oam and after it under
  Node. A failed bind's `'error'` comes then too, rather than on Node's next tick; with no
  `'error'` listener the uncaught exception's report shows the line in `js/node_compat.js`
  that rethrows it, where Node's shows `node:events`' "Unhandled 'error' event".
- **`close()` and then `listen()` again in the same tick.** Node's first `'listening'` tick
  finds the second handle and emits `'listening'` (and so the second `listen()`'s callback)
  before the first `close()`'s `'close'` and callback; oam emits the first `'close'` when the
  first bind lands, and the second `'listening'` once the second bind has. Both runtimes emit
  each event the same number of times and end listening on the port. With a host, Node
  abandons the first lookup and the order is the same on both.

_(probed: Node v22.22.2 and oam on `conformance/cases/416-server-close-before-bind.mjs`, every
server kind; source `js/node_compat.js` `startServerBind`, `bindAfterCancelled`.)_

### 38. `fetch` and `http.request` on oam's own client: what still differs (#143)

Since #143 `fetch`, `http.request` and `https.request` run on oam's own transport (an
`http2.connect` session runs over its own socket instead, entry 44): hyper's pooled client over the connector `net` and `tls` share
(entry 35), rustls, and the redirect and decoding rules of undici 6.29.1, the `fetch` Node
v22.23.5 bundles. Redirect handling and decoding are pinned byte-identical with Node by
`conformance/cases/111-fetch-redirect-and-bad-port.mjs` and `112-fetch-content-decoding.mjs`.
What still differs:

**Connecting**

- **`fetch` has undici's 10 s connect timeout** (#157, case 211): a connection that is not
  connected -- for https, handshaken -- within 10 s fails the fetch with a
  `ConnectTimeoutError` cause (`code` `UND_ERR_CONNECT_TIMEOUT`, `Connect Timeout Error
  (attempted address: 10.255.255.1:81, timeout: 10000ms)`, or `attempted addresses: ...` for
  a name that resolved to several), as in Node. Up to 0.17.1 oam waited for the operating
  system (21 s on Windows, `connect ETIMEDOUT`). A dispatcher's `connect.timeout` /
  `connectTimeout` replaces the 10 s, `0` turns it off, and `undici.request` has it too;
  `http.request` has no such timeout in either runtime. Two things differ. oam's timer is
  exact, where undici's coarse timer fires up to about a second late (Node measured 10.7 s
  for the default and 1 s for a 300 ms timeout). And under a `connect.lookup` hook the time
  the hook itself takes is not counted: the timeout starts when oam dials the addresses it
  returned.
- **Aborting a `fetch` before its response head takes the request off the wire** (#158, case
  212), as in Node: the promise rejects with the abort reason and the connection the request
  went out on is closed (an h2 stream is reset), so the server sees the client leave (`res`
  `'close'` with `writableFinished` false) at the abort. So does `req.destroy()` / `req.abort()`
  on an `http.request` that has no response yet. Up to 0.17.1 the request stayed on the wire
  until the server answered it. One difference: a `fetch` aborted in the same tick it was
  called in is cancelled before anything is sent, where Node has already written the request
  when a pooled connection was at hand (the server then sees a request and the client
  leaving; under oam it sees nothing). A `fetch`
  waiting on its `connect.lookup` hook (below) is dropped when it aborts. An abort that lands
  AFTER the response head ends the body as in Node, whether or not anything is reading it:
  the connection is closed, a stream being read errors with the abort reason (the chunks
  already delivered stay delivered, and only the chunk boundary at which it stops differs),
  and `text()` / `arrayBuffer()` / `json()` called afterwards reject with undici's own
  `AbortError` `The operation was aborted.` rather than the reason, as Node's do.
- **TLS verdicts carry Node's code** (case 129): a certificate the platform verifier refuses
  is named as Node names it -- `UNABLE_TO_VERIFY_LEAF_SIGNATURE`,
  `DEPTH_ZERO_SELF_SIGNED_CERT`, `SELF_SIGNED_CERT_IN_CHAIN`,
  `UNABLE_TO_GET_ISSUER_CERT_LOCALLY`, `CERT_HAS_EXPIRED`, `ERR_TLS_CERT_ALTNAME_INVALID`,
  ... with Node's message -- as `fetch`'s cause and as the error `https.request` emits, the
  classification `tls.connect` uses (#136). Up to 0.16.2 `fetch`'s cause was the uncoded
  `error sending request for url (...)` and `https.request` emitted `ECONNRESET` `socket hang
  up`. A refusal the platform verifier makes for a reason Node has no name for (an OS
  policy, say) is named off the chain the server sent, as OpenSSL's would be. Whether a
  certificate is accepted is the platform verifier's call, with a second verdict on macOS for
  a chain `NODE_EXTRA_CA_CERTS` anchors (next item).
- **The trust store is the operating system's.** `fetch`, and an `https.request` / `https.get`
  that runs on the shared transport (no TLS option of its own, among the other conditions
  entry 43 lists), verify with the platform verifier plus
  `NODE_EXTRA_CA_CERTS`; Node's `fetch`, and `tls.connect` in both runtimes, use Mozilla's
  bundled roots plus `NODE_EXTRA_CA_CERTS`. A root the OS trusts and Mozilla does not (a
  corporate inspection proxy's, say) is trusted by oam's `fetch` and not by Node's. A
  platform verifier also applies its operating system's TLS policy to the bundle's chains,
  and Apple's holds a rule node's does not: a server certificate valid for more than 825 days
  is refused even under a root the user added (measured on macOS 27 with `security
  verify-cert -p ssl`: 826 days refused, 825 accepted). So on macOS a chain Apple's TLS policy
  refuses gets a second verdict: it is accepted when Apple's basic X.509 evaluation trusts it
  against the `NODE_EXTRA_CA_CERTS` bundle alone (signatures, validity periods and CA
  constraints, the root's included, but no TLS rule) and node's TLS rules accept it (the
  extended key usage of every certificate in the path, the leaf's validity period and
  purpose, the host name); refused with node's code when that evaluation trusts it and node's
  rules do not; and otherwise the platform's refusal stands, as does any revocation it
  found. Up to 0.16.4,
  without it, a long-lived certificate node trusts through `NODE_EXTRA_CA_CERTS` failed oam's
  `fetch` on macOS alone; the refusal is opaque, so it was named off the chain the server sent
  (`SELF_SIGNED_CERT_IN_CHAIN` when the server sent its root, `UNABLE_TO_VERIFY_LEAF_SIGNATURE`
  for a leaf sent alone). The verifier is built on the first https request, so a machine
  without a usable certificate store still runs; its https requests then fail with `tls
  configuration error: ...`. _(source)_
- **The happy-eyeballs attempt timeout** (`net.setDefaultAutoSelectFamilyAttemptTimeout`)
  is read when the request starts and carried by that request to the dial it makes, so a
  connection is dialled with the value its own request was sent with, as Node latches it per
  socket. Up to 0.17.1 the pooled `fetch` route stored it in state its shared connector read
  later, so a request that changed the default between another request's start and that
  request's dial gave the other one its stagger (#179). _(source)_
- **`req.socket` on this transport is a stand-in.** It is a real `net.Socket` (a
  `tls.TLSSocket` for https), `null` until `'socket'` as in Node, and by `'response'` it
  carries the connection the transport used: the dialled peer's address, port and family,
  the local end the server saw, and for https the verified session (`authorized`,
  `getPeerCertificate()`, `getProtocol()`, `getCipher()`, `alpnProtocol`), for a pooled or
  h2 connection too (`conformance/cases/122-http-client-socket-addresses.mjs`). What
  differs: the fields arrive with the response, where Node's socket has them on
  `'connect'` (a `'lookup'`, `'connect'` or `'secureConnect'` listener present when the
  request is dispatched therefore sends it over a real socket instead, entry 43); no bytes
  pass through it, so it emits no `'data'`, and its idle timer (`setTimeout`, the
  request's `timeout` option, an agent's `timeout`) is re-armed by what the transport does
  for the request -- sending it, each upload chunk, the response head, each body chunk --
  rather than by each read and write on a wire
  (`conformance/cases/150-http-request-timeouts.mjs`); `'finish'` and the `write()`
  callbacks follow the transport having a connection for the request -- dialled or taken
  from its pool -- so a request whose connection is refused gets no `'finish'`,
  `req.writableFinished` stays `false` and its callbacks hear
  `ERR_SOCKET_CLOSED_BEFORE_CONNECTION` after `'close'`, as in Node
  (`conformance/cases/193-http-request-finish-needs-a-connection.mjs`; up to 0.17.1
  `'finish'` followed `end()` at once whatever became of the connection), though they
  mark the request handed to the connection rather than each chunk written by it, so a
  streamed chunk is called back when the transport takes it; it emits `'close'` only when the
  request is aborted or destroyed; and through an environment proxy its peer is the
  proxy. At the end of a response whose connection stays open,
  `res.socket` is null, as node detaches a kept-alive socket. Up to 0.16.2 it was a fixed object naming the host as
  written, with `localAddress` `127.0.0.1` and `localPort` `0`.
  `destroy()` and `resetAndDestroy()` on the http stand-in close the HTTP/1 connection the
  response came on, as Node's close the socket's handle, whether the response is still
  arriving or the connection is back in the pool: `resetAndDestroy()` with a reset (the
  server's read fails with `read ECONNRESET`; a response still arriving fails with
  ECONNRESET `aborted`), `destroy()` with a FIN; the socket's `'close'` says `false`
  (`conformance/cases/254-http-reset-and-destroy.mjs`). Up to 0.17.1 neither reached the
  connection: `resetAndDestroy()` failed the socket and the response with
  `ERR_SOCKET_CLOSED`, sent a FIN and left an idle pooled connection open, as `destroy()` did.
  The https stand-in is a `tls.TLSSocket`: its `resetAndDestroy()` throws
  `ERR_INVALID_HANDLE_TYPE` as Node's does, and its `destroy()` closes the TLS connection
  the same way, kept-alive in the pool included -- the server sees the end and the close,
  and the next request dials anew (e2e
  `https_get_socket_destroy_closes_the_pooled_tls_connection`; up to 0.17.1 that
  connection stayed in the pool and the next request went out on it). Either stand-in
  closes the connection only while its own request is the last to have taken it: once the
  pool has handed the connection to another request -- the next `http.get` or a `fetch()`,
  which share oam's pool -- a `destroy()` on the kept socket leaves it alone (e2e
  `a_kept_req_socket_leaves_a_connection_another_request_took`; before 0.17.2 it closed the
  connection under that request, which failed with `fetch failed`). In Node the next
  `http.get` on the agent gets the same socket object, so destroying it ends that request
  too, and a `fetch()` never shares the agent's connection at all. What differs: an h2
  connection, which carries other requests at once, is never closed through one request's
  socket; and `end()` on either stand-in does nothing, where Node's sends a FIN, so a
  server that answers it by closing closes Node's socket (`'close'` with `false`) and oam's
  connection stays pooled. _(probed: Node v22.22.2 and oam, Windows)_
- **`end()`'s callback after a failure on a connected socket.** When a mid-upload peer
  reset fails the request, Node calls `end()`'s callback with the socket's error
  (`ECONNRESET`); **oam never calls it** on a connected socket (`_failWriteCallbacks` skips
  the entry when `_socketConnected`, `js/node_compat.js`). So the callback is omitted where
  Node makes it, on every platform -- but the divergence is only ever *visible* where
  Node's call lands after the request's `'error'`: **before** `'error'` on Windows arm64
  (measured on v26.13.1), **after** `'error'` on Linux arm64 (measured on v26.13.1, WSL).
  On macOS it does not land after `'error'`, inferred from the mac release leg passing case
  193 under the unguarded note that would have caught it -- the mechanism was not run on a
  Mac. Either way the request has already emitted its error.
  (`conformance/cases/193-http-request-finish-needs-a-connection.mjs` counts only
  UNERRORED `'finish'` / end() / write() callbacks after the failure, since the errored
  ones' arrival order is the platform's, not oam's; the bug it pins is an unerrored
  callback after the failure, which was oam's up to 0.17.1.) The pending `write()`
  callbacks a connected socket's failure catches differ too: Node's hear the socket's
  `ECONNRESET` (Linux's first, `ECANCELED`), oam's hear `ERR_STREAM_DESTROYED "write"`.
  Both are errored, so a caller that checks its callback's error -- as Node's own docs
  suggest -- sees the same shape; only the code differs. _(probed: Node v26.13.1 and
  oam, Windows arm64 and Linux arm64)_
- **A server's reset before the response head is Node's socket error** (case 254): the
  request's `'error'` and `fetch`'s cause are `read ECONNRESET` with `errno`, `code` and
  `syscall: 'read'`, as Node's socket reports it. Up to 0.17.1 it was `ECONNRESET` `socket
  hang up` with no `errno` / `syscall`, and `fetch`'s cause the uncoded `error sending
  request for url (...)`.
- **A response head that does not parse is the parser's error**
  (`conformance/cases/293-http-client-malformed-response-head.mjs`): `http.request` emits
  llhttp's code with Node's `Parse Error` -- `HPE_INVALID_STATUS` `Invalid status code` for a
  status that is not three digits, `HPE_INVALID_CONSTANT` `Expected HTTP/, RTSP/ or ICE/`
  for a head that is not HTTP -- and `fetch`'s cause is undici's `HTTPParserError`
  (`Response does not match the HTTP/1.1 protocol (Invalid response status)`). Up to
  0.17.1 this transport reported ECONNRESET `socket hang up` and an uncoded `error sending
  request for url (...)` cause. What differs: hyper, which parses the head, says only which
  part failed, so a status of four digits or more is `Invalid status code` where Node says
  `Invalid response status`, a version that is not 0.9, 1.0, 1.1 or 2.0 is
  `HPE_INVALID_CONSTANT` where Node's is `HPE_INVALID_VERSION`, and a malformed header is
  `HPE_INVALID_HEADER_TOKEN` `Invalid header token` whichever of llhttp's header checks Node
  fails it with; a status under 100 fails `fetch` with `HTTPParserError` where Node
  v22.23.5's undici 6.29.1 fails an `assert(statusCode >= 100)` of its own.
- **A response's trailers** (`conformance/cases/295-http-client-response-trailers.mjs`):
  `res.trailers` and `res.rawTrailers` are `{}` and `[]` from the start and a chunked body's
  trailer section fills them before `'end'`, as in Node; up to 0.17.1 both were `undefined`.
  What differs: `rawTrailers` names are lowercase (hyper keeps no case), where Node's keep
  the case they were sent in.
- **A server's close (no reset) is undici's `SocketError`; a failure mid-body is
  `terminated`** (`conformance/cases/273-fetch-server-close-and-reset.mjs`). A connection
  the server closes before the response head is in, or halfway through it, fails `fetch`
  with `fetch failed`, cause undici's `SocketError` -- `other side closed`, code
  `UND_ERR_SOCKET`, its class chain `SocketError < UndiciError < Error` with undici's
  `instanceof` brands -- `err.cause instanceof errors.SocketError` (and `UndiciError`)
  holds against `import('undici')`'s classes, whose `instanceof` reads the same brands
  (e2e `undici_errors_are_undicis_classes_with_its_brands`; before 0.17.2 the shim's
  classes had none, and both checks were false) -- and the `socket` it was on:
  `localAddress`, `localPort`, `remoteAddress`, `remotePort`, `remoteFamily`, `timeout`
  (unset), `bytesWritten`, `bytesRead`; `http.request` fails with `socket hang up`, as
  before. A body the server closes or resets before its end fails the read with
  `TypeError: terminated`, the cause that `SocketError` or the socket's `read ECONNRESET`;
  `http.request` aborts the response (`'aborted'`, then ECONNRESET `aborted`), after a
  reset first emitting `read ECONNRESET`
  on the request, as Node's socket error does. A body whose chunked framing goes bad (a
  malformed chunk-size line) fails the read with `TypeError: terminated` too, the cause
  undici's `HTTPParserError` -- `Response does not match the HTTP/1.1 protocol (Invalid
  character in chunk size)`, code `HPE_INVALID_CHUNK_SIZE`, undici's brand -- and
  `http.request` emits `Parse Error: Invalid character in chunk size` on the request
  before aborting the response. Up to 0.17.1 a close was the uncoded `error sending request
  for url (...)` cause, and a failure mid-body -- a bad chunk included -- was oam's own
  `fetch: body read failed: error decoding response body` (on `http.request`, the
  response's error, with no request error). What differs: the `HTTPParserError`'s `data`
  (the bytes the parser refused, as text) is `undefined`; `bytesWritten` counts oam's own
  request head, whose `user-agent` is oam's (6 bytes longer than Node's `node`) and whose
  header order is its own; on an `https`
  connection both counts are of the HTTP bytes inside TLS (Node's are not measured there);
  a connection a fetch dispatcher's `connect` supplied reports no socket facts; and the
  `read ECONNRESET` cause is a plain `Error`, where Node's errno errors have a prototype of
  their own whose `constructor` getter answers `Error`.
- **The WebSocket client dials on this connector too** (since 0.17.2; up to 0.17.1 it dialled
  on its own, so on Windows a refused loopback connect took about 2 s per resolved address,
  and the `'error'` event was a plain `Event`). Every connection that ends without a Close
  frame received -- a connect that fails, an answer that is not a 101, `close()` while
  connecting, a connection the server drops -- dispatches undici 8's `ErrorEvent` (an empty
  `message`, an `error` that is a `TypeError` with an empty message) and then the `'close'`
  `CloseEvent` (1006, `wasClean` false), and `ErrorEvent` and `CloseEvent` are globals, as in
  Node v26.13.1 (`conformance/cases/226-websocket-connect-failure-event.mjs`; Node v22's
  undici 6 said `Received network error or non-101 status code.`, fired no `'close'` for a
  failed handshake and had no `ErrorEvent` global). The handshake rides the
  undici dispatcher as node's does -- `WebSocketInit.dispatcher`, else the global one: a
  MockAgent answers or refuses it, a `Pool` or `Client` pins it to its origin, an Agent's
  `connect` function makes its connection, and a dispatcher oam cannot run (another undici
  copy's in the global slot, a closed one) fails it with nothing sent; the init object's
  `protocols` and `headers` are sent (`a_websocket_rides_its_undici_dispatcher_as_undicis_does`,
  e2e; until the review of #206 every handshake went around the dispatcher and the init
  object was ignored). What is left: a Close frame from the server ends the socket at once
  (`'close'` with its code and reason), where Node v26.13.1 answers it and waits for the
  server to close the TCP connection before it fires `'close'`; the `wss:` handshake
  verifies the server with the trust `fetch`
  uses -- the platform verifier plus `NODE_EXTRA_CA_CERTS` (it used the bundled Mozilla
  roots alone, so a server under a private CA that `fetch` reached was refused) -- but
  not `tls.setDefaultCACertificates` or the live `tls.DEFAULT_MIN_VERSION` /
  `DEFAULT_MAX_VERSION`; and the plain dial honours no `connect.lookup` hook,
  connect timeout or environment proxy.

**`connect.lookup` on an undici `Agent`**

An `Agent({ connect: { lookup } })` hook is called for every connection the `Agent` opens to
a host name -- the first request's, and each redirect hop's that needs a new one -- never for
an IP literal and never for a URL on a bad port, with `{ family: undefined, hints, all: true }`.
The `Agent`'s connections are pooled across its fetches, as undici's are, so a request that
finds an idle connection to its origin calls no hook (#179). A replaced `dns.lookup` is called
the same way for global `fetch`'s connections (`conformance/cases/358-fetch-lookup-once-per-connection.mjs`). All five ways undici
installs a dispatcher carry the hook, as they do in Node: `fetch`'s `dispatcher` option,
`setGlobalDispatcher` + global `fetch`, `undici.fetch`, `agent.request()`, and
`undici.request(url, { dispatcher })`. The connection dials only
the addresses it returned, with Node's filtering and errors (`ERR_INVALID_IP_ADDRESS`,
`ERR_INVALID_ADDRESS_FAMILY`, an `AggregateError` when every address refuses), and a hook
that fails -- or throws -- fails the fetch closed with its error as the `cause`, identity
kept. A hooked fetch never goes through the environment proxy (below): an undici `Agent`
does not read it, and a proxy that resolved the name again would undo the pin. What differs:

- **How many connections it opens, and so how often it is called.** Both runtimes call the
  hook exactly once per connection (`fetch_connect_lookup_asks_once_per_connection_and_pools_per_agent`,
  e2e), and both reuse an `Agent`'s connections: 50 sequential `fetch`es through one hooked
  `Agent` opened 2 connections and called the hook twice in Node, 1 and once in oam. Up to
  0.17.1 oam ran every hooked `fetch` on a client of its own, so each one called the hook,
  opened a connection and closed it again -- 5,000 sequential fetches made 5,000 connections,
  left that many client ends in TIME_WAIT, and under sustained load could use up the
  ephemeral port range (`fetch failed` <- `EADDRINUSE`). The counts still differ where undici
  has not let go of a socket yet: it releases a response's socket after the next request has
  been dispatched, so sequential fetches alternate between two connections, a redirect chain
  `a -> a -> b` opens 3 (the same-host hop gets a second connection) and a 5-hop chain on one
  host 2, while oam hands the response's connection back to the pool first and reuses it (1
  for the fetches, 2 and 1 for the chains: one call per connection either way). A connection
  that answered a 302 whose next hop the hook then refused is torn down in Node and kept in
  oam's pool. The same host on another port is another connection in both (a 302 from
  `localhost:P1` to `localhost:P2` calls the hook twice in each), so a guard whose policy
  turns on the port is asked about every port a chain reaches.
- **Which connections a request may reuse.** A pooled connection carries requests for the
  origin it was opened to and no other -- the same scheme, host (in any case) and port --
  so a connection the hook's answer for one name opened is never lent to another name that
  answers with the same address, which asks the hook and opens its own, as in Node. An IP
  literal on the same `Agent` never asks the hook and gets its own connection. Each `Agent`
  has its own pool: another `Agent`'s hook never sees its connections used. An answer opens
  exactly the connection it was asked for. The pool closes an HTTP/1.1 connection 90 s after
  its last response (the shared pool's idle timeout; undici's keep-alive default is 4 s,
  measured: node closed each at 4.0 s); an `allowH2` session stays open while it is idle, in
  Node too (neither closed one in 200 s). It closes all of them when the `Agent` is
  `close()`d or `destroy()`ed, or garbage-collected without either.
- **A hook that calls back twice** counts, as in Node, while the connection its answer opens
  is still being made (#169): after an answer, a second callback with an error, a second
  answer Node's address rules refuse, or a throw from the hook fails the fetch with that
  error as the `cause`, and nothing is dialled when it comes in the same call; with the
  error first, the first error is the cause; once the connection is made, later callbacks
  are ignored (`conformance/cases/359-fetch-lookup-second-callback.mjs`, e2e
  `fetch_connect_lookup_second_callback_fails_a_connection_still_being_made`). Up to 0.17.1
  oam kept the first callback and connected. Two things differ. A second answer that passes
  the rules is ignored, where Node starts a second connect on the same socket and fails it
  with a platform-specific code (`connect EISCONN` on Windows). And "still being made" is
  each runtime's own connect: oam's runs on a thread of its own and, in a debug build at
  least, has not connected to a local server by the next `setImmediate` after the answer,
  so an error the hook reports there fails the fetch in oam and is ignored in Node, which
  has connected by then. An error in the same call, a microtask or a `process.nextTick`
  later fails it in both.
- **A scoped IPv6 address** (`fe80::1%lo0`) is dialled, as in Node, since 0.17.2: the zone
  becomes the scope id libuv's `uv_ip6_addr` gives it (Windows reads it with `atoi`, so a
  name is 0; Linux looks the interface up by name, and a name that is no interface is 0),
  and an error names the address with its zone (`connect EADDRNOTAVAIL ::1%1:PORT`). The
  same holds for a zoned literal host and a zoned `lookup` answer on `net.connect`
  (`conformance/cases/227-net-ipv6-zone-id.mjs`). Up to 0.17.1 a zoned answer was refused
  before the dial (`pin ip '...' is not an IP`), and a zoned literal host was resolved and
  its errors dropped the zone. What is left: on macOS and the BSDs oam has the system
  resolver read the zone, which also takes a number (`%1`) as the interface index, where
  libuv looks a number up as an interface NAME and finds none (scope id 0); and under
  `--permission` a zoned answer or host is checked unbracketed, since no URL can name
  it, so a grant spells it as the hook does (`--allow-net` with no list admits any). It
  is matched as an address (any spelling) and a zone (as written), by `fetch`,
  `net.connect` and `tls.connect` alike, whether the host is named directly or answered
  by a `lookup` hook: `fe80::1%1` admits that address and zone on every port and
  `fe80::1%1:8080` on port 8080 alone. The zone is all of the text after `%`, as in Node,
  whose zone grammar admits `:` (`net.isIP('fe80::1%1:8080')` is 6, and a connect dials
  it with the zone `1:8080`). So an entry ending in `:` and digits is always
  port-scoped: `fe80::1%1:8080` grants the zone `1` on port 8080 and never a host whose
  zone is `1:8080`, which only `--allow-net` with no list admits.
- **A refusing hook's error** rejects `undici.request` and `agent.request` as itself, as in
  Node, and `fetch` with it as the `cause` of `TypeError: fetch failed`, as in Node. Up to
  0.17.1 `undici.request`, which runs on `fetch` in oam, rejected with the `TypeError` too.
- **A hook's addresses ARE a `--permission` boundary** (not a divergence, but the bullet
  that used to say otherwise is worth replacing rather than deleting). `--allow-net=<name>`
  grants the name, and every address the hook answers with is checked against the same
  grant, exactly as a URL naming that address directly would be, on the port the hop is
  dialled on (`127.0.0.1:8080` for `http://granted.invalid:8080/`; the port is read from
  the parked fetch, never from JS, and a refusal names it) -- so
  `--allow-net=granted.invalid` plus a hook answering `127.0.0.1` is refused with
  `ERR_ACCESS_DENIED` and nothing is dialled, while `--allow-net=granted.invalid,127.0.0.1`
  allows it. An IPv6 answer is checked bracketed and canonical, as a URL's host is: a hook
  answering `::1` (or `0:0:0:0:0:0:0:1`) needs the same `[::1]` grant that
  `http://[::1]/` does. A redirect hop's host and port are checked against the grant too (entry 4), before the
  hop's lookup, so the hook is only ever asked about names the grant covers. Node has no
  `--permission` net grant to compare against.

**A `connect` function, `buildConnector`, and dispatchers oam refuses**

`import 'undici'` is oam's shim, also when the package is installed (the real one does not
run on oam). Its `errors` are undici's classes -- the names, codes, default messages and
own keys of undici 6's, `HTTPParserError` and `ResponseError` among them -- and the ones
fetch's causes are made from; each `instanceof` reads undici's `Symbol.for` brand, as
undici's does, so it agrees with any other copy of undici. Up to 0.17.1 they were
unbranded classes of the shim's own, `AbortError`'s code was `UND_ERR_ABORTED` (undici:
`UND_ERR_ABORT`; `RequestAbortedError`, an `AbortError`, has `UND_ERR_ABORTED`), and
`HTTPParserError`, `ResponseError`, `ResponseExceededMaxSizeError` and
`MessageSizeExceededError` were missing.

A dispatcher's `connect` FUNCTION -- `new Agent|Pool|Client({ connect(opts,
cb) })`, a custom connector -- is called before every connection a request makes, redirect
hops included, IP literals too, with undici's parameters (`host`, `hostname`, `protocol`,
`port`, `servername`, `localAddress`), on all five entry points above plus `Pool` and
`Client`. The request goes over the socket it hands back and nowhere else: oam's transport
speaks HTTP over that socket (h2 when it negotiated `h2`), never dials, resolves or proxies
for it, and fails closed on a hop it was handed no socket for. A connector that refuses or
throws fails the request with its error; a socket that fails to connect fails it with the
socket's error. `undici.buildConnector` is undici's own connector over `net.connect` /
`tls.connect`, and a `connect` OBJECT carrying anything besides `lookup` and the connect
tuning keys (`timeout`, `keepAlive`, `keepAliveInitialDelay`, `maxCachedSessions`,
`allowH2`) -- `ca`, `checkServerIdentity`, `servername`, `rejectUnauthorized`, `family`,
`localAddress`, `socketPath` -- becomes a connect function through it, as in undici, so
those options apply. An `Agent`'s `factory` is honored the same way: the dispatcher it makes
for each origin decides that origin's connections. Pinned against Node + undici 6.24.1 by
`undici_connect_function_decides_every_connection` (e2e). Up to 0.16.2 the function, the
TLS options and the factory were ignored and oam connected by itself. What differs:

- **Nothing is pooled.** Each connection the function supplies carries one request and is
  destroyed after it; undici keeps it for the next request to that origin. So the function
  is called once per request (and per redirect hop), where undici skips it for a pooled
  connection. TLS sessions are not cached.
- **Refused, where undici would run them:** a dispatcher whose `dispatch()` is overridden
  (a subclass or a patched instance), one built with `interceptors`, and an object that is
  not one of the shim's dispatchers (a real undici's, a hand-rolled `{ dispatch }`) fail the
  request with `NotSupportedError` (`UND_ERR_NOT_SUPPORTED`) and nothing is sent. oam sends
  requests itself rather than through `dispatch()`, so whatever that `dispatch()` does -- a
  destination check, for one -- could not run; up to 0.16.2 the request was sent without it.
  The same policy written as a `connect` function works. `http.request` is not affected: it
  never goes through an undici dispatcher, in Node or here. `compose()` and applying an
  `interceptors.*()` interceptor throw the same `NotSupportedError`, naming themselves (the
  factories themselves can be called; before, they returned a pass-through that dropped the
  policy silently, and `compose` was not a function).
- **A `BalancedPool` takes its upstreams in plain rotation.** `addUpstream` /
  `removeUpstream` / `upstreams` work and each `request()` goes to the next origin in turn;
  undici's weighted round-robin (an upstream's weight falling on a connection error and
  recovering on a response) is not modelled, so a failing upstream keeps its turn. With no
  upstream a request rejects with `BalancedPoolMissingUpstreamError`. Before, every request
  went to the first upstream and `addUpstream` did not exist.
- **`undici.request()` files only a repeated `set-cookie` as an array.** undici's
  `parseHeaders` makes an array of any response header name carried more than once; here
  `headers['set-cookie']` is the array of its lines, and any other repeated name is one
  string, its values joined with `, ` (the response's header list has already combined
  them). Before, `set-cookie` was joined too.
- **A `Pool` or `Client` is bound to its origin**, as undici's: `fetch(url, { dispatcher:
  pool })` and `undici.request(url, { dispatcher: pool })` go to the pool's own origin, with
  its `host`, whatever origin the URL names -- every redirect hop included, wherever its
  Location points (a caller's own `host` on `undici.request` is sent, as in undici) -- the URL
  staying the response's `url` (`a_pool_sends_every_request_to_its_own_origin_mocked_or_not`,
  e2e, Node + undici 6.29.0 output; up to 0.17.1 they went to the URL's host). The transport
  pins each hop to that origin, so its connections are pooled as any other; a pool with a
  `connect` function makes them with it (above). A `MockPool` / `MockClient` pins its hops
  as well (below).
- **A closed or destroyed dispatcher sends nothing**, as undici's: after `close()` (or
  `destroy()`) every request through an `Agent`, `Pool`, `Client`, proxy agent or
  `MockAgent` -- passed, or the global one -- fails with `ClientDestroyedError` (wrapped by
  `fetch`, as itself from `undici.request` and the dispatcher's `request()`), and
  `ClientClosedError` between `close()` and its settling; `closed` and `destroyed` read as
  undici's do. A closed `MockPool` / `MockClient` still answers from its interceptors and
  fails what it would pass through, as undici's does
  (`a_closed_dispatcher_refuses_every_request_and_sends_nothing`, e2e, Node + undici 6.29.0
  output). Up to 0.17.1 a closed dispatcher went on sending to the network.
**`MockAgent`, `MockPool` and `MockClient`**

They answer requests from their interceptors, as undici's do (#206; up to 0.17.1 they refused
at construction, and up to 0.16.2 they were stubs that intercepted nothing and let every
request through to the real host). undici runs a mock inside `dispatch()`; oam's transport
sends a request itself, so a mock dispatcher is a connect function (above): every connection
a request through it asks for is an in-memory socket that reads the HTTP/1.1 request the
transport writes, matches it as undici matches a dispatch -- path (query order ignored),
method, body and headers, by string, `RegExp` or function, and an origin by string or
matcher -- and writes the reply back as an HTTP/1.1 response, or fails the request with
the error undici would: `replyWithError()`'s, or `MockNotMatchedError` with undici's message
when nothing matches and net connect does not allow the origin. `reply()` (status, data,
`{ headers, trailers }`; a callback; a data callback), `replyWithError()`, `times()`,
`persist()`, `delay()`, `defaultReplyHeaders()`, `defaultReplyTrailers()`,
`replyContentLength()`, `enableNetConnect()` / `disableNetConnect()`, `activate()` /
`deactivate()`, `get(origin)` (a `MockPool`, or a `MockClient` for `connections: 1`),
`pendingInterceptors()`, `assertNoPendingInterceptors()`, `close()` and `mockErrors` work
on every entry point a dispatcher has -- `fetch` with `setGlobalDispatcher` or a `dispatcher`
option, `undici.fetch`, `undici.request`, a dispatcher's own `request()`, and a
`WebSocket`'s handshake (the global one, or `WebSocketInit.dispatcher`) -- for http and
https origins alike (the in-memory socket is the connection as it is; nothing is wrapped in
TLS over it), redirect hops included.

It fails **closed**: every byte of a request goes to the in-memory socket first, and only a
request no interceptor matches, while `enableNetConnect()` allows its origin (or with the
agent deactivated), is then sent to the network, over the connection the agent it wraps
would make -- to the mock pool's own origin, the one net connect was asked about, whatever
host the request named (a pool passed as the dispatcher of a request to another host, a
mocked redirect hop), with that origin's `host`, as undici's `MockPool` hands it to its
`Pool`. Pinned against Node + undici 6.29.0 by `undici_mock_agent_answers_as_undicis_does`,
`undici_mock_agent_never_reaches_the_network_unless_allowed`,
`a_pool_sends_every_request_to_its_own_origin_mocked_or_not` and
`a_websocket_rides_its_undici_dispatcher_as_undicis_does` (e2e; local servers count what
reaches them; until the review of #206 a `WebSocket` consulted no dispatcher, so its
handshake reached the real host under a MockAgent that had disabled net connect). What
differs:

- **What the matchers and a reply callback see is the request as sent.** The body is the
  bytes that went out, as a UTF-8 string (`null` with none), where undici's fetch hands them
  the body as given -- so a body sent as bytes or as a stream matches a string matcher here,
  and does not under undici (which sees a `Uint8Array`, or `[object ReadableStream]`). The
  headers are the ones sent, names lowercased, without `host`, `connection` and
  `transfer-encoding`. For `fetch` that includes everything fetch adds (`accept`,
  `accept-language`, `sec-fetch-mode`, `accept-encoding`, `user-agent`, ...), as undici's
  fetch also hands its mock the headers it built; for `undici.request` it is the caller's
  headers plus the `content-length` the body is framed with -- `{ 'x-up': 'A',
  'content-length': '3' }` for a POST of `'raw'` with `{ 'X-Up': 'A' }`, where undici's
  request() shows the caller's object as given, `{ 'X-Up': 'A' }`. (Up to the review of #206
  `undici.request` also sent, and its matchers saw, `accept`, `user-agent` and
  `accept-encoding`, which undici's request() does not send; entry 32.) A reply
  callback's `opts` carry `origin`, `path`, `method`, `body` and `headers`; undici's fetch also
  passes `maxRedirections` and `upgrade`.
- **Trailers** set with `reply(..., { trailers })` or `defaultReplyTrailers()` are
  `undici.request()`'s `trailers` -- names lowercased, a repeated one an array -- there as
  soon as the request resolves, as undici's mock fills them (until the review of #206 they
  were always `{}`). A real server's trailer section is still not reported: there
  `trailers` stays `{}`, where undici's holds the fields once the body has ended.
- **A reply's body runs to the end of the connection**, so a response carries no framing
  field the reply did not set, as with undici, and the whole body arrives whatever the
  reply's own `content-length` or `transfer-encoding` say -- one short of the body's bytes
  (`replyContentLength()` counts a string's UTF-16 units, as undici does, so `'café'` gets
  4), one past them, or `chunked` -- with those headers reading as the reply set them, as
  undici's mock delivers it (until the review of #206 they framed the body here, cutting it
  short or failing it with `terminated`). For a gzip reply that fetch decodes, its
  `content-length` is dropped with `content-encoding`, as for any decoded response (entry
  32). A 1xx reply fails the request on both, with different causes.
- **`assertNoPendingInterceptors()`'s table** is drawn by `console.table` on a
  `new Console()`, which oam draws as node does since 0.17.2 (box, columns, inspected cells,
  display widths; `conformance/cases/370-console-table.mjs`). A `new Console()` has
  node's method set on `Console.prototype`, bound per instance as node binds it (`dir`,
  `dirxml`, `trace`, `assert`, `clear`, `count`, `countReset`, `group`, `groupCollapsed`,
  `groupEnd`, `time`, `timeEnd`, `timeLog`), but reads only the `stdout`, `stderr` and
  `inspectOptions` options -- `ignoreErrors`, `colorMode` and `groupIndentation` are not
  read -- and `console.table` tabulates a
  Map or Set *iterator* as a plain object, where node peeks at its entries.
- **`dispatch()`** on the three refuses with `NotSupportedError`, as on every shim dispatcher:
  undici's mock answers a direct `dispatch(opts, handler)` call.
- **Another copy's global dispatcher.** `import 'undici'` is the shim even when the npm
  package is installed, so a suite gets this MockAgent. The npm package can still be loaded
  by path (or come bundled into a dependency), and its own MockAgent works with its own
  `fetch` / `request`. undici keeps the global dispatcher in a slot every copy shares
  (`Symbol.for('undici.globalDispatcher.1')`), which node's `fetch` reads and dispatches
  through. oam's `fetch` (and so `undici.request`) cannot run another copy's `dispatch()`,
  so while that slot holds one of its dispatchers -- a MockAgent, active or not, one wrapped
  in a `RetryAgent` or `compose()`d, a proxy, a pool, an Agent with any option -- they fail
  with `NotSupportedError` and nothing is sent, where node runs it
  (`a_foreign_global_dispatcher_is_refused_not_bypassed`, e2e; up to 0.17.1 the slot was
  ignored, so every such mock failed open). The one exception is the plain `new Agent()` a
  copy installs when it loads into an empty slot (node's own undici fills the slot at
  startup, oam does not): it dispatches as oam's transport does, so `fetch` goes around it
  and runs as usual. It is told by its shape and by its factory being the very one a fresh
  `new Agent()` of that copy gets, however a minifier wrote it (until the review of #206 a
  source test missed terser's form, and a terser-minified bundle's startup Agent failed
  every `fetch`); an Agent given any `factory` of its own is refused. `getGlobalDispatcher()` returns the other copy's dispatcher, as in node
  (that one's own `request()` runs its `dispatch()`), and the shim's own otherwise, also
  while the slot holds that plain Agent, where node returns the Agent. The shim's
  `setGlobalDispatcher()` writes the slot, so the last dispatcher installed by either copy
  is the global one; the other copy's `fetch` / `request` through a shim dispatcher fail with
  the shim's `dispatch()` refusal, where node's run on it. (That copy's own fetch delivers a
  mock's body since 0.17.2: it finalizes a response with `stream.finished()` on a web stream
  and `performance.markResourceTiming()`, neither of which oam had --
  `conformance/cases/369-stream-finished-web-streams.mjs`,
  `371-performance-mark-resource-timing.mjs`. oam's global `performance` is `perf_hooks.performance`, one
  object as in node, so marks, measures and resource entries made through either are seen by
  both and by a `PerformanceObserver`.)

**`ProxyAgent`, `EnvHttpProxyAgent`, and the undici names oam exports to refuse**

`ProxyAgent` and `EnvHttpProxyAgent` work (#208). undici's `ProxyAgent` sends every request
-- to an http origin as much as an https one -- through a `CONNECT` tunnel, so oam's is a
dispatcher whose connect function opens that tunnel: it connects to the proxy (TLS first for
an `https:` proxy, under `proxyTls`), sends undici's `CONNECT host:port` with `host`,
`connection: close` and the proxy headers (`headers`, and `proxy-authorization` from
`token`, `auth` or the proxy URL's userinfo), and on a `200` the request goes over that
socket, with TLS to the origin inside it under `requestTls`. Every entry point a dispatcher
has goes through it, redirect hops included, and the credentials go to the proxy only. A
request carrying its own `Proxy-Authorization` is refused with undici's
`InvalidArgumentError`; a proxy that answers anything but `200` fails the request with
undici's `Proxy response (403) !== 200 when HTTP Tunneling`. `EnvHttpProxyAgent` picks, per
origin, a `ProxyAgent` for `httpProxy` / `httpsProxy` (else `http_proxy` / `HTTP_PROXY` and
`https_proxy` / `HTTPS_PROXY`) or a plain `Agent` for what `noProxy` / `no_proxy` /
`NO_PROXY` exempts, with undici's matching, and prints undici's one-time `UNDICI-EHPA`
warning. Pinned against Node + undici 6.29.0 by
`undici_proxy_agent_tunnels_every_connection` (e2e). Up to 0.17.1 neither was exported, and
since a name missing from an ES module is a link-time error, a package that merely imported
`ProxyAgent` (`@actions/http-client` 4, `@upstash/context7-mcp`) did not start. What differs:

- **Nothing is pooled**, as for any connect function (above): one tunnel per request, where
  undici reuses a tunnel to the same origin.
- **`proxyTunnel: false`, `clientFactory` and `factory` are refused at construction** with
  `NotSupportedError`. The first sends an http origin to an http proxy in absolute form,
  which oam's transport cannot write over a supplied socket; the other two supply
  dispatchers whose `dispatch()` oam does not run.
- **A proxy that refuses the tunnel, seen through `fetch`.** undici calls its connect
  callback twice in that case and Node's `fetch` reports the second call (`cause` `Error:
  Request was cancelled.`); oam reports the first, the `Proxy response (...) !== 200` error
  that `undici.request` reports in both.
- **Exported, refused at use:** `RetryAgent`, `RetryHandler`, `RedirectHandler`,
  `DecoratorHandler`, `createRedirectInterceptor`, `connect()`, `upgrade()` and
  `pipeline()` all work through `dispatch()`. Each is exported so an `import` of it links,
  and fails with `NotSupportedError` when constructed or called (`connect` / `upgrade`
  through their callback or promise). Pinned, with the shim's whole
  export list, by `undici_exports_link_and_refuse_what_oam_cannot_run` (e2e).
- **Not exported at all** (an `import` of one is still a link-time `SyntaxError`):
  `getCookies`, `getSetCookies`, `setCookie`, `deleteCookie`, `parseMIMEType`,
  `serializeAMimeType`, `util`, `caches`, `EventSource`, `ErrorEvent` and `FileReader`.

**Request bodies on `undici.request`**

`undici.request()`, `undici.stream()` and a dispatcher's `request()` take every body undici's
Request takes and frame it as undici's `writeH1` does: a string, a Buffer, a typed array, a
`DataView` or an `ArrayBuffer` with its `content-length`; a Blob likewise, with its type as
`content-type` unless the caller set one; a Readable (anything with `pipe()` and `on()`), an
iterable or async iterable (a web `ReadableStream` included) streamed as it is produced --
chunked, or under the caller's `content-length` -- with backpressure from the transport. As
in undici the request goes out with the first non-empty chunk, and a stream that ends with
none is sent as no body (`content-length: 0` for a method that expects a payload). A chunk
that is neither a string nor a buffer fails with Buffer.byteLength's `ERR_INVALID_ARG_TYPE`,
a streamed body that runs past or ends short of its `content-length` with
`RequestContentLengthMismatchError` before anything complete reaches the wire, a stream that
errors (or an iterator that throws) with its own error, one that closes before its end with
undici's `RequestAbortedError`, and any other body type with undici's `InvalidArgumentError`
`body must be a string, a Buffer, a Readable stream, an iterable, or an async iterable`. The
caller's abort, a failed request and a response that is over before the body is -- the
origin closed, or its response body was read to the end or destroyed while the connection
stays open -- all stop it: a generator is returned, a stream destroyed with no error and
detached, and the connection closed, as undici resets the socket when a message completes
mid-write. Pinned against Node + undici 6.29.0 by
`undici_request_sends_every_body_undici_takes`,
`undici_headers_timeout_starts_when_a_streamed_body_ends` and
`undici_request_stops_its_upload_once_the_response_is_over` (e2e). Up to 0.17.1 every body that
was not a string or a buffer was stringified: a Readable went out as `[object Object]`, a
generator as `[object AsyncGenerator]`. What differs:

- **A FormData body's boundary** reads `----formdata-oam-0<11 digits>` where undici's reads
  `----formdata-undici-0<11 digits>`: the body is `multipart/form-data` as undici encodes it,
  with its length, three bytes shorter per boundary.
- **When a stream's framing is decided.** undici frames a Readable when it dispatches the
  request: an ended byte stream goes with `content-length`, an open one chunked. On a
  reused connection that is after the immediates already queued; on a fresh one, after the
  connect. oam decides one immediate after `request()` in both cases, so a stream that ends
  in that turn of the event loop -- synchronously, on a tick, a microtask or a queued
  immediate -- is framed as in Node (pinned by
  `undici_request_frames_a_stream_when_it_dispatches`, e2e), and one that ends while a fresh
  connection is still being made (a `setTimeout(0)` on loopback, measured) goes with
  `content-length` in Node and chunked in oam.
- **An early response stops the upload once its body is read.** undici stops a body still
  going out the moment the whole response has arrived, read or not; oam reads a response
  body only as it is consumed (see `bodyTimeout` below), so the upload stops when the
  response body has been read to its end or destroyed. A response nobody reads leaves the
  upload going until the request otherwise ends.
- **`strictContentLength: false`** on a dispatcher is not applied: a mismatch is refused as
  under undici's default, where undici would warn and send.

**How `undici.request` fails**

`undici.request()`, `undici.stream()` and a dispatcher's `request()` reject with the error
itself, as undici's do -- an undici class (`HeadersTimeoutError`, `BodyTimeoutError`,
`HeadersOverflowError`, `InvalidArgumentError`, ...) with its `name`, `code` and `message`,
a connect's `ECONNREFUSED` / `ENOTFOUND` error as given -- never with fetch's `TypeError:
fetch failed`. An oversized response head is counted as undici counts it, header names and
values without the status line's reason phrase (node's own `http.request` counts that too).
Pinned against Node + undici 6.29.0 by `undici_request_rejects_with_the_error_itself` (e2e).
Up to 0.17.1 only a late head was unwrapped: an oversized head was `fetch failed` with
node's http-parser cause `HPE_HEADER_OVERFLOW` (under the http-parser count, so a head
undici takes could be refused), and a refused connect was wrapped too. A connection the
server closes before its response rejects with undici's `SocketError` (`UND_ERR_SOCKET`,
`other side closed`), as undici's does; up to 0.17.1 it was a plain `Error` (`error sending
request for url (...)`, no `code`).

**`headersTimeout` and `bodyTimeout` on `undici.request` and `fetch`**

`undici.request()`, `undici.stream()` and a dispatcher's `request()` honour undici's two
per-phase stall limits (#218): a response head that does not arrive within `headersTimeout`
rejects the request with `HeadersTimeoutError` (`UND_ERR_HEADERS_TIMEOUT`), and a body that
goes `bodyTimeout` without a byte is destroyed with `BodyTimeoutError`
(`UND_ERR_BODY_TIMEOUT`), each chunk off the wire re-arming it -- one a decoder takes
without yielding anything yet included, so a compressed body trickled slower than its
limit as a whole but faster byte by byte is read whole, as in Node. The request's own value wins, then the
dispatcher's (`new Agent|Pool|Client({ headersTimeout, bodyTimeout })`, the global
dispatcher included), then undici's default of 300 s; `0` disables. On the request,
anything but a finite number `>= 0` is `InvalidArgumentError` `invalid headersTimeout` /
`invalid bodyTimeout`; a dispatcher's own value is checked first, as undici's `Client`
checks it -- an integer `>= 0`, else `headersTimeout must be a positive integer or zero` --
by a `Client` when it is built and by the others on the request (where NaN or an
Infinity, which undici's `Agent` and `Pool` lose in a JSON copy of their options, is the
default).
Pinned against Node + undici 6.29.0 by `undici_request_honours_headers_and_body_timeouts`
(e2e). Up to 0.17.1 both options were accepted and ignored.

`fetch()` -- global `fetch` and `undici.fetch` -- runs under the same two limits, as Node's
does: its dispatcher's (the `dispatcher` option's, else the global one's, a ProxyAgent's
for the origin's answer), else undici's 300 s, with or without `undici` imported (measured:
a plain `fetch` to a silent server fails at about 300.4 s in oam and 321 s in Node, whose
tick timer drifts; see the timers bullet below). A `headersTimeout` in the fetch init is not an option, in either runtime. A late
head rejects with `TypeError: fetch failed`, cause `HeadersTimeoutError`; a stalled body
errors its reader, `text()` / `json()` / `arrayBuffer()` and `for await` with `TypeError:
terminated`, cause `BodyTimeoutError`; a bad dispatcher value is the dispatcher's
`InvalidArgumentError` as the cause. Each cause is an instance of the shim's `errors.*`
once `undici` is imported, as an oversized response head's `HeadersOverflowError` is (case
277), and carries that class's name either way. Both limits run in the transport, one
implementation for `fetch` and `undici.request`. Pinned against Node + undici 6.29.0 by
`fetch_rides_its_dispatchers_headers_and_body_timeouts` (e2e),
`a_stalled_body_read_fails_after_the_body_timeout` and
`the_body_timeout_restarts_with_every_frame_off_the_wire` (`http_client_fetch.rs`). Up to 0.17.1 a
`fetch` had no limit at all: a server that never answered held it until its `signal` ended
it, and a cause from oam's transport was a plain `Error`.

As in Node, `headersTimeout` starts once the request is on a connected socket -- DNS (a
replaced `dns.lookup` or a `connect.lookup` hook), the TCP connect, the TLS handshake, a
connect function and a proxy tunnel count for nothing -- each redirect hop gets its own, and
a late head closes that connection. The transport runs it from the moment it has a
connection for the request, oam's own pool's or the socket a connect function handed back,
and only while one has it: a pooled connection that hands the request back unsent stops the
limit, and the fresh connection the pool dials in its place starts it again once connected,
as undici arms a new timer on the socket that next carries a request it re-queued (pinned by
`undici_phase_timeouts_measure_what_undici_measures` and
`undici_headers_timeout_on_the_pool_starts_once_connected`, e2e, and
`the_headers_timeout_stops_while_an_unsent_request_is_re_dialled` in
`crates/oam_core/tests/http_client_fetch.rs`). A streamed request body counts for nothing
either: undici ignores the timer while it writes one and restarts it from zero at the body's
end, and oam's transport holds it off until the body channel has ended and its last chunk is
taken (pinned by `undici_headers_timeout_starts_when_a_streamed_body_ends`). What differs:

- **An upload the origin stops reading.** undici re-arms the timer on every write the socket
  backs up on, so a streamed body stuck behind a server that stopped reading fails with
  `HeadersTimeoutError` after `headersTimeout` (measured: 64 MiB to a server that never reads,
  limit 500 ms, under 4 s in Node). oam's timer waits for the body's end, which never comes:
  the request stays open until the caller's signal ends it.
- **The timers run on undici's clock, from the arm.** undici runs `headersTimeout` and
  `bodyTimeout` on its FastTimer, which ticks every 499 ms: a timer is taken up at the next
  tick and fires at the first tick at least its delay after the one before, so anything up to
  998 ms lapses after about 1 s and longer delays in 499 ms steps (a 200 ms `headersTimeout`
  lets an 800 ms answer through; 1500 lapses after about 2 s). oam computes the same lapse
  (send.rs `fast_timer`) as if undici's clock started at the arm, which it does when no other
  undici timer is running; with one running, undici's next tick comes sooner, so Node can
  fire up to 499 ms earlier than oam. undici's tick timer also drifts a little each tick
  (its 300 s default lapses after about 321 s in Node, 300.4 s in oam). Up to 0.17.1 oam
  fired at the configured delay, failing requests Node completes. A delay above 2^31-1 ms
  (`headersTimeout: 2 ** 31` and the like, a common way to say "no limit") is held to that
  ceiling, about 24.8 days, where undici's timestamp-based timers never come due; a plain
  `setTimeout` would have fired it after 1 ms.
- **`bodyTimeout` runs only while the body is being read.** oam reads a `request()` or
  `fetch` body from the transport when something consumes it; undici reads ahead into the
  stream's buffer. So a stalled body nobody reads is left alone in oam, where Node destroys
  it with `BodyTimeoutError` (an uncaught `'error'` on a `request()` body if nothing listens)
  and closes its connection. A body that is read -- `text()`, `json()`, a `'data'` listener,
  `pipe()`, `stream()`, a `fetch` body's reader -- times out in both.
- **A cause's class with `undici` not imported.** Node's built-in `fetch` raises its
  bundled undici's classes, which are not the npm package's; oam has one undici, so with
  the shim loaded a cause is an instance of `errors.*` whichever `fetch` raised it.

**Request bodies on `fetch`**

`fetch()` sends a Blob or File as its bytes, its `type` as the Content-Type unless the caller
set one or it is empty; a URLSearchParams as its serialization, typed
`application/x-www-form-urlencoded;charset=UTF-8` unless the caller set a type; a string as
UTF-8, typed `text/plain;charset=UTF-8`; and no body or an empty one with `content-length: 0`
on POST, PUT and PATCH, as undici's writeH1 does. Pinned against Node by
`fetch_sends_blob_search_params_and_empty_bodies_as_node_does` (e2e). Up to 0.17.1 a Blob went
out as the text `[object Blob]`, a URLSearchParams as `text/plain`, and an empty POST with no
length. A FormData body is `multipart/form-data`, as Node encodes it (the boundary's prefix
differs: see the request-body bullets of entry 38).

**Streamed request bodies on `fetch`**

`fetch()` streams a `ReadableStream` or async-iterable body (a generator, a Node Readable) as
Node's does: chunked, or under the caller's `content-length` (checked as it goes:
`RequestContentLengthMismatchError` as the cause when it disagrees), nothing sent before the
first non-empty chunk and `content-length: 0` for a stream that ends empty, string chunks as
UTF-8 and byte chunks as they are, anything else failing with Buffer.from's
`ERR_INVALID_ARG_TYPE` as the cause. A stream that errors fails the fetch with `TypeError:
fetch failed` and its error as the cause; an abort rejects with the reason and stops reading
without cancelling the source; a response that is over while the body is still going out
stops it and closes the connection, as undici resets the socket; a redirect other than a 303,
which would have to resend the body, fails the fetch (cause an `Error` with an empty
message). The Request constructor's
refusals come first: a body on `GET` / `HEAD` (any body), a locked stream, a streamed body
without `duplex: 'half'`, and a `duplex` outside its enum. A sync iterable such as an array is
not streamed. Pinned against Node by `fetch_streams_a_readable_stream_or_async_iterable_body`
(e2e) and `a_fetch_cannot_follow_a_redirect_that_resends_its_streamed_body`
(`http_client_redirect.rs`). Up to 0.17.1 every such body was stringified and sent as text
(`[object ReadableStream]`, `content-type: text/plain;charset=UTF-8`, a 200), and a body on
`GET` was sent. What differs:

- **A disturbed but unlocked stream** (read from, then released) is sent from where it
  stands; Node refuses it as `disturbed or locked`.
- **An early response stops the upload once its body is read**, to its end or cancelled; Node
  stops it the moment the whole response has arrived, read or not (as for `undici.request`,
  above).

**Redirects**

- **`redirect: 'manual'` and `'error'` behave as Node's** (case 126): `'manual'` returns the
  `3xx` itself (`redirected` false, `url` the request's) and never requests the target;
  `'error'` rejects with `TypeError: fetch failed`, cause `unexpected redirect`, on a 301,
  302, 303, 307 or 308 with or without a `Location`; a value outside the enum is refused
  with Node's `Request constructor: ... is not an accepted type` message. Up to 0.16.2 every
  redirect was followed whatever the option said. `response.type` is `'basic'` under every
  mode, as in Node, and `'default'` for a constructed `Response` (case 208); up to 0.17.1 it
  was `undefined`. `Response.error()` and `Response.redirect()` are not implemented.
- **A `Location` that does not parse** fails the fetch with Node's `cause` (case 208): a
  `TypeError('Invalid URL')` with `code` `ERR_INVALID_URL`, `input` (the `Location`, read as
  UTF-8) and `base` (the URL that answered, with the fragment the request URL carried). Up
  to 0.17.1 the cause was a plain `Error('Invalid URL')`.
- **`http.request` on this transport returns a `3xx` as the response**, as Node's does (it
  asks the transport for `'manual'`); up to 0.16.2 it followed redirects by `fetch`'s rules.
  It does not decode the body either, and adds no `accept`, `user-agent` or
  `accept-encoding` to the request, as Node's does not (case 192); up to 0.17.1 it did
  both, as `fetch` does (entry 32).
- **`undici.request` follows redirects by undici's `RedirectHandler`, not by `fetch`'s
  rules.** Without `maxRedirections` -- the request's, else its dispatcher's (`new Agent({
  maxRedirections })`, a Pool's, a Client's); `null` and `0` are none -- a `3xx` is the
  response and nothing is requested from where it points. With it, that many redirects are
  followed and whatever answers next is the response, a `3xx` included, with no failure and
  no limit of 20; a value that is not a whole number from 0 up rejects with
  `InvalidArgumentError: maxRedirections must be a positive number` before any request. A
  `Location` on a port `fetch` blocks is dialled like any other, one with userinfo is
  followed without it (no `authorization` is made of it), and a `300` with a `Location` is
  followed like a 301. Measured on Node v22.22.2 + undici 6.28.1 and pinned by
  `undici_request_follows_only_under_max_redirections` (e2e) and
  `undici_request_redirects_skip_the_checks_that_are_fetchs` (`http_client_redirect.rs`).
  Up to 0.19.5 `undici.request()` (and what runs on it: `undici.stream()`, a dispatcher's
  `request()`) followed every redirect whatever `maxRedirections` said, failed the 21st with `fetch`'s `redirect
  count exceeded`, failed a hop to a blocked port with `bad port` and a userinfo `Location`
  with `fetch`'s credentials rule, and returned a `300`. What still differs: a `Location`
  whose scheme is not http(s) rejects with a plain `Error` (`URL scheme must be a HTTP(S)
  scheme`), where undici's rejects with `InvalidArgumentError` (`Invalid URL protocol: the
  URL must start with` `http:` `or` `https:`); and undici's `throwOnMaxRedirect` is not
  applied.
- **A redirect that drops a streamed request body does not wait for the body to end.** A
  `303` (or, on `undici.request`, any redirect answering an iterable body) can arrive while
  the body is still being written: the body is stopped, its connection closed -- as undici
  resets the socket of a request still going out when its response completes -- and the
  next request goes out on another. Up to 0.19.5 oam waited for that connection to return
  to its pool, which it does only once the body has ended, so a `fetch` whose stream stayed
  open hung for as long as it did. Pinned against Node by
  `a_redirect_that_drops_a_streamed_body_does_not_wait_for_its_end` (e2e).
- **A request written onto a pooled connection whose server FIN is in flight.** A server that
  answers and FINs in one callback (a 3xx then `end()`, a keep-alive timeout) leaves its FIN
  in flight while the next request is written. Node's request goes out later, after its event
  loop has read the FIN. oam's redirect loop still has no event-loop tick between the 3xx and
  the hop, and a checkout takes the connection whose response just completed; #155's fix is
  therefore in the pool: `reuse_h1` pops the entry FIRST (so no concurrent checkout can swap
  a younger one in mid-wait), waits until it is `FRESH_GATE` -- 250 us since the 2026-12-18
  re-sweep, waited out by yielding to the reactor (not a timer) -- re-reads the sender, and
  drops the entry if its dispatcher read the FIN during the wait,
  dialing fresh instead of writing into the close. It is a timing heuristic, not a guarantee:
  a FIN still in flight after 250 us can be raced, and the e2e guard
  `a_post_written_after_a_just_pooled_connections_fin_is_not_lost` tolerates 2 losses per
  400. Over TLS 250 us is not enough -- the close is a close_notify record a busy server sends
  a turn or more of its event loop after the answer, and 102-135 of 1,000 `GET` + `302`
  hops were read twice against a node TLS server where plain TCP and node's own client
  measure 0 -- so since 0.19.1 the pool also learns (#312), for http and https alike: an
  origin found, at the next request, to have closed a connection within 250 ms of answering
  on it is, for the next 60 s,
  not handed a connection parked less than 250 ms ago. A marked origin is also never
  *proven*; an unmarked origin is proven once two parked connections in a row are found still
  open 250 ms (`SETTLE`) after parking -- the idle survival is the evidence, never a response
  head, since an origin that answers and closes still answers a reuse that beats its FIN --
  and a proven origin then skips the `FRESH_GATE` wait for requests that may be resent
  (`GET`, `HEAD`, `PUT`, `DELETE`, `OPTIONS`, `TRACE`), while a `POST` pays the gate whatever
  its origin has proven. Proofs go with the pool's marks on `agent.destroy()` and are pruned
  with the idle entries by the reaper. A request to a marked origin dials, and of the
  connections those requests leave one is parked and the rest are closed; a connection that
  has sat idle longer is reused as before, and an origin never seen to do it is not
  affected. The cost is a connection per closely-following request to a marked origin,
  which one stray close (a restart, an idle timeout that fell just after an answer) also
  buys for a minute. A TLS connection also reports a close_notify its session has read
  before hyper has acted on it. With both, the same run measures 0-1 hops read twice and
  400 of 400 `POST`s through over five runs (the gate off/on figures below predate this).
  Node has no such rule: it reads the close before it writes. What stays open is the first
  request or two to such an origin, sent before there is anything to have learned from.
  A hop that could not be sent again -- one whose method is not idempotent, a `POST`
  that a `307` or `308` sends on -- never goes out on the connection its 3xx came on and does
  not pool it either (#271): the hop dials a connection of its own, a cost on that path alone.
  A connection whose response says `Connection: close` is never reused, as before.
  Measured on Windows arm64 against a node server, release builds, 8 concurrent chains of
  125 fetches per process (oam gate off vs on; node for comparison):
  - **FIN at once, `POST` + `307`.** The hop dials its own connection (#271), so the gate
    changes nothing: 0 of 1,000 fails before or after, and the server reads every request
    once (issue: 29 of 1,000 failed up to 0.17.1; e2e guards
    `a_post_never_goes_out_on_the_connection_a_307_came_on` and the pinned #155 test).
    The multi-process run (100 processes of 50 fetches, 8 at a time = 5,000) also measures
    0 fails either side, where the issue saw 595 and 1,137 of 16,000 pre-#271.
  - **FIN at once, `GET` + `302`.** The hop may be resent, so it takes the pooled
    connection. Gate off (the range spans the baseline, post-harness-fix and sweep-at-0
    runs): the server received 7-59 of 1,000 hops twice (the first copy
    written into the closing connection and read unanswered, then oam's one resend; the
    issue measured 21-32), 0 fetches failed. Gate on: 0 twice, 0 failed -- node's numbers.
    Node measured 0 doubles throughout (it can still fail this row under load, its own
    `UND_ERR_SOCKET`, same mechanism as the 0-5 ms case below).
  - **No redirect: `200` + keep-alive, then FIN at once.** The next request takes the
    pooled connection, as above. Gate off: 6-31 of 1,000 `POST`s fail (the issue saw
    19-29) and 0-26 of 1,000 `GET`s are read twice. Gate on: 0 fails and 0 doubles across
    the measured runs. Node fails none.
  - **FIN 0-5 ms after the 3xx.** Here Node loses the race too, and fails with
    `UND_ERR_SOCKET`: 2,561 of 16,000 `GET`s and 2,587 `POST`s, where oam up to 0.17.1 failed
    no `GET` (its one resend) and 1,948 `POST`s. Not measured since the `POST` hop dials its
    own connection.
  - **Server in the same process.** With oam as both server and client, the server's
    `socket.end()` sends its FIN only once the write before it has completed and JS has
    run again, so the hop wins far more often. Up to 0.17.1 45-60% of `POST` + `307`
    fetches failed (the hop now dials its own connection; not re-measured), and 60-69 of
    6,000 `GET`s with eight concurrent chains, where Node, as both, fails none. Node's
    client against the same oam server failed none either; oam's client against a Node
    server failed 579 of 5,000.

  oam resends an idempotent request (`GET`, `HEAD`, `PUT`, `DELETE`, `OPTIONS`, `TRACE`) once
  per hop, only when the dead connection had carried an earlier request and not a byte of
  a response arrived on it. Node never resends a written request: undici fails it with
  `UND_ERR_SOCKET` and `http.Agent` with `socket hang up`. The same resend applies to
  `http.request` and `undici.request`, which share the transport, and not only to redirect
  hops.

**Responses and requests**

- **A keep-alive `Agent`'s pooled connection outlives `agent.destroy()`.** oam's client now
  owns its connection pool (#216), so `agent.destroy()` is fixable -- but it is not wired yet:
  every hookless agent shares the one process pool, so destroying one agent must not evict the
  connections another agent is using, which needs a per-agent pool. Until then
  `agent.destroy()` does not close the connections the shared pool holds: one stays open until
  the server's keep-alive timeout closes it. Measured against an oam server with
  `keepAliveTimeout` 2000 ms and 4000 ms, its `getConnections()` read 0 about 3000 ms and
  5000 ms after `agent.destroy()`; with Node's client, within 500 ms. A pooled request's
  socket also emits no `'close'` when the server ends the connection (a server that answered
  `Connection: close` and closed it: no `'close'` 1.5 s later).
- **A reason phrase with a byte above 0x7F reads empty.** `statusText` and `statusMessage`
  are the phrase the server sent, as in Node -- `200 Custom Reason` reads `Custom Reason`,
  `299 Whatever` reads `Whatever`, a status line with no phrase reads `''`
  (`conformance/cases/195-status-reason-phrase.mjs`; up to 0.17.1 oam's own transport
  reported the status code's canonical phrase). What differs: the parser under hyper
  drops a phrase carrying obs-text, so `200 caf\xe9` reads `''` on both client paths,
  where Node's `statusMessage` is `café` and its `statusText` `caf�`. Over HTTP/2 (a
  dispatcher with `allowH2`), which has no reason phrase, `statusText` is `''`, as in Node.
- **A response header value's trailing whitespace is trimmed** (#182), on every client
  path and over both protocols. Measured against a raw-socket server sending
  `x-ows:   a<TAB>b   `, `x-trail-tab: v<TAB><TAB>` and `x-inner:  a   b  `: Node's `fetch`
  (and `undici.request` from npm) read `"a\tb   "`, `"v\t\t"` and `"a   b  "` -- the
  leading whitespace stripped, the trailing kept -- where oam's `fetch`, `undici.request`
  and `http.get` read `"a\tb"`, `"v"` and `"a   b"`. Whitespace inside a value is kept,
  and a leading run (`x-lead:<TAB><TAB>v`) reads `"v"`, in both runtimes. oam's reading is
  the standard one: RFC 9110 section 5.5 excludes the optional whitespace around a field
  value from the value, and it is what Node's own `http` module returns too
  (`res.headers` and `res.rawHeaders` read `"a\tb"`). Over HTTP/1 the parser under hyper
  (httparse) trims it before oam sees the value, so matching Node's `fetch` would mean
  re-reading header bytes the parser has already consumed, to reproduce a reading Node's
  `http` module does not share. Over HTTP/2, which oam's `fetch` speaks only through a
  dispatcher with `allowH2` (below), the value arrives as sent and oam trims both ends
  itself, so a `fetch` reads one value whichever protocol carried it. Up to 0.17.1 it did
  not: from an `http2.createSecureServer` with `allowHTTP1` sending `   a<TAB>b   `,
  oam's `fetch` negotiated h2 and read `"   a\tb   "`, leading run included, where Node's
  negotiated HTTP/1.1 and read `"a\tb   "`. Only code that compares a `fetch` response
  header value byte for byte can tell.
- **A response nobody has read holds the request's `'close'`.** The request's `'close'`
  follows the response's `'end'` and `'close'` on a connection that is not kept, and comes
  between them on a kept-alive one, as in Node, on both client paths
  (`conformance/cases/194-http-request-close-order.mjs`; up to 0.17.1 the request closed
  first on every connection that was not kept). What differs: Node closes the request
  when its socket closes, so with a `Connection: close` response left unread the request
  closes before the response is read; in oam it closes once the response has been. And
  a small response destroyed from the `'response'` listener reads `complete` `false`
  where Node, which had already parsed all of it, reads `true`.
- **Bodies are extracted as the Fetch Standard says, with two gaps.** `fetch`, `Request`
  and `Response` take a `Blob`/`File`, `URLSearchParams`, `FormData`, `ReadableStream` (or
  any async iterable; `duplex: 'half'` required), buffers and strings, with Node's
  content-type for each, and a streamed upload's chunks, a failing source and a redirect of
  a streamed body (every redirect but a 303 fails the fetch) behave as in Node (#154). What
  differs: a `FormData` body's boundary reads `----formdata-oam-0<11 digits>` where undici's
  reads `----formdata-undici-0<11 digits>` (same shape, three bytes shorter per occurrence);
  and nothing has `formData()`, neither a constructed `Request` / `Response` nor a fetched
  response. (A streamed body aborted or cut off stops being read, its source not cancelled,
  as in Node: see the streamed-body paragraph above.)
- **`Request` options oam keeps but does not act on.** `mode`, `credentials`, `cache`,
  `integrity`, `keepalive`, `referrer` and `referrerPolicy` are validated and read back as in
  Node (#180), and `mode` and `cache` shape the request headers as they do in Node (#178).
  Two change what Node's `fetch` does and not what oam's does: an `integrity` value is
  checked against the response body (a mismatch fails the fetch with cause
  `integrity mismatch`) where oam ignores it; and a `referrer` URL is sent as `referer`, cut
  down by the referrer policy (Node sends `http://b.test/` for a cross-origin
  `http://b.test/x?y`, the full URL for a same-origin one or under `unsafe-url`).
  `credentials` and `keepalive` change nothing in either. `mode: 'no-cors'` does not drop
  headers in either runtime.
- **The request header count is capped.** More than 24,576 distinct header names (fewer if
  the header table's hash-flooding defence rebuilds it) fails with
  `fetch: too many request headers`; Node has no cap (25,000 distinct names get a 200).
- **Two request-header shapes still differ from Node's `fetch`** -- measured against a
  raw-socket server, with everything else on the request line and in the header block
  identical. The ORDER differs (oam ends with `host`, Node begins with it; hyper places it).
  (A streamed body that ends without a chunk now goes out with `content-length: 0`, as
  undici, which holds the head until the first chunk, sends it.) `user-agent` is `oam/<version>`
  by design. What now matches, and used to not: `connection: keep-alive`,
  `accept-language: *` and `sec-fetch-mode` (the request's mode) on every fetch,
  `accept-encoding: gzip, deflate` over http and `br, gzip, deflate, zstd` over https (undici 8), and
  `identity` instead (appended to a caller's own value) on a request with `range`,
  `content-length: 0` on a `POST`, `PUT`, `PATCH`, `QUERY`, `PROPFIND` or `PROPPATCH` with no
  body or an empty one, the `cache` mode's `pragma` / `cache-control`, with a conditional
  request (`if-modified-since`, `if-none-match`, `if-unmodified-since`, `if-match`,
  `if-range`) in the default mode sent as a `no-store` one (#178); a caller `host`
  header is dropped (Node's one silent drop), a string body gets
  `content-type: text/plain;charset=UTF-8`, repeated names are combined into one
  comma-joined line, and a method is uppercased only when it is one of `DELETE`, `GET`,
  `HEAD`, `OPTIONS`, `POST`, `PUT` -- `{method: 'patch'}` goes out as `patch`, as in Node.
  Over HTTP/2 (below) the transport drops `connection`, which h2 does not have.
- **Each https client offers by ALPN what Node's offers** (#176;
  `conformance/cases/350-https-clients-alpn-offer.mjs`, e2e
  `https_clients_offer_what_nodes_offer_by_alpn`). undici 8's connector -- `fetch`,
  `undici.fetch`, `undici.request` -- offers `http/1.1, h2` (`allowH2` is on unless set
  false, since undici 7), so an h2-capable server answers `fetch` over HTTP/2, as on Node
  v26.13.1; `https.request`'s agent offers no ALPN at all, so the same server answers it over
  HTTP/1.1 and sees `false`. Up to 0.17.1 oam's handshake offered `h2, http/1.1` to every
  origin, `https.request` included, whose `res.httpVersion` then still said `1.1`; from
  0.17.2 to the move to Node v26 `fetch` offered `http/1.1` alone, as undici 6 did.
  `https.request` keeps to connections opened with its own offer, as Node's separate pools
  do; a `fetch` through an undici `Agent` with no lookup hook and an `allowH2` the same as
  the default shares the plain `fetch`'s connections, where Node's `Agent` opens its own
  (e2e `http2_secure_server_serves_an_allow_h2_fetch_over_h2`). A
  dispatcher with undici's `allowH2: false` -- the option, or `connect.allowH2`, which wins
  over it -- offers `http/1.1` alone, as undici's does; undici 8 no longer prints the
  `[UNDICI-H2]` experimental warning, and neither does oam. The option must be a boolean, as undici's `Client` requires:
  a `Client` built with any other value throws undici's `InvalidArgumentError`, and an
  `Agent` or a `Pool` fails each request with it (e2e
  `a_dispatcher_allowh2_that_is_not_a_boolean_is_refused_as_undicis_client_refuses_it`);
  `connect.allowH2` is tested for truthiness. Over HTTP/2 the client is hyper's rather
  than undici's experimental one, and three things differ there: a `POST` (or `PUT`, `PATCH`,
  ...) with no body carries the `content-length: 0` it carries over HTTP/1.1, where
  undici's h2 client sends none; the warning comes with the first response that arrived
  over HTTP/2, where undici prints it when it connects -- so a redirect chain whose only h2
  hop is not the last warns in Node alone; and a request the server turns away unprocessed
  -- a GOAWAY (`NO_ERROR`) whose last stream id is below it, or `RST_STREAM`
  (`REFUSED_STREAM`) -- is sent again, up to twice (hyper's and reqwest's allowance), where
  undici fails it at once, `UND_ERR_SOCKET`
  `HTTP/2: "GOAWAY" frame received with code 0` after one connection. A `connect.lookup`
  dispatcher counts those resends across its waits for the hook: it asks the hook once per
  connection and gives up where a plain fetch does (e2e
  `a_hooked_h2_fetch_stops_resending_after_goaway_as_a_plain_one_does`). _(probed: Node
  v22.22.2 + undici 6.24.1 against `http2.createSecureServer({ allowHTTP1: true })`, and
  the GOAWAY case against a raw TLS h2 server; `REFUSED_STREAM` not measured on Node)_
- **Decoding** keeps its own entry: 32.

**What a `fetch` refuses before it dials** (all matching Node, listed because a caller sees
an error where oam used to send something)

- A URL carrying credentials (`http://u:p@host/`) is refused with Node's
  `TypeError: Request cannot be constructed from a URL that includes credentials: <url>`;
  nothing reaches the wire. `http.request` and `https.request` still turn userinfo into
  Basic credentials, because there it IS Node's documented `auth` option.
- A URL that does not parse throws Node's `TypeError: Failed to parse URL from <input>` with
  a `TypeError` cause carrying `code` `ERR_INVALID_URL` and `input` (it is the error
  `new URL()` throws, as in Node; case 237); a non-`http(s)` scheme rejects with
  the cause `Error: unknown scheme`. Both used to be `TypeError: fetch failed` with the cause
  `Error: builder error`, which named neither.
- Everything the `Request` constructor refuses, because `fetch` builds its request through it
  as Node's does (#180): a `GET` or `HEAD` with a body (`Request with GET/HEAD method cannot
  have body.`), a method that is not a token or is `CONNECT` / `TRACE` / `TRACK`, a
  `RequestInit` enum value outside its list, `mode: 'navigate'`, a streamed body without
  `duplex: 'half'`, and a re-used `Request` whose body was already read (`Cannot construct a
  Request with a Request object that has already been used.`). These checks run before an
  aborted signal is looked at. A `Request` as the first argument is unwrapped field by field
  with `init` winning, its body is sent, and its signal and redirect mode apply.
- `transfer-encoding`, `keep-alive`, `upgrade`, `expect`, and a `connection` whose value is
  neither `close` nor `keep-alive` (case-insensitively -- `close, transfer-encoding`, the
  CL.TE evasion, is the one that matters) are refused with undici's texts
  (`invalid transfer-encoding header`, `invalid keep-alive header`, `invalid upgrade header`,
  `expect header not supported`, `invalid connection header`), as the `cause` of a
  `TypeError: fetch failed`. As in Node, the cause is an instance of the matching undici
  error class (`InvalidArgumentError`, `NotSupportedError`,
  `RequestContentLengthMismatchError`; `HeadersOverflowError` for a response head over the
  limit) with its `UND_ERR_*` `code` and undici's `Symbol.for('undici.error.*')` brands, so
  `cause instanceof undici.errors.InvalidArgumentError` holds for the built-in `undici` and
  for a copy from `node_modules` (case 209); `undici.request` rejects with the error itself.
  Up to 0.17.1 the cause was a plain `Error` with that `name` and no code. An accepted `connection`
  goes out lowercased, as node's does; `te`, also hop-by-hop, goes out untouched, because
  node sends it.
- A `content-length` that disagrees with the body is refused as
  `Request body length does not match content-length header`, where hyper would otherwise
  frame the request at the DECLARED length and silently truncate the body. Node refuses a
  content-length LONGER than the body with the same message, and a SHORTER one by never
  dispatching the request at all (it hangs until its own timeout); oam refuses both.

Node draws the line in two places, and so does oam. The five hop-by-hop refusals and the
content-length check are undici's DISPATCH rules -- `undici.request` builds the same internal
Request as `fetch`, so it gets them too (measured: `undici.request` with
`transfer-encoding: chunked` throws `invalid transfer-encoding header` and nothing reaches
the wire). Everything else in that list is Fetch-level and `fetch` only: `undici.request`
SENDS a caller `host` header and leaves the method as written, both measured. `http.request`,
`https.request` share the op but get neither set, because Node applies neither to them --
they set these headers legitimately. (`http2.connect` refuses node's HTTP/1
connection-specific headers itself, as node's does.)

`undici.request` runs on `fetch` in oam but rejects as Node's does: with the error itself --
an undici error for a refusal or a failure undici raises (its connect timeout, a response head
over the limit), the transport's for a failed connect (`connect ECONNREFUSED`, `getaddrinfo
ENOTFOUND`, a proxy that refuses the connection) -- not with `TypeError: fetch failed` around
it; and a body that fails mid-read errors with undici's `SocketError` /
`ResponseContentLengthMismatchError` / `HTTPParserError` itself, not fetch's
`TypeError: terminated` (`undici_request_body_and_connect_failures_reject_unwrapped` and
`undici_request_rejects_with_the_error_itself`, e2e). Up to 0.17.1 a failed request arrived
as `TypeError: fetch failed`, and a failed body as a plain `Error` with no `cause`.

A refusal is an instance of the shim's undici class
(`errors.InvalidArgumentError`, `errors.NotSupportedError`,
`errors.RequestContentLengthMismatchError`) with undici's `code` and message and no `cause` --
as Node's does. It also applies undici's own content-length rule rather than `fetch`'s: the
caller's `content-length` is consumed, checked against a body of known length on a method
that sends one (not on `GET`, `HEAD`, `OPTIONS`, `TRACE`, `CONNECT`), and replaced by the
real length; a `POST` / `PUT` / `PATCH` with no body goes out with `content-length: 0`, and
an unparseable value is `invalid content-length header`. Pinned against Node + undici 6.29.0
by `undici_request_frames_and_refuses_as_undici_does` (e2e). Up to 0.17.1 every refusal
arrived as `TypeError: fetch failed` with the undici-named error as `cause`, a bodyless `POST`
carried no `content-length`, and a flat `[name, value, ...]` header array was sent as
garbage.

**`http.request` argument and option handling**

- **A request path is normalised, where Node sends it verbatim.** Node writes `path` as an
  opaque request target: `{path: 'noslash'}` puts `GET noslash HTTP/1.1` on the wire and
  `{path: '/café'}` writes the raw byte `0xE9`. oam carries the request as a URL, so a
  path that does not start with `/` is given one and a non-ASCII path is percent-encoded.
  Node's two guards -- `ERR_UNESCAPED_CHARACTERS` for a path outside `0x21-0xFF` (a space, a
  tab, a CR/LF) and `ERR_SOCKET_BAD_PORT` / `ERR_INVALID_ARG_TYPE` for the port -- are
  applied first, with Node's exact messages, so the normalisation only ever sees a path Node
  would also have sent. This is what keeps the connect target where `hostname` says: without
  it, `{hostname: SAFE, port: GOOD, path: '@other.host:PORT/x'}` reached the OTHER origin.
- **A `host` the URL parser would rewrite goes to the resolver as written.** oam's client
  carries a request as a URL, and the URL parser rewrites spellings Node's resolver refuses
  (percent-escapes, octal and zero-padded IPv4, a trailing dot on an address, a tab, IDNA,
  fullwidth digits), which would send the request to an address Node never dials. So a
  name the parser cannot hold, holds only rewritten, or holds bracketed goes over
  `net.connect` with the string as given, and the platform's `getaddrinfo` answers it as it
  answers Node (`ENOTFOUND` for all of those on Windows; glibc's resolver takes octal
  IPv4), with Node's `ERR_INVALID_CHAR` thrown first for a Host header no header may carry
  (`conformance/cases/121` and `122`). Up to 0.16.2 the parser's rewrite was dialled. The
  resolver is handed what Node's is: the UTS #46 ToASCII form of the name (Node's
  GetAddrInfo runs `ada::idna::to_ascii` before getaddrinfo, and so does oam's, for
  `dns.lookup`, `net.connect` and `tls.connect`), so a soft hyphen vanishes and a fullwidth
  or superscript digit is a digit, and a name ToASCII refuses is `getaddrinfo EINVAL`; the
  error names the host as written. Up to 0.16.2 oam's resolver took the name raw.
- **A port that is a coercible string dials the same place, but the `Host` header differs.**
  Node dials the coercion and writes the caller's raw spelling: `port: '0x50'` sends
  `Host: 127.0.0.1:0xc4df`, and `port: ' 50399'` sends `Host: 127.0.0.1: 50399`. oam dials
  the same port and writes the normalised number.

**The environment proxy, an oam extension**

`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` (uppercase first, then lowercase)
always route `fetch` in oam. Node v22.22.2's `fetch` ignores them unless
`NODE_USE_ENV_PROXY=1` (or `--use-env-proxy` in `NODE_OPTIONS`) is set, and with it set
tunnels even an http destination through `CONNECT` (and warns that `EnvHttpProxyAgent` is
experimental). `http.request` / `https.request` follow Node: without that setting they dial
the destination themselves, so `res.socket.remoteAddress` is the destination's, never the
proxy's; with it, a request over Node's own global agent goes through the proxy (an http
destination in absolute form), and one over any other agent -- `agent: false`, a
`new http.Agent()`, a replaced `http.globalAgent` -- still dials directly. Up to 0.16.2 oam
sent every `http.request` through the proxy. Under `NODE_USE_ENV_PROXY=1` oam's rules are
the transport's, not Node's: Node reads `http_proxy` before `HTTP_PROXY` and never reads
`ALL_PROXY`. `oam --use-env-proxy` on the command line is not accepted.
The variables are read from the OS environment once per run, so assigning
`process.env.HTTP_PROXY` (or `NODE_USE_ENV_PROXY`) changes nothing, and a set
`REQUEST_METHOD` (a CGI environment) turns them all off for `fetch`. An http
destination goes to the proxy in absolute form, with `proxy-authorization` from the proxy
URL's credentials; an https destination goes through a `CONNECT` tunnel carrying those
credentials and oam's `user-agent`, with the request's ALPN offer (above) going to the origin
inside it. The handshake with an `https://` proxy itself offers no ALPN. A refused or unresolvable proxy
fails with Node's connect error naming the proxy. A `socks` proxy URL is not supported and
fails every request it applies to: `fetch` with `error sending request for url (...)`,
`http.request` (under `NODE_USE_ENV_PROXY=1`) with `ECONNRESET` `socket hang up`.

_(probed)_ Node v22.22.2 + undici 6.24.1 vs oam on Windows, the same scripts, unless marked
_(source)_; the `connect.lookup` behaviour is pinned by e2e tests.

### 39. An HTTP server's `req.socket` and the socket its `'connection'` hands out

`req.socket` on an `http` or `https` server carries the connection's own addresses, spelled as
Node spells them: `remoteAddress` / `remotePort` / `remoteFamily`, `localAddress` /
`localPort` / `localFamily`, and `address()` for the local end. An IPv4 client of a
dual-stack `::` listener is `::ffff:a.b.c.d` with family `IPv6`, and so is the local end it
reached (`localAddress` `::ffff:127.0.0.1` for a client of `127.0.0.1`), as in Node. Since
0.17.2 oam's listener clears `IPV6_V6ONLY` as libuv does, unless `ipv6Only` is set
(`crates/oam_core/src/tcp.rs` `bind_listener`, entry 36), so a `::` listener -- and a
`listen(port)` with no host, which binds `::` -- takes IPv4 clients on every platform; up to
0.17.1 it was IPv6-only on Windows and an IPv4 client of it was refused with
`ECONNREFUSED`. A link-local peer carries
its scope: the interface index on Windows (as Node), the interface name on Linux (as Node),
and the index elsewhere, where Node writes the name. `req.connection` is the same object.

The socket is the CONNECTION's, as Node's is. A server emits `'connection'` once per
connection, before a byte is read off it (and, on an `https` server, before its handshake:
entry 42), with the plain socket; on an `https` server the socket `'secureConnection'` hands
out supersedes it. That object is `req.socket`, `res.socket` and `req.client` for every
request on the connection, so two keep-alive requests see one object as they do in Node, and
it emits `'close'` when the connection ends. A listener that destroys it stops the client
being served: nothing on the connection is read or parsed until the listeners have run.
An `https` connection's socket also reports the handshake (`encrypted`, `authorized`,
`authorizationError`, `alpnProtocol`, `servername`, `getPeerCertificate()`,
`getPeerX509Certificate()`, `getProtocol()`, `getCipher()`).

What still differs: the socket is an `EventEmitter` with the addresses, `address()`,
`setTimeout`, `destroy`, `end` and `resetAndDestroy`, not a stream -- the connection is read
and written natively -- so it has none of `write`, `pause`, `resume`, `setNoDelay`, `setKeepAlive`,
`ref`, `unref`, `cork`, `pipe` or `read`, and `constructor.name` is `EventEmitter`. It
answers `instanceof net.Socket` (and an `https` connection's also `instanceof
tls.TLSSocket`) by brand, as oam's own `TLSSocket` does (entry 34), because a check that
filters clients in a `'connection'` or `'secureConnection'` listener is often written
behind exactly that test; code that reads the test as a promise of the stream API will find
the method it reaches for missing. An `'upgrade'` listener gets a real `net.Socket` for the
connection, and the request's `req.socket` is that socket, as in Node; the socket
`'connection'` handed out for the same connection closes at the handover rather than with
the upgraded socket.

When the connection closes under an exchange, the socket's `'close'` drives the rest, as in
Node: it comes once the connection has closed (the native side reports it), and its listeners
run in the order they were added -- the server's own first (the request's `'aborted'`), then
a `'connection'` listener's, then the response's (its `'close'` without `'finish'`), then the
handler's; the request's `'error'` and `'close'` follow on the next tick. A `destroy(err)`
-- on the socket, or through `req.destroy(err)` -- emits `'error'` on the next tick, the
server's `'clientError'` hearing it first (Node's socketOnError, the socket's first
`'error'` listener; once per socket), and `'close'` with `true`. Up to 0.17.1
`'clientError'` never heard it. An `https` connection's plain socket closes before its TLS
socket, as Node's does. That holds whoever closed it --
`destroy()`, `destroy(err)` or `resetAndDestroy()` on the socket, `req.destroy()` (which
closes the connection even once the response is under way, as Node's does), or the client
going away after the response started
(`conformance/cases/272-http-server-connection-close-order.mjs`). Up to 0.17.1 a socket JS
destroyed emitted `'close'` on the next tick, before `'aborted'` and the response's
`'close'`; a client that went away after the response started closed the response before the
socket; and a `req.destroy()` once the response was under way left the connection open and
the response never closed.

A request body the connection fails on while the handler reads it is the connection's
failure, as in Node: the client went away mid-body (the parser's `HPE_INVALID_EOF_STATE`,
`Parse Error`), reset the connection (the socket's `read ECONNRESET`, with `errno` and
`syscall`), or sent a malformed chunk-size line (`HPE_INVALID_CHUNK_SIZE`, `Parse Error:
Invalid character in chunk size`). Node's socketOnError gets it: the server's
`'clientError'` with the error and the connection's socket, or, with no listener, the socket
destroyed with it -- its `'error'`, then its `'close'` with `true` aborting the request as
above (case 272). Up to 0.17.1 the request was destroyed directly: `'aborted'`, its
`'error'` and `'close'`, then the response's `'close'` and the socket's with `false`, and
no `'clientError'`. What differs: a malformed chunk's parser error has no `bytesParsed` or
`rawPacket` (Node's count the bytes of the failing read and carry them), and a malformed
body is answered `400` by the native server even when a `'clientError'` listener is there
to answer it (Node leaves the answer to the listener).

A client that resets the connection -- between keep-alive requests, with the response under
way, or before the handler has answered -- is reported as Node reports it: the socket that
reads it (an `https` connection's TLS socket) gets `read ECONNRESET` (with `errno` and
`syscall`), the server's `'clientError'` hearing it first, then the socket's own `'error'`
listeners, and it closes with `true`; the exchange it cut short is aborted from that
`'close'` as above, and a write to its response then calls back with
`ERR_STREAM_DESTROYED` (`conformance/cases/282-http-server-peer-reset.mjs`). Up to 0.17.1
the socket closed with `false` and no error, `'clientError'` heard nothing, and the late
write called back with no error.

A client that goes away or resets mid-body after the response has finished is reported on
the socket as Node reports it -- `HPE_INVALID_EOF_STATE` or `read ECONNRESET`, and `'close'`
with `true` -- and the request, which Node's server no longer holds, emits nothing
(`conformance/cases/296-http-server-request-after-response-finished.mjs`); up to 0.17.1 the
socket closed with `false` and the request was aborted (`'aborted'`, ECONNRESET `aborted`).

What still differs around a close: the socket never emits `'end'`. A server request emits
`'close'` only when it is destroyed or
aborted -- Node's destroys itself once read to the end, so its `'close'` follows `'end'` on
every exchange; a request read to the end whose connection then closes gets its `'close'` there, without an
error, where Node's came earlier. A client that half-closes or goes away while the handler
has not read the request body is not noticed until the server's timeouts end the connection;
Node notices at once (`'aborted'`, the socket's `'close'`). Of two pipelined requests Node
dispatches both before a `destroy()` in the first one's handler takes effect; oam the first.

A client that half-closes right after its request -- `socket.end(request)`, a FIN behind the
last byte -- gets no response from oam's `node:http` server: hyper reads the EOF while the
request is being answered and drops the exchange, whatever the handler writes. Node's
socketOnEnd aborts the exchange only after the handler's turn has run, so a handler that
answers synchronously, in a microtask, a `process.nextTick` or a promise chain is answered in
full (status, body and last-chunk), and one that answers from `setTimeout(0)`,
`setImmediate` or later gets nothing -- a chunked or sized body begun in the turn goes out
only as far as it was written, never terminated (measured on v22.23.5 with `net.connect` +
`end(request)` over GET, `Connection: close`, sized and chunked POSTs, and 2 to 100
synchronous writes; two pipelined requests answered in their turns are both answered).
A keep-alive client, and one that half-closes only after it has read the response, is
served as Node serves it. Matching Node takes a turn-accurate signal from JS to the
connection about whether the handler answered before the 'end'; an attempt at it
(a hyper hook holding the EOF until JS settled) lost data on handlers writing many chunks and
was backed out.

`resetAndDestroy()` is `net.Socket`'s own function (the same object) and does what Node's
does: the connection closes with a reset -- the client's read fails with `read ECONNRESET`,
nothing unsent reaches it, a response being written included -- the socket is returned,
destroyed at once, and its `'close'` says `false`; the request it was carrying is aborted
(`'aborted'`, then ECONNRESET `aborted`). From a `'connection'` listener it refuses the client
before a byte is read. An `https` connection's socket throws `ERR_INVALID_HANDLE_TYPE`, as
Node's server-side `TLSSocket` does (`conformance/cases/254-http-reset-and-destroy.mjs`). Up
to 0.17.1 the socket had no `resetAndDestroy` and the call threw a `TypeError`.

`req.socket.readable` and `req.socket.writable` are Node's: both true while the connection
is up -- after the request body has ended, and after the response has been sent, for the
next keep-alive exchange -- and both false with `destroyed` once it is destroyed or the
connection closes under the exchange. `res.socket` and `res.connection` are the same object,
and `res.finished` is Node's deprecated flag. on-finished reads exactly these (express,
body-parser, morgan, serve-static), and up to 0.16.2 none of them was there, so every
request looked already finished and `express.json()` / `express.urlencoded()` left
`req.body` undefined. Case 165 holds them to Node's.

_(probed)_ Node v22.22.2 and oam, http and https servers on `0.0.0.0`, `::`, `127.0.0.1` and
`::1`, clients from four local IPv4 and three IPv6 addresses. The https socket's identity
and lifetime: case 168. The `'connection'` event and what a listener that refuses a client
there decides, on `http`, `https` and `tls` servers alike: case 169.

### 40. The HTTP server's request parser: what still differs

The server applies Node's rules for the framing of a request -- `Content-Length` with
`Transfer-Encoding`, a repeated `Content-Length`, a coding after `chunked`, bare-LF line
endings and obs-fold are all `400`, on plain and upgrade requests -- and Node's
`maxHeaderSize` count (`431`), with `insecureHTTPParser` / `--insecure-http-parser`
relaxing what Node's relaxes. For a method other than CONNECT, a request target that is
neither origin form, `*...` nor absolute form with a scheme of letters (`abc`, `host:443`,
`.`, `1http://x/`, `http://h#f`) is `400` in either mode, and `req.url` is the target byte
for byte as sent -- an absolute form keeps its spelling, a fragment stays, as in Node
(`conformance/cases/159-http-server-request-target-forms.mjs`; up to 0.16.2 those targets
reached the handler with a `req.url` of `""`, and `req.url` was hyper's rewrite of the
target). The parser underneath is hyper's, so some heads still get a different answer:

- **oam refuses, Node accepts:** `Transfer-Encoding` on an HTTP/1.0 request; request lines
  with `HTTP/2.0`, no version (HTTP/0.9) or two spaces; an absolute-form target with an
  empty authority (`http://`, `http:///p`, `abc://`); a request target over 65534 bytes
  (`414`; Node answers `431` from the byte count). Under `insecureHTTPParser`, obs-fold,
  control characters in values, `Transfer-Encoding` codings other than a final `chunked`,
  whitespace after a chunk size, and `Content-Length`, `Transfer-Encoding` or obs-fold in a
  chunked body's trailers stay refused.
- **oam accepts, Node refuses:** lowercase or unknown methods (`get`, `FOO`) and an
  HTTP/1.1 request without `Host` (Node's `requireHostHeader`, which oam does not
  implement).
- An empty `Transfer-Encoding` -- alone or next to `Content-Length` -- is `400`, and a
  `Content-Length` value followed by a tab (`Content-Length: 5<TAB>`) is read as `5`, as in
  Node v22.23.5 (llhttp 9.4.4); Node v22.22.2 served the former and refused the latter.
- **`server.maxHeadersCount`** works as Node v22.23.5's (#202; CVE-2026-58044, nodejs/node
  c8525ac3a6): a head carrying more header fields than the limit is refused with `431`
  (`null`, the default, allows 1000; `0`, a negative count or `NaN` is no limit; the count
  is taken as Node's `maxHeadersCount << 1` int32 pair limit). Node v22.22.2 served such a
  request with the extra fields dropped. oam reads the limit when the server starts
  listening, Node per connection, so a change after `listen()` reaches oam's next server
  only. A refused head is answered natively and does not emit `'clientError'`.
  `conformance/cases/185-http-server-max-headers-count.mjs` holds it to node v22.23.5.
- A malformed chunked body is answered with Node's status (`400`, or `413` for chunk
  extensions over the limit) when the handler has not responded yet, and the handler's
  request aborts with `ECONNRESET`, as in Node. On the HTTP/1 side of `http2.createServer`
  the body is read before the handler runs, so a body refused as malformed reaches no
  handler (Node runs it on the headers, and its request aborts); an `https` server now
  streams the body and dispatches the handler on the head, as node and oam's `http` server
  do, so an https handler answers (and cuts) an upload before it finishes (#203).
- A chunked body's trailer fields are in `req.trailers` and `req.rawTrailers` once the
  body has ended, combined as Node combines them, but `rawTrailers` has the names
  lowercased and a repeated name's values side by side.
- Header and trailer values now read as Node's parser reads them, one code point per byte
  (latin1), in `req.headers`, `req.rawHeaders`, `req.trailers`, an `http2.createServer`
  request's headers and an `oam.serve` Request's `headers`. Up to 0.17.1 they were decoded
  as UTF-8: the bytes of a UTF-8 `café` read as `café` where Node reads `cafÃ©`, and a lone
  `0xE9` -- what Node's client writes for `é`, and oam's since #174 -- as U+FFFD. The e2e
  test `request_header_bytes_round_trip_oam_to_oam_as_latin1` holds an oam-to-oam round
  trip of `café`.
- A refused head is answered with `content-length: 0` and `date` headers next to
  `connection: close` (Node: `Connection: close` alone). There is no `'clientError'`
  event for it (an `https` server emits one only for a failed TLS handshake, entry 42).
- A head that never ends is refused once it outgrows hyper's read buffer, four times the
  limit (64 KiB for the default), rather than when its count crosses the limit.
- Upgrades and CONNECT are routed as Node routes them -- a request with an `Upgrade`
  header and `upgrade` in `Connection` goes to `'upgrade'` while the server has an
  `'upgrade'` listener and is an ordinary request otherwise, every CONNECT goes to
  `'connect'` or has its socket destroyed, on any request of a connection -- with these
  differences. An upgrade request that declares a body (`Content-Length` above 0, or
  chunked) is an ordinary request; Node hands those bytes to the listener as `head`. When
  an upgrade or CONNECT arrives in the same read as an earlier request on the connection,
  oam answers the earlier one first; Node hands the socket over before that answer is
  written, and it is lost. The HTTP/1 side of `http2.createServer` serves an upgrade request
  as an ordinary one whatever the listeners, and closes a CONNECT (Node hands either to its
  listener, when there is one); an `https` server hands an upgrade or CONNECT to its
  `'upgrade'` / `'connect'` listener with a `tls.TLSSocket`, as node does (#205).
- A server's `maxHeaderSize` and `insecureHTTPParser` are read when it starts listening;
  Node reads them for each new connection, so changing them on a listening server takes
  effect there and not here.

_(probed)_ Node v22.22.2 (default and `--insecure-http-parser`) and oam, the same 90 raw
request heads over TCP, 16 chunked bodies, 40 chunk extensions and 15 trailer sections; the
v22.23.5 changes above re-measured on v22.23.5. One of those 40 extensions changed its
verdict there: a DEL (0x7f) inside a quoted chunk-extension value (`5;a="<DEL>"`), which
v22.22.2 served, is `400` in v22.23.5 (llhttp 9.4.4).

### 46. The HTTP server's response head: what still differs

An `http` or `https` server response checks its headers as Node's `OutgoingMessage` does,
with Node's errors and in Node's order: `setHeader`, `appendHeader`, `setHeaders(Headers |
Map)`, `writeHead`'s headers (an object, a flat `[name, value, ...]` list or a list of
pairs), `addTrailers`, `http.validateHeaderName` and `http.validateHeaderValue` refuse a name
that is not a token (`ERR_INVALID_HTTP_TOKEN`), an `undefined` value
(`ERR_HTTP_INVALID_HEADER_VALUE`) and a value holding a control character or a code point
above U+00FF (`ERR_INVALID_CHAR`); `writeHead` and the implicit head refuse a status outside
100-999 (`ERR_HTTP_INVALID_STATUS_CODE`) and such a status message; and once the head is out
the header methods throw `ERR_HTTP_HEADERS_SENT`. A value up to U+00FF goes on the wire as
Node writes it, which depends on what is sent first: joined to a string body in utf8 (or no
encoding) the head is UTF-8 (`café` is `caf\xc3\xa9` from `res.end('text')` or
`flushHeaders()`), and before anything else -- a chunk-size line, a Buffer, a string in
another encoding, nothing -- it is one byte per code point (`caf\xe9`). An `http.request`'s
head follows the same rule, on every path oam sends it by -- its own transport, an agent's
socket, a head written by hand for an upgrade or CONNECT -- (`req.end('text')`, a GET's
`write('text')`, `flushHeaders()` send UTF-8; `req.end()`, a Buffer, a POST's chunked
`write('text')` one byte per code point; `conformance/cases/271-http-request-header-bytes.mjs`),
where oam's client wrote every value one byte per code point. Up to 0.17.1 oam
stored any header -- `res.setHeader('y', '€')` did not throw -- and wrote every value as its
UTF-8; a CR or LF reached hyper and was answered `500`. `appendHeader` wrote to the wrong
store, and `setHeaders` and `addTrailers` did not exist.
`writeHead()` -- or the first `write()`, `end()` or `flushHeaders()`, when it was not called
-- builds the head as Node's `_storeHeader` does: `headersSent` turns true, the status, the
fields and the body's framing are fixed (a later `statusCode` does not change the status
line), and headers handed to `writeHead()` on a response no header method has touched go into
the head only, so `getHeader()` and the rest never see them. The body is framed by Node's
rules: by a `content-length` or `transfer-encoding` field when there is one; otherwise not at
all for a HEAD request or a 204 / 304 (what `end()` was given is dropped, and no
`content-length` goes out for it; one the handler set goes out as set, a 304's included,
where hyper used to drop a 204's and a 304's, `vendor/hyper-1.10.1/OAM-PATCH.md` item 16), by length when `end()` built the head, and chunked when
`writeHead()` did -- so `writeHead(200); end('text')` is chunked, and `writeHead(200); end()`
sends the last chunk alone. Up to 0.17.1 `headersSent` stayed false until the first body
bytes, `writeHead()`'s headers showed in `getHeader()`, a later `statusCode` was sent, every
`end()` sent a `content-length` (a HEAD response's for the body it dropped), and a second
`writeHead()` added its headers to the first one's. The status line carries the response's
status message -- `statusMessage`, or `writeHead()`'s reason, in the head's bytes -- where
oam used to send the standard reason phrase whatever the message said (and hyper's spelling
of it: `I'm a teapot` for Node's `I'm a Teapot`, `<none>` for Node's `unknown`).
An HTTP/1.0 request's response is Node's too: `req.httpVersion` (and `httpVersionMajor` /
`httpVersionMinor`) say `1.0`; the status line says `HTTP/1.1`; a connection header the
handler set goes out as it was set, and otherwise Node's is sent: `Connection: keep-alive`,
and the connection is kept, when the request said `Connection: keep-alive` and the body is
framed (a `content-length` field, or chunks for a `TE: chunked` request), else `Connection:
close`; a body is ended by closing the connection
(`end('text')` sends no `content-length`) unless the request sent `TE: chunked`, which gets
the chunked body -- and its trailers -- an HTTP/1.1 client would; a `transfer-encoding` header
the handler sets is honoured; and a `Trailer` header on a body that cannot be chunked (there,
on a 204, or beside a `content-length`) throws `ERR_HTTP_TRAILER_INVALID` from whatever builds
the head, as Node's does (`vendor/hyper-1.10.1/OAM-PATCH.md` item 13 has the hyper side). Up
to 0.17.1 `req.httpVersion` was always `'1.1'`, the status line said `HTTP/1.0`, no
`Connection` header went out (to a `Connection: keep-alive` request, hyper's `keep-alive`,
even over a `close` the handler set, and even before a body it ended by closing), `end('text')`
sent a `content-length`, a `TE: chunked` client got no chunks and a `Trailer` header never
threw (`vendor/hyper-1.10.1/OAM-PATCH.md` item 15 has the connection header).
`conformance/cases/250-http-response-header-validation.mjs`,
`251-http-response-header-bytes.mjs`, `266-http-writehead-builds-the-head.mjs`,
`267-http-response-reason-phrase.mjs`, `268-http-response-trailers.mjs` and
`269-http-response-http10.mjs` hold this to node v22.23.5. What still differs:

- **A body Node ends by closing the connection is chunked over HTTP/1.1.** With its
  `transfer-encoding` header removed (`res.removeHeader('transfer-encoding')`) and no length
  known, Node sends the body bare and closes the connection after it; hyper, which frames
  oam's responses, has no way to end an HTTP/1.1 body by closing, and chunks it.
- **A connection header the handler removed, or set on a request that said `close`.** On
  an HTTP/1.0 request that said `Connection: keep-alive`, after
  `res.removeHeader('connection')` Node sends no connection header and keeps the connection
  when the body is framed; hyper sends `Connection: keep-alive` there (and nothing, closing,
  when it is not, as Node). On an HTTP/1.1 request that said `Connection: close`, a
  connection header the handler set (`keep-alive`, or any value but `close`) goes out from
  Node as set and Node keeps the connection; hyper sends `Connection: close` in its place
  and closes.
- **An `http.request` body Node chunks can go out with a length.** A POST's `end('text')`
  after `setHeader('Trailer', ...)` or `removeHeader('content-length')`, and a `write()`
  followed by `end()` in the same tick, are chunked by Node; oam's client, which has the
  whole body by then, sends it with a `content-length`. The head's bytes are Node's either
  way (one byte per code point, case 271). A GET's `Trailer` header makes Node's `end()`
  throw `ERR_HTTP_TRAILER_INVALID`; oam's client sends the request.
- **Trailer names go out in title case.** `addTrailers()`'s fields follow the last chunk of a
  chunked body as Node sends them -- all of them, a repeated one once per value, whether or
  not a `Trailer` header names them and whatever the request's `TE` says, and none on a body
  framed otherwise (case 268; oam sent none up to 0.17.1, as hyper sends only declared
  trailers to a `TE: trailers` request, `vendor/hyper-1.10.1/OAM-PATCH.md` item 12) -- but
  hyper writes each name in the title case a node:http connection uses for names it has no
  spelling for (`x-t` goes out as `X-T`, `Content-MD5` as `Content-Md5`), where Node writes
  it as given. The trailers reach hyper's encoder as a body's trailers frame, a `HeaderMap`,
  which keeps no spelling, and the head's `HeaderCaseMap` goes out before the trailers are
  known; carrying the spellings needs a path of their own from the body to the encoder,
  which oam does not have yet. Lowercase would match only the names given in lowercase, as
  title case matches only those given in title case.
- **A `content-disposition` value is not re-encoded.** When the response's length is known,
  Node v22.22.2 converts the value with `Buffer.from(value, 'latin1')` and turns it back into
  a string as UTF-8, so a non-ASCII value is corrupted: `café` goes out as `caf` plus the
  UTF-8 of U+FFFD after `res.end('text')`, and as `caf\xfd` after `res.end(buffer)`, and
  `writeHead()` refuses it (`ERR_INVALID_CHAR`) when a `content-length` comes before it. oam
  writes it as any other header value (`caf\xc3\xa9`, `caf\xe9`).
- **A refused head's `content-length` is not reused.** When `writeHead()` throws (a
  `Trailer` header beside a `content-length`), Node keeps the length it read and sends it
  with the next head that does not name one, whatever the body's length; oam sends the
  body's length (hyper's), which is what the body is.
- **The fields Node adds come in hyper's order.** Node writes the handler's fields, then
  `Date`, `Connection`, and `Content-Length` or `Transfer-Encoding`; hyper writes the
  handler's fields (each name's values together, where Node keeps a list's order across
  names), then `Connection`, the framing field and `Date` last. The names themselves are
  Node's: each as the handler spelled it (`getRawHeaderNames()` answers them), and the added
  ones as `Date`, `Content-Length`, `Transfer-Encoding`, `Connection` (case 270,
  `vendor/hyper-1.10.1/OAM-PATCH.md` item 14). Up to 0.17.1 every name went out lowercase.

### 41. The HTTP server's timeouts and connection count: what still differs

`http` and `https` servers hold every connection to Node's timeouts, with Node's options,
defaults and validation: `headersTimeout` and `requestTimeout` (checked every
`connectionsCheckingInterval`; a request that is not in is answered
`408 Request Timeout` and its connection closed), `keepAliveTimeout` plus
`keepAliveTimeoutBuffer`, `server.timeout` / `server.setTimeout`, `req.setTimeout`,
`res.setTimeout` and `req.socket.setTimeout` (a `'timeout'` event on the request, the
response and the server, and the connection destroyed when none of them listens), and
https's `handshakeTimeout`. Like Node's, a server takes connections for as long as the OS
gives them, unless `server.maxConnections` is set: then a connection that arrives while that
many are open is closed at once and the server emits `'drop'`. What differs:

- There is no `'clientError'` event for a request timeout, so it is always answered with
  the `408`; Node hands it to a `'clientError'` listener when there is one. (A TLS
  handshake that times out on an `https` server is `'tlsClientError'` and `'clientError'`
  `ERR_TLS_HANDSHAKE_TIMEOUT`, as in Node.)
- The socket a `'timeout'` event carries is the connection's, the same object
  `'connection'` (and on an `https` server `'secureConnection'`) handed out, as Node's is.
  It is not a real `net.Socket` (entry 39): it has the addresses, `setTimeout`, `destroy`
  and `end` (which closes the connection once what is being written is out; there is no
  half-close), and answers `instanceof net.Socket` -- and on an `https` server `instanceof
  tls.TLSSocket` -- by brand.
- Responses carry no `Keep-Alive: timeout=N` header, and an HTTP/1.1 response no
  `Connection: keep-alive` (an HTTP/1.0 one does, as Node's, entry 46), so a client cannot
  learn the keep-alive timeout from them.
- When a request timeout closes a connection while the handler is reading the body, the
  request's `'error'` can come before the response's `'close'` (Node emits `'aborted'`,
  then the response's `'close'`, then `'error'`).
- The server properties the timeouts read (`timeout`, `keepAliveTimeout`,
  `keepAliveTimeoutBuffer`, `headersTimeout`, `requestTimeout`) are accessor properties,
  so an assignment reaches the native server at once; in Node they are data properties.
  `maxConnections` is an accessor on the server's prototype (Node: a plain property,
  absent until set).
- A socket handed to an `'upgrade'` listener no longer counts toward `maxConnections`;
  Node counts it until it closes.
- A request pipelined behind a response still in flight is held to `headersTimeout` /
  `requestTimeout` from the moment that response ends, when its head is first parsed; Node
  parses the head as it arrives and counts from its first byte. A complete pipelined
  request is not timed out behind a long response; one whose head is still incomplete
  under a long response is not checked by oam until that response is over (not measured
  against Node).
- `http2.createServer` applies none of these to its HTTP/2 connections, as Node's
  `Http2Server`. The HTTP/1 connections it also takes are held to the `http` server's
  default timeouts, which cannot be changed there, and it has no `maxConnections`. Its
  `close()` treats them as `oam.serve`'s does (next bullet).
- `oam.serve` uses Node's defaults (60 s, 300 s, 5 s + 1 s, checked every 30 s), with no
  way to change them. Its `close()` finishes the requests in flight and closes every
  other connection, one that connected and never sent a request included: a client pool
  opens such a connection (`fetch`'s spare, raced against a pooled connection that won),
  and since `close()` stops the check that would have timed it out, as Node's does, and
  `oam.serve` has no `closeAllConnections()`, it would hold `close()` -- and the process --
  for ever. Node 26's `http` server closes such a connection too (its `close()` runs
  `closeIdleConnections()` first; Node 22's kept it until the client went), and so does
  oam's.
- **A request body is capped at 100 MB.** An `http`, `https` or `http2` server's request
  stream errors with `request body too large` once more than 100 MB of one request's body
  has been read, so a handler that streams a larger upload to disk fails part way. The cap
  is fixed (`MAX_REQUEST_BODY`); `OAM_MAX_BODY_BYTES` sets only the budget shared by all
  requests in flight (`docs/cli-reference.md`). `oam.serve`, which buffers the body,
  answers `413` past the same cap. Node's servers set no body size limit of their own.
- **A response whose reader stops is cut off after 60 s.** When a streamed response chunk
  is not taken within 60 seconds (`STREAM_PUSH_TIMEOUT`) -- the client stopped reading,
  or the connection is half-open -- the response is dropped unfinished: an HTTP/1 client
  that reads on finds the connection closed under an incomplete response, not a
  terminating chunk. Node has no such fixed cutoff:
  a stalled reader holds back the writes (`write()` returns `false`) until one of the
  timeouts above, or the client, ends the connection.

_(probed)_ Node v22.22.2 and oam, raw TCP and TLS clients against servers with short
timeouts; conformance case 135. The last two bullets are read from source
(`crates/oam_core/src/http_server.rs`), not probed.

### 42. TLS servers, `https` servers and `http2.createSecureServer`: what still differs

`tls.createServer` builds its secure context at `createServer()` (Node's errors for a key
it cannot read or that is not its certificate's), handshakes each connection on its own
within `handshakeTimeout`, negotiates `ALPNProtocols` in the server's order, and honours
`requestCert` / `rejectUnauthorized` / `ca` with Node's verdicts (`authorized`,
`authorizationError`, a refused client dropped before `'secureConnection'`). `key` may be
encrypted (PKCS#8 under PBES2 or PKCS#12's triple-DES PBEs, AES or triple-DES legacy PEM) and
`pfx` a PKCS#12 bundle (PBES2 or triple-DES bags). `http2.createSecureServer`
is a `tls.Server` offering `h2`: HTTP/2 sessions with `'session'`, `'stream'` and the
compatibility API, `allowHTTP1`, `'unknownProtocol'` and Node's `403`. `https.createServer`
is a `tls.Server` too (`ALPNProtocols` `['http/1.1']` by default), and each of its
connections runs the same handshake with its options before it is served as HTTP/1.1:
the connection reaches `'secureConnection'` before anything on it is parsed as HTTP,
`req.socket` is that same socket and reports the handshake, and a failed handshake is
`'tlsClientError'` and `'clientError'`. What differs:

- **Camellia- and ARIA-protected keys are refused.** A legacy PEM key with `DEK-Info:
  CAMELLIA-128-CBC` (`openssl rsa -camellia128`) or a PKCS#8 key under PBES2 with Camellia or
  ARIA throws `ERR_OSSL_UNSUPPORTED` at `createServer()`; Node opens them (OpenSSL 3's
  default provider has both ciphers). AES and triple DES are read as Node reads them, and the
  ciphers Node 22 itself refuses (single DES, RC2, RC4, Blowfish, CAST5, IDEA, SEED) are
  refused with Node's errors.
- **`SNICallback` and `ALPNCallback` are validated but not called.** The server's own key
  and certificate serve every name, and with `ALPNCallback` no protocol is negotiated.
- **An `ALPNProtocols` list of nothing but empty names offers no protocol.** _(source)_ An
  empty name is passed over and the names after it are kept, as Node does (`['', 'h2']`
  negotiates `h2`). A list with no other name (`['']`, or the wire bytes `00`) leaves oam's
  server with no protocols, and the handshake goes on without one (`alpnProtocol ===
  false`); Node's server refuses every client that offers ALPN with
  `no_application_protocol`.
- **An `https` server refuses an `ALPNProtocols` it cannot convert at the assignment.**
  _(source)_ Assigning `server.ALPNProtocols` a list with a name over 255 bytes throws
  `ERR_OUT_OF_RANGE` from the assignment itself (the server's accessor property, below), and
  the property keeps the value it had. Node stores the assignment and throws the same error,
  uncaught, when the next connection arrives. A `tls.createServer()` server behaves as
  Node's: it stores the value, throws on the next connection, and closes that connection.
- **A context's `ciphers`, `ecdhCurve`, `sigalgs`, `dhparam`, `crl`, `sessionIdContext`,
  `ticketKeys`, `sessionTimeout`, `privateKeyIdentifier` / `privateKeyEngine` and
  `clientCertEngine` are ignored** (and not validated): rustls has no knobs for them. `key`,
  `cert`, `ca`, `pfx`, `passphrase`, `honorCipherOrder` and the version range are read as
  Node reads them, at
  `createSecureContext()` / `createServer()` / `connect()`.
- **`createServer()`'s errors carry no `opensslErrorStack`**, and a `pfx` that cannot be
  parsed is `not enough data` whatever is wrong with it (OpenSSL names the fault).
- **A handshake that times out closes the connection.** Node emits `'tlsClientError'`
  `ERR_TLS_HANDSHAKE_TIMEOUT` and leaves the socket open when a `'tlsClientError'` listener
  exists; oam emits the same event and closes it.
- **A `tls.Server`'s `'connection'` runs before its handshake**, with the plain socket, as
  in Node: a listener that destroys it refuses the client before any TLS work is done for
  it. What differs is the socket afterwards -- the connection becomes the `TLSSocket`'s,
  and the plain object is a handle on it: `destroy()` and `end()` reach the connection and
  its `'close'` is the `TLSSocket`'s, but it is not read from or written to, so bytes
  written on it go nowhere. `http2.createSecureServer` is a `tls.Server` and behaves the
  same. `'tlsClientError'` messages are rustls's; the codes are Node's.
- **An `https` server's connections are served natively**, so the socket it hands to
  `'connection'`, to `'secureConnection'`, to its requests and to its `'tlsClientError'` /
  `'clientError'` is not built from the `net.Socket` / `TLSSocket` classes and has none of
  the stream methods; it carries the handshake and answers `instanceof tls.TLSSocket` by
  brand (entries 34 and 39). The events themselves are Node's: `'connection'` fires once
  per connection before the handshake, `'secureConnection'` once it is done and before
  anything on the connection is parsed as HTTP, with `authorized`, `authorizationError`,
  `getPeerCertificate()`, `getProtocol()`, `getCipher()`, `alpnProtocol`, `servername` and
  the connection's addresses already filled in, and a listener on either that destroys the
  socket stops the request reaching the handler -- so the mutual-TLS pattern Node documents
  (`requestCert: true` with `rejectUnauthorized: false`, the application deciding in the
  listener) holds here. The server has no `ref()` / `unref()` (nor does an `http` server
  here). `requestCert`, `rejectUnauthorized` and `ALPNProtocols` are read for each new
  connection as in Node, through accessor properties on the server (Node: data
  properties).
- **A server answers `instanceof net.Server` by brand.** Node's `http.Server` and
  `tls.Server` extend `net.Server` (and `https.Server` extends `tls.Server`); oam builds
  each on its own native server, so the answer comes from the same brand `net.Socket` uses
  (entry 34) rather than from the prototype chain -- `Object.getPrototypeOf` does not walk
  through `net.Server`, and none of `net.Server`'s own methods arrives that way.
  `getConnections()` is implemented on each of them, reporting the connections the server
  is holding and answering on a later tick as Node's does. A `net` or `tls` socket leaves
  the count in its own teardown, as Node's `Socket._destroy` takes it out -- not through a
  `'close'` listener, which user code can remove -- and a connection an upgrade or CONNECT
  takes over is counted until its socket closes, as Node counts a websocket.
  `http2.createSecureServer` is a `tls.Server` and has both; `http2.createServer`'s h2c
  server has neither.
- **An `https` server emits no `'clientError'` for a request head.** A request head it
  refuses is answered `400` natively, where Node hands the error to a `'clientError'`
  listener with the connection's socket. It raises `'clientError'` for a request body the
  connection failed on (entry 39), as an `http` server does, and passes one on from
  `'tlsClientError'` when a handshake fails; that one carries a fresh socket object rather
  than the connection's.
- **A connection a `'connection'` listener destroys raises no `'tlsClientError'`.** On a
  `tls`, `https` or `http2` secure server Node reports it as a `'tlsClientError'`
  (`ECONNRESET`, `socket hang up`) and, on `https` and `http2`, a `'clientError'`; oam emits
  neither. The client is refused the same way on both.
- **`server.close()` ends a busy connection after its response.** The server stops
  listening before `close()` returns, closes the idle keep-alive connections and lets the
  rest finish, as Node's does: `'close'` and the `close(cb)` callback come after the last
  connection has gone, `getConnections()` counts the ones still draining, and a
  connection accepted before `close()` whose handshake is still running is served, its
  handshake included, while one with no request open yet is closed with the idle ones --
  even when its own `'connection'` listener calls `close()` -- as Node 26's
  `closeIdleConnections()` does (case 175). A
  connection with a request in flight when `close()` runs is answered with
  `Connection: close` and ends after that response, where Node answers `keep-alive` and
  holds the connection until its keep-alive timeout or `closeIdleConnections()`; and
  requests pipelined behind that one on the same connection are not read, where Node
  answers them. This is the same on an `http` server.
- **HTTP/2 sessions have no push, 1xx or settings.** `stream.pushAllowed` is
  `false` and `pushStream()` throws `ERR_HTTP2_PUSH_DISABLED`; `additionalHeaders()` sends
  nothing and `writeContinue()` / `writeEarlyHints()` / `writeInformation()` return `false`
  (the last after Node 26's checks of its arguments); `respondWithFD()` / `respondWithFile()`,
  `session.ping()`, `settings()`, `goaway()`, `altsvc()` and `origin()` are absent, and
  `localSettings` / `remoteSettings` are `undefined`. `server.updateSettings()` is stored
  and not applied (the session runs hyper's defaults). `session.ref()` / `unref()` do
  nothing. `'sessionError'`, `'frameError'` and `'goaway'` are not emitted on the server.
- **Trailers are Node's, both ways, on this server and on `http2.createServer`'s.**
  `respond(headers, { waitForTrailers: true })`, `'wantTrailers'`, `sendTrailers()` (Node's
  checks and errors) and `sentTrailers`, the compatibility API's `setTrailer()` /
  `addTrailers()`, a request's trailer section as the stream's `'trailers'` and as
  `req.trailers` / `req.rawTrailers` (conformance cases 304 and 305). A section's values
  reach the peer as Node's do (case 344): one byte per UTF-16 unit, a field the receiving
  nghttp2 would drop left out, and an empty section for one with a NUL byte. A trailer
  section is `'trailers'` whether or not the body ahead of it is read, up to a window of
  unread body (case 345), and a stream that has responded stays open for a request body
  and trailers still coming unless JS never asked for the body (case 346). What differs: no
  received field is ever listed in `[http2.sensitiveHeaders]` -- of a stream's headers or
  of its trailers. nghttp2 sends a `cookie` field shorter than 20 bytes as never-indexed and
  Node lists the fields it receives that way; oam reports no received field as
  sensitive, so the list is always `[]`. And the window is always the default 65535 bytes,
  as oam does not see the SETTINGS either side sends: a peer that sets a different
  `initialWindowSize` moves where Node stops taking in an unread body, and oam's stays put.
- **A stream JS never read closes after its `'finish'`.** When a request has all arrived by
  the time the response ends and nothing asked for its body, Node's stream closes as both
  sides end, dumping the body -- `'end'`, `'finish'`, `'close'`; oam closes it once the
  response is out, so `'end'` (the body dumped) comes after `'finish'`. Both end with
  `'close'`, `rstCode` 0.
- **A response stream that ends without trailers emits `'finish'`.** Node's
  `stream.end(data)` (or a write and then `end()`) on a stream responded to without
  `waitForTrailers` sends END_STREAM on the last DATA frame, and the stream closes before
  its `'finish'` comes -- it never does; oam's emits `'finish'`, then `'close'`. Node's
  stream also ends its response there even when a later write errors the stream
  (`ERR_STREAM_WRITE_AFTER_END`, as when a `'stream'` listener and a `'request'` listener
  both answer); oam's response is then never ended, and the client's stream waits.
- **The cleartext server's streams have no session.** `http2.createServer`'s requests
  come from oam's own HTTP/2 listener, not a socket per session: there is no `'session'`
  event, `stream.session` is `undefined`, and a stream's `id` is the server's request
  number, not the connection's stream id. Its streams are otherwise the secure server's.
- **Wire details.** Stream ids are numbered in arrival order (1, 3, 5, ...); a stream's
  `rawHeaders` lists the pseudo-headers as `:method`, `:authority`, `:scheme`, `:path`,
  not in the order the client sent them; `stream.close(code)` after `respond()` ends the
  stream instead of resetting it with `code`; a graceful `session.close()` may send two
  GOAWAY frames (RFC 9113 6.8's two-step shutdown) where Node sends one; a `te` response
  header is not sent.
- **`allowHTTP1` serves `http.IncomingMessage` / `http.ServerResponse`** whatever
  `Http1IncomingMessage` / `Http1ServerResponse` name, with the TLS socket as
  `req.socket`, and the HTTP/1 connection is held to the server's `headersTimeout` /
  `requestTimeout` as they are when it connects. `server.close()` closes the idle HTTP/1
  connections before it stops the listener, and `closeIdleConnections()` closes them on
  demand, as Node's do (`conformance/cases/351-http2-secure-server-close-idle-http1.mjs`).
  Up to 0.17.1 `close()` left them open and there was no `closeIdleConnections()`, so a
  keep-alive client -- `fetch` among them, which reached such a server over HTTP/1.1 from
  #176 to the move to Node v26 -- held `close()` until it let go. `close()` also closes the
  server's open HTTP/2 sessions (a GOAWAY each, then the connection once its streams are
  done), as Node's closeAllSessions does; until the move to Node v26 it did not, and once
  `fetch` reached such a server over h2 (undici 8) its pooled session held `close()`, and
  the process, open (e2e
  `http2_secure_server_close_closes_a_fetch_pools_idle_h2_session`). The client's session
  `'close'` can come after the server's close callback, where Node's comes before.
- **Keys rustls cannot sign with** -- DSA among them -- are refused at `createServer()`
  with `ERR_OSSL_UNSUPPORTED`.

_(probed)_ Node v22.22.2 and oam as servers for the same real Node clients (tls, https,
http2, raw TCP): conformance cases 141-144, 154, 155 and 168.

### 43. `http.request` over an agent's socket: what differs

Node's `ClientRequest` always goes over a socket its agent hands it. oam sends a request that
way -- over the socket the agent's `createConnection` (or `options.createConnection`)
returns, the HTTP/1.1 exchange run by hyper over the bytes JS moves between that socket and
the parser -- whenever the request carries connection-level policy Node applies on a real
socket: an agent whose `addRequest`, `createSocket` or `createConnection` is not the stock
one (a subclass that overrides it, or a patched instance or prototype), an
`options.createConnection`, a `lookup` in the request's or the agent's options, a replaced
`dns.lookup`, a wrapped `net.createConnection` / `net.Socket.prototype.connect` (http) or
`tls.connect` / `tls.TLSSocket.prototype.connect` (https), https with a TLS option oam's own
client does not apply (`rejectUnauthorized: false`, `ca`, `cert` / `key` / `pfx`,
`servername`, `checkServerIdentity`, `minVersion` / `maxVersion` / `secureProtocol`), a
`socketPath`, a `localAddress` or `localPort` (bound as `net.connect` binds them), a host the URL parser would rewrite (entry 38), a destination oam's client
would send through the environment proxy where Node would not (entry 38), an
upgrade, a CONNECT, a request target that is not in origin form (a `path` in absolute
form for a forward proxy, `*`, an authority; also one an agent sets after the constructor,
as http-proxy-agent does), or `'lookup'` / `'connect'` / `'secureConnect'` listeners on
`req.socket` when the
request is dispatched -- at once when nothing listens for `'socket'`, else one turn of the
loop after it (an immediate, no timer wait), so a listener added after an `await` in an
async `'socket'` handler counts -- or when the agent's pool already holds a
socket for the request (a stock agent's included). Guard packages that vet the destination in any of those places (request-filtering-agent,
ssrf-req-filter, a `'connect'` listener checking `remoteAddress`) therefore run, and what
they refuse never reaches the wire, matching Node
(`conformance/cases/121-http-request-lookup-and-agents.mjs`). Every other request stays on
oam's own client (entry 38). Up to 0.16.2 every request went there, and agents, `lookup` and
`createConnection` were ignored. What differs on this path:

- **The pool is Node's.** `http.Agent` is lib/_http_agent.js ported: `keepAlive`,
  `maxSockets` (requests queue in `agent.requests`), `maxFreeSockets`, `maxTotalSockets`,
  `scheduling`, the `'free'` event, `freeSockets` keyed by `getName()`, the response's
  `Keep-Alive: timeout=` hint, `reusedSocket`, `keepSocketAlive` / `reuseSocket` called
  where Node calls them (agentkeepalive overrides both), and the request's `Connection`
  header by Node's rules; `conformance/cases/124-http-agent-keepalive-pool.mjs` pins it.
  What differs: a socket that is not reused because its response said `close` (or was
  destroyed) leaves `agent.sockets` at once, where Node's leaves it in a later loop
  phase, when its `'close'` arrives (see Sockets below). Not ported: the `proxyEnv` option
  (under `NODE_USE_ENV_PROXY=1` the global agents' requests take oam's client and its
  environment proxy, entry 38) and the `'keylog'` relay.
- **The wire.** Header names go out lowercased (hyper keeps no original case), and
  `rawHeaders` of the response are lowercased too. A request target byte that hyper's URI
  type refuses (`"`, `<`, `>`, `\`, `^`, `` ` ``, and any byte above 0x7F) is
  percent-encoded where Node writes it raw, and so is a `#`, which that type would drop
  with everything after it (`/p#frag` goes out as `/p%23frag`; Node sends it as written).
  The target is `path` as written, in whichever
  form it takes -- origin, absolute (a forward proxy's), authority (a CONNECT's) or `*` --
  as in Node (`conformance/cases/156-http-request-target-forms.mjs`), except three spellings
  hyper's URI type cannot hold: an absolute form with no path gains the `/` (`http://h`
  goes out as `http://h/`), a target that is neither an authority nor a path
  (`abc?d=1`) goes out as `/abc?d=1`, and a bare query (`?q`) goes out as `/?q`; Node
  sends all three as written, and its own servers answer the second `400`. A `path` an agent assigns after the constructor checked it
  (http-proxy-agent rewrites it) is written as it is then, as in Node; one with a byte the
  constructor refuses -- a space, a CR or an LF -- is refused by the assignment itself
  (`ERR_UNESCAPED_CHARACTERS`, from Node 26's `ClientRequest#path` setter), as in Node 26.
  A body written in the same tick as `end()` is
  sent with `content-length`, where Node sends `write()`s before `end()` chunked. No
  `accept`, `user-agent` or `accept-encoding` is added, redirects are not followed and
  bodies are not decoded, as in Node -- and as on oam's own transport (entry 38, case 192).
- **Errors.** A response that cannot be parsed fails with a coded `Parse Error: ...`
  (`HPE_*`) whose code is the closest llhttp has for what hyper reports; a malformed chunk
  size is `HPE_INVALID_CHUNK_SIZE`, emitted on the request before the response is aborted,
  as in Node -- over an agent's socket and, since 0.17.2, over oam's own transport (an
  option-less `http.get`; up to 0.17.1 that response was aborted with no request error;
  `conformance/cases/273-fetch-server-close-and-reset.mjs`) -- but without Node's
  `bytesParsed` / `rawPacket`. A response head is held to the request's
  `maxHeaderSize` (or 16 KiB), counted as Node's parser counts it -- reason phrase, header
  names and values, refused at a count at or over the limit -- and fails with Node's
  `Parse Error: Header overflow` (`HPE_HEADER_OVERFLOW`, `reason` `Header overflow`), but
  without its `bytesParsed` / `rawPacket` (`conformance/cases/123-http-request-max-header-size.mjs`).
  A `101` head is measured as it arrives, CRLFs included, so it trips a few bytes before
  Node's count would. `insecureHTTPParser` is validated as in Node but relaxes nothing
  (it does not lift the limit in Node either). An upgrade's and a CONNECT's heads are
  written by hand, so a header value carrying CR or LF fails that request with Node's
  `ERR_INVALID_CHAR` (Node throws it earlier, from `setHeader()`). Their answers are read
  by hand too, the way llhttp reads them: byte by byte as they arrive, a head Node refuses
  refused with Node's code and reason -- a bad first line before its CRLF arrives
  (`conformance/cases/158-http-client-hand-read-answer-heads.mjs`). What differs there:
  an answer to an upgrade request that is not a `101` is read to the end of the
  connection, its body unframed -- a `Content-Length` does not end it and a chunked body
  arrives with its chunk framing -- where Node reads it as any response (and fails on
  bytes after a `Content-Length` body with `HPE_INVALID_CONSTANT`).
- **Trust.** An https request here verifies with `tls.connect`'s store -- Mozilla's roots
  plus `NODE_EXTRA_CA_CERTS`, and the request's or agent's `ca` -- as Node does, not with
  the operating system's store oam's own client uses (entry 38).
- **`'finish'`.** As in Node, it follows the socket's write of the last request byte, so it
  comes after `'connect'` / `'secureConnect'`, `req.writableFinished` is `false` until
  then, and a request whose socket refused or that was destroyed before it was written
  gets none (`conformance/cases/151-http-request-finish-order.mjs`). A `write()` callback
  keeps the same company: called with `null` once the socket has written its chunk, in
  order and ahead of `'finish'`; with the socket's reason after `'close'` when the chunk
  was never written (`ERR_SOCKET_CLOSED_BEFORE_CONNECTION` on a refused connection); and
  not at all for a request destroyed before it had a socket. `end()`'s callback rides
  behind the last write, as Node 26's does: `null` just ahead of `'finish'`, or that
  write's error for a request never written (cases 124, 151, 193). A request destroyed
  from its socket's own `'connect'` / `'secureConnect'` listener has its queued writes and
  `end()`'s callback failed and gets no `'finish'`, as Node 26's does (Node 22 still
  emitted it). Up to 0.17.1 a callback ran as soon as the request had taken the chunk,
  and that request got no `'finish'`. What differs:
  the request reaches its socket a turn or two of the loop after `'connect'` (it goes
  through hyper), where Node writes it inside the event, so a request destroyed in that
  gap -- on the first immediate after `'connect'`, or a tick after `'socket'` on a reused
  keep-alive socket -- has its callbacks failed (`ERR_STREAM_DESTROYED`, after `'close'`)
  and no `'finish'`, where Node had already written it; a write failed by a destroy
  inside `'secureConnect'` reports the platform's write error, what Node's TLS stream
  returns there: `EPIPE` on Windows (v26.13.1), `EBADF` on POSIX (linux v22.23.2 and
  v26.13.1, darwin v26.13.1); `end()`'s callback is not
  called for a request whose connected socket failed under its upload, where Node 26 has
  by then written it and called the callback with `null` (a peer that resets a paused
  16 MiB upload, measured on Windows: Node's socket takes it all first); and `write()`
  returns `true` whatever the socket has buffered, so a large upload emits no
  `'drain'`.
- **Sockets.** A `'connect'` listener on a TLS socket runs after the handshake, since oam's
  native connect does both (entry 34); a listener that destroys the socket there still
  stops the request before it is written. `net.Socket.destroy()` emits nothing inside the
  call, as in Node: `'error'` on the next tick, then `'close'` -- after the immediates
  already queued and before any timer for a socket that was connected or connecting, on
  the next tick for one that never was (`conformance/cases/223-net-socket-destroy-defers-events.mjs`;
  up to 0.17.1 both were emitted from inside `destroy()`). It closes the connection at
  once, as Node's does, a read under way and a write the peer is not draining included
  (`conformance/cases/289-net-destroy-closes-at-once.mjs`; up to 0.17.1 those kept the
  descriptor open until the peer answered the FIN, so destroying a socket whose peer never
  read -- one paused -- kept the process alive for good). What is left: Node emits that
  `'close'` from the handle's close callback, which also runs after an immediate queued
  AFTER `destroy()` in the same turn; oam's loop has no close phase, so there `'close'`
  comes first. A `write()` is handed to the socket inside the call, as Node's is, and
  `end()` asks for the FIN in the same turn (it is queued behind the writes natively, as
  libuv queues a shutdown; up to 0.17.1 it waited for the last write to complete first,
  so the FIN left one round trip late), so a write the socket takes is delivered even
  when `destroy()` follows on the next line. A write the socket took whole inside the call
  reports `null` to its callback, and the callbacks of an `end()` still waiting get
  `ERR_STREAM_DESTROYED`, before that `'close'`, as in Node
  (`conformance/cases/225-net-write-then-end-order.mjs`). An `end()` or `write()` made
  after `destroy()` is refused as Node refuses it: the callback gets
  `ERR_STREAM_DESTROYED` ("Cannot call end after a stream was destroyed", or "... write
  ..." for `write()` and `end(data)`) on the next tick, never `destroy()`'s own error, and
  the stream does not end; after a `destroy()` with no error, `end(callback)` ends the
  stream and, as in Node, calls back only once a write still outstanding settles -- with
  that write's `ERR_SOCKET_CLOSED_BEFORE_CONNECTION` for one held behind the connect,
  `ERR_STREAM_DESTROYED` otherwise -- and never when none is (a write with no callback
  that the socket took whole inside the call does not count, as in Node)
  (`conformance/cases/248-net-end-write-after-destroy.mjs`; up to 0.17.1 those `end()`
  callbacks got the destroy error, or `ERR_SOCKET_CLOSED`). A `write()` or `end(data)` on a
  socket with no connection and none on the way (`new net.Socket()`, never connected) fails
  as Node's does: `ERR_SOCKET_CLOSED` "Socket is closed" is the stream's error at once, the
  callback gets it on the next tick, then the socket is destroyed with it, and the stream
  does not end (`conformance/cases/286-net-write-without-handle.mjs`; up to 0.17.1 the
  write reached the natives and failed with "tcp: write handle 0 is gone", and `end(data)`
  ended the stream). Node's stream getters `writableEnded`, `writableFinished`, `closed`
  (true from `destroy()` on), `errored`, `readableEnded` and `writableNeedDrain` read as
  Node's (case 248; up to 0.17.1 a `net.Socket` had none of them). Still absent: the rest of
  the Readable surface (`isPaused()`, `readableLength`, `readableFlowing`,
  `readableHighWaterMark`, the iterator helpers such as `map()` and `toArray()`, `wrap()`)
  and `writableCorked`, `writableBuffer`, `setDefaultEncoding()`, `destroySoon()`. An
  `end()` made before `destroy()` on a socket that has not connected
  calls back as Node's does: with `null` and a `'finish'` on the next tick on one with no
  connection on the way (there is nothing to shut down); with the stream's error, or
  `ERR_STREAM_DESTROYED`, on the next tick on one still connecting; and, behind a write
  held for the connect, once that write has failed. That write fails as Node's: from a
  `'close'` listener the `write()` added (after the `'close'` listeners added before it),
  with `ERR_SOCKET_CLOSED_BEFORE_CONNECTION`, the writes behind it and those `end()`
  callbacks then getting the stream's error. A `tls.TLSSocket` over a `net.Socket` with no
  connection is `connecting` until that socket connects, as Node's
  (`conformance/cases/287-net-end-then-destroy-before-connect.mjs`; up to 0.17.1 all of
  these ran before `'error'` and `'close'`, `end()`'s first, with
  `ERR_SOCKET_CLOSED_BEFORE_CONNECTION`). A write the socket takes whole inside the call is
  no longer counted when `write()` returns, as Node's: `writableLength` and `bufferSize` read
  `0` and `write()` returns `true` (case 225; up to 0.17.1 oam counted the bytes until the
  callback, so `write()` could return `false` for a write already on the wire). What is
  left there: a write the socket could not take at once, still queued when `destroy()`
  closes the handle, calls back with `ERR_SOCKET_CLOSED` after `'close'`, where Node's is
  cancelled -- `write ECANCELED` (`errno`, `code`, `syscall`) before `'close'` (measured on
  Windows); and the callback of a write made before the connect runs after the `'connect'`
  listeners rather than among them. After
  the request ends
  Node clears a closed socket's `localAddress` / `localPort`; oam keeps them on a
  `net.Socket`.
- **Proxy agents.** The agents that send an http request to a forward proxy in absolute
  form -- http-proxy-agent 7 to 9 (and proxy-agent over it), global-agent, axios's `proxy`
  option -- reach the proxy with the target as Node sends it, and read back what they
  need of the request as Node's `ClientRequest` has it: `getHeader('host')` from the
  constructor on, `_implicitHeader()`, `_header`, `outputData`. The agents built on
  `http.request({ method: 'CONNECT' })` -- tunnel (under @actions/http-client 2), hpagent
  -- get their tunnel: the answer to a CONNECT is emitted as `'connect'` whatever its
  status, with the socket and the bytes behind the head, the request emits no
  `'response'`, and with no `'connect'` listener the socket is destroyed
  (`conformance/cases/157-http-client-connect-event.mjs`). The socket a `'connect'` or
  `'upgrade'` listener receives is unflowing, as Node's, so bytes the peer sends before
  the new owner reads wait for it (its `readableFlowing` reads `undefined`, not `null`).
  https-proxy-agent (5, 7 and 9) tunnels to an https target over
  `tls.connect({ socket })` (entry 34), a refusing proxy's answer included, as in Node. Up
  to 0.16.2 they were ignored and the request went direct. agent-base, under all of them,
  decides "is this https?" by looking for Node's own `node:https:` frame on the stack; oam's
  `https.request` and `https.get` run in frames named `node:https` for it, so a stack
  trace through them shows that name where it used to show `oam:node_compat.js`.
- **Pipes.** An http request's `socketPath` goes over `net.connect({ path })` to that Unix
  domain socket or Windows named pipe, as in Node, and never to `host:port` (entry 50). An
  https request's `socketPath`, like `tls.connect({ path })`, still fails with
  `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`: oam's TLS client does not dial a pipe (the server
  side does since #282 -- entry 50; the workaround is `createConnection` over
  `tls.connect({ socket: net.connect({ path }) })`). Up to 0.16.2 they all
  connected to `host:port` instead (http.request sent the whole request there); up to
  0.17.1 the http ones failed with `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` too.
- **`--permission`.** The request is a `net.connect` / `tls.connect`, and its grant is
  checked as theirs is: `host:port`, and each address a `lookup` hook answers as `addr:port`
  (entry 4).

_(probed)_ Node v22.22.2 vs oam on Windows: the probes behind cases 120-122, and
request-filtering-agent 3.2.1 / 2.0.1 / 1.1.2 and ssrf-req-filter 1.1.1 against node-hosted
dual-stack servers, line for line identical except where a pooled socket is reused. The
proxy agents: tunnel 0.0.6 (http and https targets, through http and https proxies, with
and without proxy auth), hpagent 1.2.0, http-proxy-agent 7.0.2 and 9.1.0,
https-proxy-agent 7.0.6 and 9.1.0, proxy-agent 8.0.2, global-agent 4.1.3, axios 1.x's
`proxy` option and @actions/http-client 2.2.3, against a node-hosted proxy, line for line
identical.

### 44. `http2.connect`: what differs

As in Node, an `http2.connect` session runs over one socket: the one
`options.createConnection(authority, options)` returns, else `net.connect({ port, host,
...options })` for `http:` and `tls.connect(port, host, options)` offering `h2` by ALPN (and
`http/1.1` with `allowHTTP1`) for `https:`. Every stream of the session travels over it:
hyper's HTTP/2 client runs over the bytes JS moves between that socket and a pipe
(`crates/oam_core/src/http_client/h2_session.rs`). So `lookup`, a replaced `dns.lookup`,
`family`, `ca`, `servername`, `checkServerIdentity`, `rejectUnauthorized`, the socket's
`'lookup'` / `'connect'` listeners and `--permission`'s net grant apply exactly as they do
to that socket; a refusal fails the session with its own error and cancels the pending
streams with `ERR_HTTP2_STREAM_CANCEL` naming it; `session.socket` is Node's proxy of the
real socket (its addresses; the calls that would read or write it throw
`ERR_HTTP2_NO_SOCKET_MANIPULATION`). `conformance/cases/140-http2-connect-lookup-and-create-connection.mjs`
pins this against Node. Up to 0.16.2 the options were ignored and every stream went out on
oam's shared client. What differs:

- **The session API is partial.** `request()`, `close()`, `destroy()`, `ref()` / `unref()`,
  `socket`, `alpnProtocol`, `encrypted`, `originSet`, `connecting`, `closed`, `destroyed`
  and `type` behave as Node's. `ping()` is Node's too: a PING frame goes out with the
  caller's eight bytes and the callback comes at the peer's ACK with `(null, duration,
  payload)`, the argument checks, `maxOutstandingPings` and the `ERR_HTTP2_PING_CANCEL`
  cases are Node's, and pings are answered in the order sent
  (`conformance/cases/645-http2-client-ping.mjs`). Up to 0.19.5 it sent nothing and answered
  at once. Three details differ: a ping given no payload carries eight random bytes, where
  Node's carries its clock reading; a PING ACK that comes with no ping waiting is ignored,
  where Node's session fails with `ERR_HTTP2_ERROR` ("Protocol error"); and the session's `'ping'` event, which Node emits for a PING the *peer*
  sends, is never emitted (hyper answers the peer's PING itself). `setTimeout()`, on the session and
  on a stream, emits `'timeout'` after that long with no activity, where activity is what
  the JS layer sees (a request made, a response head, a body chunk read, a write handed
  over) and not every frame on the connection, which hyper reads. `settings()`, `goaway()`, `setLocalWindowSize()`, `state`,
  `localSettings`, `remoteSettings` and `pendingSettingsAck` are absent, and so are a
  stream's `sentInfoHeaders`, `state`, `bufferSize` and `endAfterHeaders`. hyper chooses the
  SETTINGS and window sizes. Trailers are Node's both ways: `waitForTrailers`,
  `'wantTrailers'`, `sendTrailers()` and `sentTrailers`, and the response's trailer section
  as `'trailers'` (headers, flags, rawHeaders) before `'end'`, read or not (cases 304, 305,
  344 and 345; their one difference, `[http2.sensitiveHeaders]`, is in entry 42). `'wantTrailers'`
  comes before `'finish'` when Node's does -- `end()` leaving exactly one write under 65535
  bytes outstanding -- and after it otherwise. Node's write is outstanding until its socket
  has taken it; oam counts it so until the loop turn after the one it was made in, which is
  when Node's socket takes a write on a local connection. On a slow link Node's can stay
  outstanding longer, and its order then follows.
- **A server's early close does not reach a request still sending.** When a server
  responds and ends without reading the request (entry 42), Node's server resets the
  stream with NO_ERROR and Node's client stream closes with it -- a `waitForTrailers`
  request never emits `'wantTrailers'`. oam's client stream is not told of that reset: it
  closes only once its own `end()` (and `'wantTrailers'`) has come. Its `rstCode` is 0
  either way.
- **A server's GOAWAY is reported as Node reports it** (#185;
  `conformance/cases/352-http2-connect-goaway.mjs`). The session's `'goaway'` carries the
  frame's code, last stream id and debug data (`undefined` when it has none), after the
  response heads that came before it; a stream above the last stream id -- one the server
  never processed -- closes with `ERR_HTTP2_STREAM_ERROR` naming `NGHTTP2_REFUSED_STREAM`
  (`rstCode` 7), so the application knows it can send it again; a stream the server
  answered reads to its end; and the session then closes (`NO_ERROR`) or is destroyed with
  `ERR_HTTP2_SESSION_ERROR` (any other code). A closed session -- by `close()` or by the
  server's GOAWAY -- sends its own GOAWAY (`NO_ERROR`, last stream id 0) at once, while its
  streams are still open, as Node's does, so a server that keeps the connection open answers
  with one more GOAWAY (reported, as Node reports it) and ends the connection once its
  streams are done (`conformance/cases/353-http2-connect-goaway-held-open.mjs`); and a GOAWAY
  that arrives after the closed session's last stream has ended is not reported, as Node's
  session is gone by then. Up to 0.17.1 a graceful GOAWAY reached the
  session as an EOF: no `'goaway'`, and every stream -- the answered one, its body unread,
  included -- closed silently with `NGHTTP2_CANCEL`; an error GOAWAY's `'goaway'` named last
  stream id 0 and an empty buffer; and the session sent its own GOAWAY only once its streams
  were done, which a Node server no longer reads then, so against a server that kept the
  connection open the session never emitted `'close'` and kept the process alive. Neither
  runtime sends a refused stream again: Node's client leaves that to the application, and so
  does oam's. What differs: a request made in
  the instant between the GOAWAY reaching oam's HTTP/2 layer and the session hearing of it
  is refused the same way, where Node's session, closed already, throws
  `ERR_HTTP2_GOAWAY_SESSION` from `request()`; and one sent in the narrower instant before
  that layer has read the frame goes past its last stream id, is not answered, and closes
  with `NGHTTP2_CANCEL` when the connection ends. Node sends a second GOAWAY of its own in
  the same write as the first when a session closes with no stream open; oam's second
  (hyper's) follows separately, and a Node server that has stopped reading by then reports
  only the first.
- **Streams made in one tick may reach the wire in another order.** `session.request()`
  numbers its streams 1, 3, 5, ... in call order, as Node does, but each goes to hyper on an
  operation of its own, and hyper numbers them on the wire in the order those run. Requests
  made together can therefore reach the server in another order than Node's, and a stream's
  `id` need not be the one the server saw. _(observed: of three requests made together, the
  one a server answered first was not always the first one made; not yet fixed)_
- **`'wantTrailers'` and `'finish'` are ordered by a rule, not by the wire.** With
  `waitForTrailers`, Node 26 emits `'wantTrailers'` first when `end()` leaves writes
  outstanding that hold less than a window (65535 bytes), and `'finish'` first otherwise;
  oam follows that rule (case 305). Where Node's own write completion decides it
  differently -- a lone `end(chunk)` on a session that has long been connected comes out
  `'finish'` first on Node 26 (measured on Windows), `'wantTrailers'` first on oam -- oam
  does not follow. `strictSingleValueFields` (Node 26's session option, default `true`)
  is validated and applied by `http2.connect`; a server applies `false` but does not
  validate the option's type.
- **A plain `Duplex` from `createConnection` is used as it is.** Node wraps a stream that is
  not a socket in its `JSStreamSocket` and hands that wrapper to `'connect'`; oam runs the
  session over the stream itself and hands it on.
- **A fatal alert after the handshake leaves the session silent, as in Node** (#197). When
  a TLS 1.3 server refuses a session that sent no client certificate, the pending stream
  carries the alert (`ERR_SSL_TLSV13_ALERT_CERTIFICATE_REQUIRED`, #196) and the session is
  destroyed without `'error'` or `'close'` -- so a program that handles the request's
  error, as it would on Node with no reason to listen on the session, is not taken down by
  the session's. oam re-surfaced it on the session, `'error'` then `'close'`, until #197.
  A connection-level failure before `'connect'` -- a refused connection, or a reset or EOF
  during the handshake -- still reaches the session as `'error'` then `'close'` on both, an
  unhandled one ending the process on both: the code is the socket's own, `ECONNREFUSED`
  for a refusal and `ECONNRESET` for a reset or EOF.
- **A reset the instant the handshake finishes gives the session's `'error'` a different
  code.** When a server accepts the TLS connection and then resets it before the HTTP/2
  preface is exchanged, both runtimes cancel the pending stream (`ERR_HTTP2_STREAM_CANCEL`)
  and emit `'error'` on the session (an unhandled one ends the process on both), but oam's
  session-error code is `ERR_STREAM_WRITE_AFTER_END` where Node's is `ECONNRESET`. A
  graceful close after the session is up ends both cleanly with the stream's `'close'` and
  the session's.

_(probed)_ Node v22.22.2 vs oam on Windows: lookup and createConnection guards over h2c, and
a node-hosted `createSecureServer` for `ca`, `servername`, a refusing lookup, an untrusted
certificate and `rejectUnauthorized: false`, line for line identical.

### 47. `socket.resetAndDestroy()` while `end()` is shutting the socket down

`resetAndDestroy()` is Node's otherwise: SO_LINGER 0 and a close, so the peer's read fails
with `read ECONNRESET` and nothing unsent is delivered; the socket returned, destroyed at
once, its own `'close'` with `false`; reset once it connects when still connecting;
`ERR_SOCKET_CLOSED` without a handle; `ERR_INVALID_HANDLE_TYPE` thrown on a `TLSSocket` or a
pipe (`conformance/cases/252-net-reset-and-destroy.mjs`, `253-net-reset-and-destroy-edges.mjs`).
The sockets oam's http server and http client hand out are stand-ins over a native
connection, and their `resetAndDestroy()` resets that connection the same way (entries 38 and
39, case 254).
What differs is the window where libuv refuses the reset: after `end()` has handed its FIN to
the socket and before its shutdown callback (`'finish'`) has run.

- **After the refusal oam closes the socket; Node leaves it open.** Both emit `'error'`
  (`reset EINVAL`, `syscall: 'reset'`) inside the call. Node then never emits `'close'`:
  libuv returns before closing the handle, `_destroy` drops its reference anyway, and the
  open TCP handle keeps the process alive for good (measured on v22.22.2, Windows: the
  process does not exit). oam closes the connection the orderly way -- its FIN is already out
  -- and emits `'close'` with `true`.
- **Where the window opens and closes.** oam's end() hands the FIN to the socket in the same
  turn when no write is still queued (#156), and, as Node's, reports it from the loop:
  `'finish'` comes after every tick and microtask queued meanwhile, in libuv's pending phase:
  called from the main script, a tick, a microtask or an I/O callback, before any timer or
  immediate; called from a timer, after the other timers due in that timers phase and before
  any immediate; called from an immediate, after the other immediates queued before that
  check phase began and the timers due once they are done. So `socket.end();
  process.nextTick(() => socket.resetAndDestroy())`, and a `resetAndDestroy()` in a sibling
  timer or immediate of the `end()`, are refused with EINVAL on both
  (`conformance/cases/290-net-finish-after-ticks.mjs`; up to 0.17.1 oam emitted `'finish'`
  from a microtask and reset the socket there). Measured on Windows, where Node's
  writes complete in the call and every `end()` on a connected socket opens the window at
  once, as oam's does (`write(); end(); resetAndDestroy()` is EINVAL on both). On Linux and
  macOS Node defers the shutdown behind a write that has not called back yet, where oam has
  sent the FIN once the write was taken whole -- not measured there. An `end()` whose FIN is
  still queued behind a write the peer is not draining is reset on both, the FIN never sent.
- **On a socket still connecting.** `end(data)` then `resetAndDestroy()` before the connect
  resets the connection once it is made when the connect waited for a name lookup -- Node's
  reset, a `'connect'` listener, runs before the shutdown, which waits for the write ahead
  of it: the peer sees ECONNRESET and no FIN, the `end()` callback ERR_STREAM_DESTROYED
  (`conformance/cases/297-net-end-then-reset-while-looking-up.mjs`; oam sent the data and
  the FIN and refused the reset with EINVAL until review 3). Through an IP literal both
  issue the shutdown first and refuse the reset with EINVAL.

### `net.Socket`: `setNoDelay()` / `setKeepAlive()`, a reconnect, `net.BlockList` text

- **`socket.setNoDelay()` and `socket.setKeepAlive()` are accepted and change nothing.**
  Both return the socket, as Node's do, but oam has no native call behind them for a
  `net.Socket`'s connection: Nagle's algorithm and TCP keep-alive probes stay as the
  connection was opened, whatever the arguments. That covers `net.connect({ noDelay,
  keepAlive })`, an `http.Agent`'s `keepSocketAlive` and `request.setNoDelay()` /
  `request.setSocketKeepAlive()`, which reach the socket (once the request has one and it
  has connected, as Node defers them) and stop there.
- **`socket.connect()` on a destroyed socket reconnects once the socket has closed.** After
  `'close'` -- the reconnect a `'close'` listener makes on the same socket -- the stream is
  un-destroyed and connects again, as Node's. A `connect()` made between `destroy()` and
  that `'close'` (from an `'error'` listener, say) is still not revived: the pending
  `'close'` is emitted and nothing follows it, where Node's socket connects.
- **A `connect()` whose arguments are refused leaves no entry in
  `process._getActiveHandles()`.** Node's socket keeps its unconnected handle, listed until
  the socket is collected; oam's list holds its entries strongly, so the socket is taken
  back out when `connect()` throws. `socket.connecting` stays `true` on both.
- **`blockList.rules` lists several address rules in the order they were added.** Node
  v26 keeps a BlockList's addresses in a hash set (one rule per address, an IPv4-mapped
  IPv6 address and its IPv4 address being one) listed ahead of the subnets and then the
  ranges, each of those newest first; oam keeps that layout and the dedup, but lists the
  addresses in first-added order where Node lists them in its set's hash order (measured
  on v26.13.1: adding 1.1.1.1, 2.2.2.2, 3.3.3.3 lists 1.1.1.1, 3.3.3.3, 2.2.2.2). One
  address, or none, lists the same. Addresses are printed in their canonical form, as
  libuv's `inet_ntop` prints them (up to 0.21.1 oam printed them as given).
- **`socket.setTypeOfService()` sets no socket option.** The value is checked as Node v26
  checks it (`ERR_INVALID_ARG_TYPE` for a non-number or NaN, `ERR_OUT_OF_RANGE` outside
  0-255) and `getTypeOfService()` reports it (0 when none was set, the `typeOfService`
  connect option included), which is what Node on Windows reports when its `getsockopt`
  fails; but oam sets no `IP_TOS` / `IPV6_TCLASS` on the connection, so the marking never
  reaches the wire, and Node elsewhere reports the kernel's value and throws the
  `setsockopt` error.
- **`net.BoundSocket` (v26) is absent**, and so are `dgram`'s `socket.bindSync()` and
  `socket.connectSync()`: each needs a socket bound synchronously, before any `listen()`,
  `connect()` or receive, and oam's TCP and UDP natives bind only asynchronously (and
  its dgram socket has no `connect()` yet).

### 48. V8's foreground tasks: run on the isolate's loop since 0.17.2, what still differs

V8 settles some promises, and runs some callbacks, from tasks it posts to the embedder for
the isolate's own thread: an async `WebAssembly.compile` / `WebAssembly.instantiate` once the
background compile is done, an `Atomics.waitAsync` notify or timeout, a
`FinalizationRegistry` cleanup. Up to 0.17.1 oam never ran them: those promises stayed
pending forever and cleanup callbacks never fired. It is what hung undici 6 from npm, whose
HTTP/1 client awaits its llhttp parser's async compile before its first request, and a
top-level `await WebAssembly.instantiate(bytes)` failed as a deadlocked await (OAM-RT0003).
oam now runs them as Node's platform does (`crates/oam_engine/src/platform.rs`): on the
loop that owns the isolate, a worker's included, each followed by a tick and microtask
drain; a posted task wakes a waiting loop; neither a posted nor a delayed task keeps the
process alive, and a waiting `waitAsync` does not; compile work still in flight does, and
the process exits once its continuation has run
(`conformance/cases/306-webassembly-async-compile-settles.mjs`, and the e2e test
`v8_foreground_tasks_run_on_the_main_and_worker_loops` for the cleanup callback and a worker).

- **What keeps the loop alive at its end.** Node's `DrainTasks` blocks until every task on
  V8's worker pool has finished, whatever it is; oam asks V8
  (`Isolate::HasPendingBackgroundTasks`), which reports the work that will post a task back --
  an async WebAssembly compile. The other pool work (concurrent GC, background compiles of
  JavaScript) never posts anything a program observes, so no difference is known to show.
- **Not covered here: a `SharedArrayBuffer` does not reach a worker.** Through `workerData`
  or `postMessage`, a worker receives a plain empty object, not the shared memory (measured:
  node's worker sees `[object SharedArrayBuffer]` and its writes reach the main thread), so a
  cross-thread `Atomics.notify` / `waitAsync` pair cannot be set up between threads at all.
  Same-thread `waitAsync` works as in Node.

### 49. `node:_http_common` and http over a test double's socket: what still differs

Up to 0.17.1 oam had none of node's legacy `_http_*` / `_tls_*` module names, so a program
that reached for one failed to load -- nock 14 at `import`, because its interceptors
(`@mswjs/interceptors`) parse every request and response with `_http_common`'s
`HTTPParser` (#207). They are builtins now (`require`, `import`, with or without `node:`,
listed in `module.builtinModules`): `_http_common` with all of node's exports, and
`_http_agent`, `_http_client`, `_http_incoming`, `_http_outgoing`, `_http_server`,
`_tls_common` and `_tls_wrap` carrying the very objects `http` and `tls` export
(`conformance/cases/366-http-common-parser.mjs`, `367-http-legacy-module-aliases.mjs`).
What a test double needs from http works as in node too: a `ServerResponse` built over
`new IncomingMessage(socket)` and given a socket with `assignSocket()` writes the whole
HTTP/1.1 message to it, framed as node's `_storeHeader` frames it (oam wrote only the body);
a `ClientRequest` whose agent hands back a socket with a `write()` of its own writes the
request into it while it is still connecting (oam waited for `'connect'`, which such a
socket emits only once it has the request); `https.request` no longer runs through a
patched `http.request`; a `ClientRequest` is an `http.OutgoingMessage`
(`368-http-response-and-request-over-own-sockets.mjs`). nock 14.0.17 intercepts
`http.request`, `https.request` and `fetch`, `replyWithError()`s, and `disableNetConnect()`
keeps an unmatched request off the network, line for line as under node (the e2e test
`nock_intercepts_http_https_and_fetch_as_on_node`, against the vendored packages) -- a
`new http.ClientRequest()` too: `http.ClientRequest.apply(this, args)`, which nock uses to
pass one through, runs the constructor on the caller's object as node's function
constructor does (oam built a separate request and copied its fields over, so the one
nock held was never sent), one nock refuses ends as node's socketless `OutgoingMessage`
does (`372-http-outgoing-message-without-socket.mjs`), and `require('_http_client')`
keeps the original class while nock has replaced `http.ClientRequest`, as in node.

- **`HTTPParser` is JavaScript, not llhttp.** It follows llhttp's strict rules and node's
  callback protocol, and is held to node's parser by feeding both the same bytes, whole and
  split (case 366): the same callbacks with the same arguments, the same return values, and
  the same error codes, reasons and offsets for every malformed input in that battery.
  llhttp's HTTP/2 preface handling is modelled: a `PRI * HTTP/2.0` request reads the whole
  preface (`PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n`) and fails with `HPE_PAUSED_H2_UPGRADE`
  after it, `bytesParsed` 24, as llhttp does; and `finish()` after a `101` without an
  `Upgrade` field reports `HPE_INVALID_EOF_STATE` as node's does. Not modelled: the hooks a
  native server attaches: `consume()`, `unconsume()`, `pause()` and `resume()` do nothing,
  and `kOnExecute` / `kOnTimeout` are never called (node calls them only for a parser
  consumed by a native stream). `execute()` on a parser that has failed returns the same
  error with `bytesParsed` 0, where node's carries a meaningless (negative) offset -- as
  does that `finish()` error's, uninitialised in node; and `execute()` with bytes on a
  parser past an upgrade (a `101`, an `Upgrade` request, `CONNECT`) returns 0, where node's
  returns a meaningless negative count (-24, then -88, ... on v22.23.5).
- **Node 26's additions left out.** `http.setGlobalProxyFromEnv()` is absent: it rebuilds
  the global agents with node's `proxyEnv` agent option, which oam's `Agent` does not
  have (oam's environment proxy is the fetch transport's; divergence 43). The
  `ServerResponse#writeInformation()` of an HTTP/1 response is absent, as are
  `writeContinue()`, `writeProcessing()` and `writeEarlyHints()`: oam's server (hyper)
  sends no 1xx response of a handler's, and answers `Expect: 100-continue` itself. The
  rest of Node 26's http surface is there: `http.isValidHeaderName()` /
  `isValidHeaderValue()`, `websocketMask()` / `websocketUnmask()`, `_http_common`'s
  `calculateLenientFlags()` and `HTTPParser.kLenientHeaderValueRelaxed` (the parser's
  relaxed header-value rule), `_http_incoming`'s `getRawHeader()`, `asciiEqualIgnoreCase()`,
  `kHeadersCount` and `kDetachAbortSignal`, `ClientRequest#path` as an accessor,
  `IncomingMessage#signal` and `#_dumpAndCloseReadable()`, and
  `OutgoingMessage#_isLenientHeaderValidation()` (e2e tests in
  `crates/oam_cli/tests/http_node26.rs`).
- **`httpValidation` is checked and stored, and only partly applied.** The option
  (`'strict'`, `'relaxed'`, `'insecure'`; never with `insecureHTTPParser`) is validated
  with Node 26's errors on `http.request` and on a server, and
  `_isLenientHeaderValidation()` answers as Node's does. But an outgoing header value
  stays held to RFC 7230's rule whatever it says (Node 26 takes a control character under
  `'relaxed'`, `'insecure'` or `insecureHTTPParser`): the transport's header type cannot
  carry one. A server parses a request under `'relaxed'` strictly (hyper has no relaxed
  header-value mode), and under `'insecure'` as under `insecureHTTPParser: true`.
- **Names left out.** `_http_outgoing`'s `kHighWaterMark` and `kUniqueHeaders` (symbols
  node's outgoing stream keys its own state with), `_http_server`'s connection-tracking
  plumbing (`_connectionListener`, `httpServerPreClose`, `kConnectionsCheckingInterval`,
  `kServerResponse`, `setupConnectionsTracking`, `storeHTTPOptions`) and `_tls_common`'s
  `translatePeerCertificate`: nothing on oam is behind them. They are recorded in
  `conformance/surface-gaps.json`. `_stream_wrap` and the other five `_stream_*` legacy
  aliases are gone from node v26, and from oam with them: a bare `_stream_readable` is an
  ordinary package name again (`MODULE_NOT_FOUND`), as in node (measured on v26.13.1).
  `parseUniqueHeadersOption()` returns a plain `Set`; node's is a primordials `SafeSet`,
  which is not `instanceof Set`.
- **A standalone `ServerResponse`'s write callbacks** run on a microtask, not once the
  assigned socket has taken the bytes, as before.
- **The request a test double's socket is written** is the agent path's (divergence 43):
  its header names are lowercase, and a GET or HEAD body is handled as divergence 16 says.

### 50. `net` over a pipe (a Windows named pipe, a Unix domain socket): what differs

Since 0.17.2 a `net` socket connects to a pipe and a `net` server listens on one, as in
Node (#219): `net.connect({ path })`, `net.connect(path)`, `net.createConnection(path)`,
`new net.Socket().connect(path)`, and `server.listen(path)` / `listen({ path })` on a
`net.createServer()` server. The stream is a `net.Socket` like a TCP one -- `write`,
`'data'`, `end()`, `destroy()`, backpressure, `ref`/`unref` -- and the http client rides on
it, so `http.request({ socketPath })` works (entry 43). What Node reports is reported:
`address()` is `{}` on a pipe socket and the path on a pipe server (still after
`close()`), the socket has no remote or local address, `resetAndDestroy()` throws
`ERR_INVALID_HANDLE_TYPE`, `getActiveResourcesInfo()` lists a `PipeWrap`, a pipe nobody
listens on is `connect ENOENT <path>` (errno, code, syscall, address), one already taken is
`listen EADDRINUSE: address already in use <path>` with `port: -1`, a name with a NUL byte
in it is `connect EINVAL <path> - Local (undefined:undefined)` or `listen EINVAL: invalid
argument <path>` before anything is opened (libuv refuses it, as the OS would read the name
only up to the NUL; e2e test `a_pipe_path_with_a_nul_byte_is_einval_as_on_node`), and a
closed server's path dials `ENOENT` again, from the moment `close()` returns (on Unix the
socket file is unlinked on close, as libuv does; on Windows the close closes every pipe
instance still waiting for a client before it returns, as libuv's does -- up to 0.19.1 they
stayed open until the server's accept woke, and a dial right after `close()` could connect
to one and be dropped; #388, `conformance/cases/560-net-pipe-closed-server-gone-at-once.mjs`).
So does one a client has connected to that the server has not yet emitted `'connection'`
for: it is closed with the server, its client reads `'end'`, and the name can be listened
on again in the same tick -- up to 0.19.1 it stayed open until the server's accept loop
reset it a tick later, so a same-tick open was `EBUSY`, a same-tick `listen` `EADDRINUSE`,
and a dial waited out `WaitNamedPipeW`'s 30 s to `ETIMEDOUT`
(`conformance/cases/561-net-pipe-closed-server-drops-unaccepted-client.mjs`).
On Windows the name goes to the OS as written: `\\.\pipe\x`, `\\?\pipe\x`,
`//./pipe/x` and another letter case name one pipe; a name that is not a pipe's cannot be
listened on (`listen EACCES`), and dialling a regular file is `ENOTSOCK`, a directory
`EPERM`. A named pipe has no half-close, so `end()` behaves as libuv's shutdown does: it
waits until the peer has read everything written, then the stream ends both ways -- the
side that ended reads its own `'end'` too, and a peer that writes after it gets `EPIPE`
(`conformance/cases/375-net-pipe-connect-listen.mjs`, `376-net-pipe-windows-names.mjs`; the
e2e test `net_pipe_server_and_client_interoperate_with_node` runs each side against Node's).
Up to 0.17.1 every one of these failed with `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` (and up
to 0.16.2 the server bound a TCP port and the client dialled `host:port`), which is what
left `@playwright/mcp --isolated` -- a browser server on a pipe, its client dialling it --
booting and then failing every browser tool.

- **No TLS, http or http2 server over a pipe.** ~~`tls.connect({ path })` and an https
  request's `socketPath` fail with `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`; so does
  `listen(path)` on a `tls`, `http`, `https` or `http2` server~~ Since 0.18.1 the servers
  listen on a pipe as Node's do (#282: `listen(path)` on `tls`, `http`, `https` and both
  http2 servers -- `address()` answers the path, a NUL in it is the async EINVAL bind
  error, a Windows pipe connection's addresses are undefined as Node's are;
  `conformance/cases/388-tls-server-pipe-listen.mjs` through
  `391-http2-server-pipe-listen.mjs`). Still refused: `tls.connect({ path })` and an
  https request's `socketPath` -- oam's TLS CLIENT does not dial a pipe (the workaround
  is TLS over an existing socket: `tls.connect({ socket: net.connect({ path }) })`, and
  `createConnection` hands such a socket to an https request). oam's native TLS and HTTP
  servers run on the pipe connection itself: on Unix over the socket, on Windows through
  a tokio duplex whose pumps copy the bytes (a named pipe's halves share one handle and
  cannot join hyper directly).
  A second divergence the two cleartext servers carry: oam's `http2.createServer()` serves
  HTTP/1.1 clients as a fallback (on TCP and pipes alike); Node's refuses one -- the
  client reads h2 frames as HTTP/1 and fails `HPE_INVALID_CONSTANT`
  (measured on v22.22.2). Not pinned in the conformance cases, which compare against
  Node's refusal.
- **`--permission`.** A pipe is a net resource named by its path: granted by unrestricted
  `--allow-net`, or by an entry that is exactly that path (`--allow-net=\\.\pipe\app`,
  `--allow-net=/run/app.sock`) -- never by a host entry, a prefix, or a `C` read out of
  `C:\x.sock` -- for connect and listen alike, refused with `ERR_ACCESS_DENIED` thrown from
  the call. A pipe path that is a file needs `--allow-fs-read` and `--allow-fs-write` for it
  too: on Unix every socket path is one (a dial opens it, a listen creates it and the
  server's close unlinks it), and on Windows every path outside the named-pipe namespace
  (`\\<server>\pipe\...`) is, since the dial opens it read-write -- without that, the dial's
  error (`ENOTSOCK`, `ENOENT`, `EPERM`) would say whether a file the fs grant hides exists.
  A Windows path with any component made only of dots and spaces (`.`, `..`, `...`, `. `),
  anywhere and under any prefix, is outside that namespace, since Win32 folds such
  components when it normalises the path -- Win32 opens `\\.\pipe\..\C:\x` as `\\.\C:\x` --
  so it is judged as a file, by the fs grants as well as net. A list fs grant written in
  drive form (`--allow-fs-read=C:\x`) never matches such a `\\`-prefixed spelling (the gate
  reads it as `/C:/x`), so in practice only unrestricted `--allow-fs-read` and
  `--allow-fs-write` admit it.
  A relative path is resolved against the cwd of the moment, as an fs path is, and the op
  then dials or binds that resolved path; only an absolute entry grants a pipe, so
  `--allow-net=app.sock` grants none -- a relative grant would name another socket after
  every `process.chdir`. An http request is judged by what dials it:
  `http.request({ socketPath })` dials the pipe alone and needs only the pipe's grant, but
  a `fetch`, `undici.request` or `WebSocket` through undici's
  `Agent({ connect: { socketPath } })` -- as through any custom `connect` function, whose
  dial the gate cannot see ahead of time -- is checked against its URL's `host:port` too,
  so it needs that host's grant as well as the pipe's
  (`--allow-net=\\.\pipe\app,localhost` for `http://localhost/` over the pipe; e2e test
  `an_undici_request_over_a_pipe_needs_the_url_host_grant_too`). Node 22's permission
  model has no network category and does not gate pipes at all (measured on v22.22.2:
  under `--permission` with no fs grant it listens on a named pipe and dials a file); the
  choice is oam's, made so that a grant for one service cannot reach
  `\\.\pipe\docker_engine` or `/var/run/docker.sock`, nor a pipe op reach past the fs grant.
- **Windows: remote clients and impersonation.** oam's pipe server refuses clients on other
  machines (`PIPE_REJECT_REMOTE_CLIENTS`) and its client lets the server identify, not
  impersonate, it (`SECURITY_IDENTIFICATION`); libuv sets neither, so a Node server takes
  `\\host\pipe\x` clients. A client that names a local pipe through a UNC server name counts
  as remote too -- it comes in through the SMB redirector -- even the loopback one: with a
  server listening on `\\.\pipe\x`, `fs.openSync('\\\\localhost\\pipe\\x', 'r')` (or
  `\\127.0.0.1\pipe\x`) is refused with `EPERM` by an oam server and gets an fd from a Node
  one; `\\.\pipe\x` opens on both (measured on v22.22.2, Windows 11; #385). Kept by
  decision: matching Node would open every oam pipe server to clients on the network, which
  a local IPC endpoint -- an MCP server, a browser's control pipe -- does not expect and
  rarely authenticates; a script that wants remote clients should listen on TCP. Pinned by
  the unit test `a_client_dialling_through_a_unc_server_name_is_refused_as_remote`
  (`crates/oam_core/src/pipe.rs`). _(measured)_
- **Windows: which side of an in-process pipe connection hears first.** When a script dials
  its own pipe server, Node always runs the client's `'connect'` callback before the server
  emits `'connection'` (libuv runs the dial's callback from its pending queue, ahead of the
  completion port the accept comes in on); on oam the server's `'connection'` can come
  first -- in 7 of 20 rounds of a dial-then-`close()` probe, against 0 of 20 on v22.22.2.
  A script that closes the server in the client's `'connect'` callback then finds the
  connection already handed to the server, which, as on Node, outlives the close: the name
  stays taken until the connection goes (a dial waits for an instance and gets `ETIMEDOUT`
  after 30 s, a `listen` is `EADDRINUSE`). Case 561 counts only the rounds where the server
  has not emitted `'connection'` yet. Not yet worked on. _(measured)_
- **Windows: many clients at once.** As libuv, oam keeps four pipe instances waiting for
  clients, makes the next as soon as a client takes one, and a client that finds every
  instance taken waits for one with `WaitNamedPipeW`, up to 30 s (`ETIMEDOUT` after that). At
  most four of a process's dials to one pipe wait in `WaitNamedPipeW` at a time (libuv's
  four thread-pool threads bound it the same way); the rest wait for a turn. 200 clients
  dialling at once connect in ~35-55 ms on a debug build, against ~25 ms for Node (connect
  only) and ~130-200 ms for Node with an echo each (TCP on the same build: ~70-170 ms).
  _(measured, debug build)_
- **Windows: read size and bulk throughput.** A pipe read hands at most 4 KiB at a time (the
  named-pipe layer under tokio reads into a 4 KiB buffer), where Node's reads are up to
  64 KiB: `'data'` chunks are smaller, and an 8 MiB echo took ~115-150 ms on a debug build
  where Node took ~30-40 ms (TCP on the same build: ~35-40 ms). _(measured, debug build)_
- **Windows: when a write is done.** A write to a peer that does not read stays pending, its
  callback unrun and its bytes in `writableLength`, as in Node
  (`conformance/cases/374-net-pipe-write-settling.mjs`). But the named-pipe layer under
  tokio takes what it is handed into a buffer of its own and calls it written while its
  WriteFile still waits for room, so oam hands a pipe at most 64 KiB (the pipe's buffer) at
  a time and a write is done once all but its last 64 KiB are in the pipe; Node's is done
  once all of it is. That last part is still delivered after a `destroy()` -- Node's close
  cancels a WriteFile still waiting -- so a peer that reads after the writer was destroyed
  can get up to 64 KiB more than from Node: a 1 MiB write, `destroy()` 300 ms later, and a
  peer that starts reading after that got 131072 bytes on oam, 65536 on Node. _(measured)_
- **Windows: a pipe that is read-only or write-only to the caller.** libuv retries a dial
  that was denied read-write as read-only, then write-only; oam does not, and reports the
  denial (`EPERM`). _(source)_
- **`readableAll` / `writableAll`** (`listen({ path, readableAll: true })`) are ignored: the
  pipe keeps the default permissions where Node widens them. _(source)_
- **Linux abstract sockets.** A path starting with a NUL byte (`'\0name'`) is refused with
  `EINVAL`; Node binds and dials it in the abstract namespace. _(source)_
- **Unix.** The Unix domain socket half is the same code path as TCP's streams (a real
  half-close, as Node's), compiled and linted for Linux, but its runs so far are Windows
  only: cases 375 and the interop e2e test have not yet been executed on Linux or macOS.
  _(source)_
- **No `ConnectWrap`.** While a pipe connect is in flight `getActiveResourcesInfo()` lists
  the `PipeWrap` but not Node's `ConnectWrap` -- as oam's TCP connect lists no
  `TCPConnectWrap`.

### 68. `--process-timeout`: the timeout and its exit code, not node's report of what was running

node v26.13.1's `--process-timeout=<n>ms|s|m|h` ends a process that is still running that long
after it started: `(node:<pid>) Process timed out after <n>ms (--process-timeout). Exiting
with code 124.` on stderr, exit code 124, no `'beforeExit'` or `'exit'`. oam does the same,
from a watchdog thread, and checks the option as node does: the value (a positive integer and
a unit, exit 9 with node's message otherwise), `--report-on-process-timeout` without it, the
modes it rules out (`--run`, `--build-snapshot`, `node inspect`), either option in
`NODE_OPTIONS`, and either in a Worker's `execArgv` (`ERR_WORKER_INVALID_EXEC_ARGV`). What
differs:

- **No report of what was running.** node then interrupts the main thread and prints whether
  it was executing JavaScript (with the stack: `Main thread was executing JavaScript:` /
  `at spin ([eval]:3:5)`) and the resources keeping the event loop alive, by libuv's names
  (`TCPServerWrap (listening on ...)`, `Timeout (next due in 59000ms)`, `libuv handle x2
  (poll)`, `FSReqCallback x2`, `Worker (thread 1, name 'poller')`, ...). oam prints the
  timeout line only. Several of those names stand for libuv handles oam does not have (c-ares'
  poll handles, `FSReqCallback`), so the list could not be node's in any case.
- **No escalation for a blocked thread.** node gives a main thread that does not answer the
  interrupt 2 s (`The main thread did not respond within 2000ms. It is likely blocked ...`) and
  a process that does not finish exiting 5 s before it forces the exit, with a message for
  each. oam's exit does not wait on the main thread or on Workers, so neither message exists.
- **`--report-on-process-timeout` is refused** with the timeout as well as without it (exit 9,
  oam's message): node writes a diagnostic report as the timeout expires, and oam writes no
  diagnostic reports (`process.report.writeReport()` is a stub).
- **Other per-process options in a Worker's `execArgv` are not refused**: only these two are
  checked for `ERR_WORKER_INVALID_EXEC_ARGV`.

Matching node v26.15.1 (measured): `--process-timeout` and
`--[no-]report-on-process-timeout` are reflected in `process.execArgv` as spelled and in
argv order -- `--process-timeout=30s` as one token, `--process-timeout 30s` as two,
repeated flags all listed, an empty spaced value (`--process-timeout ""`) included -- so a
`fork()` child inherits them; the options are refused in `NODE_OPTIONS` and in a Worker's
`execArgv` (exit 9 / `ERR_WORKER_INVALID_EXEC_ARGV`).

Measured on Windows against v26.13.1 (`test-process-timeout-options.js` passes;
`test-process-timeout.js` and `test-process-timeout-blocked.js` fail on the report and
escalation lines above).

### 69. The deferred-tick-batch boundary: which cells oam misses, per host

A `process.nextTick` batch whose first tick throws, with an `uncaughtException` listener to
catch it, leaves the rest of the batch queued; Node runs it at its next tick point, which is
the close of the `InternalCallbackScope` around the callback that interrupted it. When an
immediate was already queued, whether that immediate or the rest of the batch runs first is
decided there.

The repro: a timer armed inside a `setImmediate` callback that then busy-waits, so the timer
is due when a later iteration's timers phase runs.

```js
process.on("uncaughtException", (e) => log("uncaughtException", e.message));
setImmediate(() => {
  setTimeout(() => {
    process.nextTick(() => { throw new Error("t1"); });
    process.nextTick(() => log("t2"));
    setImmediate(() => log("immediate"));
  }, 1);
  const end = Date.now() + 20; while (Date.now() < end);
});
```

| runtime | output | runs |
|---|---|---|
| node v26.13.1, windows-aarch64 | `uncaughtException t1` / `t2` / `immediate` | 200/200 |
| oam 0.22.0, windows-aarch64 | `uncaughtException t1` / `immediate` / `t2` | 198/200 (`t2` first 2/200) |
| oam after #501, windows-aarch64 | `uncaughtException t1` / `t2` / `immediate` | 200/200 |

**What decides the order is a V8 GC task, not the timer's callback scope.** The busy-wait
allocates (every `Date.now()` result is a heap number), and the scavenges it triggers post a
V8 foreground task. node runs platform tasks from its poll phase, each inside an
`InternalCallbackScope` (`PerIsolatePlatformData::RunForegroundTask`, `src/node_platform.cc`),
and that scope's close is the tick point that drains the batch. Measured three ways on
windows-aarch64 (#501):

- A `node --trace-event-categories node.environment` trace of this repro: `t1` runs inside
  `RunTimers` (its scope's close), `t2` runs after `RunTimers` has returned and before
  `CheckImmediate`, with no traced environment event in between.
- `node --max-semi-space-size=128 --min-semi-space-size=128` (no scavenge during the
  busy-wait, so no task) flips `immediate-arm-busy`, `io-arm-busy` and `timer-arm-busy` all to
  `immediate` first, 6/6 each. `--jitless` changes nothing, so it is not a compile task.
- In the cells where the immediate runs first, the call stack inside `t2` is
  `processImmediate` -> `runNextTicks` (`lib/internal/timers.js:541`).

So a cell answers `t2` first exactly when a task posted by the busy-wait runs in a poll phase
between the timer that left the batch and the next check phase. Where libuv puts that poll
phase, relative to the callback that posted the task, is the whole matrix:

- **Posted from an immediate** (`immediate-arm-busy`): after the check phase come closing and
  a timers phase (where the busy-waited timer is now due) before poll, so the task runs after
  the timer and drains the batch: `t2` first on every host.
- **Posted from a timer** (`timer-arm-busy`): the timer it armed is not in the running
  phase (node's `diff < msecs` list wait), so the task runs in this iteration's poll, before
  that timer runs: `immediate` first.
- **Posted from an I/O completion** (`io-arm-busy`): on unix libuv runs every async handle in
  one `uv__async_io` pass, the threadpool's handle (which delivers the fs completion) before
  the platform's. So the task runs in the same poll, before the timer: `immediate` first on
  macOS and Linux. On Windows an async send is an IOCP packet the finished poll has already
  dequeued past, so the task runs in the next poll, after the timer: `t2` first.

**Fixed for `immediate-arm-busy`** (#501): after an immediate, the pump no longer runs V8 tasks
or an op completion while node would still be in that check phase (an immediate queued before
it began, bounded by insertion seq) or in the timers phase that follows it (a timer due by the
clock after the callback). The task then runs after the timer, as in node. Re-measured
200x per cell per runtime on all three release hosts (node v26.13.1; darwin-arm64 and
linux-x64 at `1d25ee1b`): `immediate-arm-busy` is `t2` first 200/200 under both runtimes
on every host. The only divergent cell left is `io-arm-busy` on linux-x64 (node `immediate`
first 200/200, oam `t2` first 200/200). On darwin-arm64 it is not flagged only because node
answered `t2` first in 1 of its 200 runs there; oam's answer is the same `t2` first, so it
is the same gap.

**Fixed for `io-arm-busy`** (#503): each op completion now carries its class
(`oam_core::OpClass`), set at dispatch. The ops node runs on its libuv threadpool -- fs,
`dns.lookup` / `dns.lookupService`, async zlib and zstd, `readTextFile` -- go through
`spawn_threadpool_op` (40 sites); every other op stays poller-class. On unix the loop runs the
V8 tasks a threadpool completion's callback posted right after it, as libuv's single
`uv__async_io` pass does; socket, signal and child-process callbacks, and every callback on
Windows, leave them for the next poll as before. A second change was needed: the wake a posted
task sends was itself treated as a callback and drained the tick queue when the loop read it,
after the timer, so it drained the batch even once the task had already run. A wake is no tick
point now. (oam's crypto callbacks never reach the op channel -- they derive on the JS thread
and queue the callback -- so they are not in the threadpool class.)

Re-measured 200x per cell per runtime, node v26.13.1, after #503:

| host | `io-arm-busy` node / oam | divergent cells |
|---|---|---|
| darwin-arm64 | `immediate` 200/200 / `immediate` 200/200 | none |
| linux-x64 | `immediate` 200/200 / `immediate` 200/200 | none |
| win32-arm64 | `t2` 200/200 / `t2` 200/200 | `timer-arm-busy` (an oam variant, 2/200; 1/400 on re-measure, where node gave 0/400 -- already in the table before #503 at 4/200) |

The socket/threadpool split is pinned without the GC by an e2e
(`v8_tasks_after_threadpool_callbacks_run_in_the_same_poll_phase_on_unix`): an
`Atomics.notify` settles its `waitAsync` waiter through a V8 task, so a notify plus a
`setImmediate` from a socket `'data'` callback puts `immediate` first everywhere, and from an
fs callback puts `waiter` first on unix and `immediate` first on Windows -- node v26.13.1
100/100 per row on darwin-arm64, linux-x64 and win32-arm64.

The 20-cell matrix as measured before the fix:

**The boundary is not the same on every host, and node flips on cells where nothing
busy-waits.** A 20-cell probe (arming callback: the main script, a timer, an immediate, an
I/O completion, a tick; the arming callback busy-waits or not; the timer body busy-waits or
not) run 200x per cell per runtime on each of the three release hosts
(v26.13.1 throughout) gives:

| cell | windows-aarch64 | darwin-arm64 | linux-x64 |
|---|---|---|---|
| `immediate-arm-busy` | node `t2` first; **oam `immediate` first** (both `t2` first after #501) | node `t2` first; **oam `immediate` first** | node `t2` first; **oam `immediate` first** |
| `io-arm-busy` | node `t2` first; oam `t2` first | node `immediate` first; **oam `t2` first** | node `immediate` first; **oam `t2` first** |
| `timer-arm-busy` | both `immediate` first | node `immediate` first (196/200, `t2` 4/200); oam `immediate` first (199/200) | both `immediate` first |
| `entry` / `io` / `tick` (nothing busy-waits) | node flips (167/33, 192/8, 172/28 immediate-first); oam `immediate` first | node `immediate` first | node `immediate` first |
| `timer-both-busy` / `immediate-body-busy` | node mostly `t2` first (199/1, 196/4); oam `t2` first | both `t2` first | both `t2` first |

So the divergence is **`immediate-arm-busy` on every host** (a timer armed inside a
`setImmediate` callback that busy-waits) **plus `io-arm-busy` on macOS and Linux** (a timer
armed from an I/O completion that busy-waits): on Windows both runtimes answer `io-arm-busy`
`t2` first, while on macOS and Linux *node itself* answers it `immediate` first and oam does
not. The earlier reading of "exactly one divergent cell" was a Windows-only measurement.
`timer-arm-busy` is additionally not deterministic on macOS (node and oam each flip a few
runs in 200, independently).

`conformance/cases/690-deferred-tick-batch-vs-immediate.mjs` asserts the cells the host it
runs on accepts, read from `conformance/host-answers.json` (the per-host measured answer
sets, generated by `scripts/conformance-host-probe.mjs`) -- the ones that do not busy-wait;
see below for why the rest are characterized in the table rather than asserted. A cell the
two runtimes answer differently on a host has no parity to assert, so it is accepted as a set
there and marked `divergent` in the table rather than failing the leg -- which is what a
hardcoded expectation did: measured on windows-aarch64, it made node fail its own case on
macOS and killed the mac leg of the v0.22.0 release.

**A busy-waiting cell is not assertable at all, on any host (#532).** Measuring the cell on
the host it runs on is not enough, because what decides a busy cell is a race between its
busy window and the GC task the busy-wait's own allocation posts -- so the answer depends on
what else the box is doing, not only on which box it is. Measured on win32-arm64 with up to
16 concurrent copies of the case file (the differential's `OAM_CONFORMANCE_JOBS` ceiling; the
default clamp is half the cores, 2-8), 64 runs, node v26.13.1: **31 runs exited non-zero**,
across 9 different busy cells (`immediate-arm-busy` 14, `timer-body-busy` 11,
`entry-body-busy` 11, `immediate-body-busy` 11, `tick-body-busy` 5,
`timer-both-busy` 5, `io-arm-busy` 2, `immediate-both-busy` 2, `timer-arm-busy` 1), each
printing an order outside the set the *same box* had just measured for it one cell at a time
-- and the flips are on node as well as oam, so they were never an oam divergence. Four
levers were measured and none decides the cell:

- **A longer spin.** 25 ms -> 400 ms moves the rate, 31/64 -> 1/64, and no further; it is
  still a coin flip, and it invalidates all three release hosts' rows (each has to be
  re-measured), which is the cycle this fix ends.
- **A sleep that allocates nothing** (`Atomics.wait` on a `SharedArrayBuffer` with a
  timeout), so no scavenge and no GC task: oam then answers `immediate` first on **all 15**
  busy cells, where node answers `t2` first on 10 of them. It removes the race by removing
  the parity the cell existed to check.
- **A forced `global.gc()`** for a task at a known point (`--expose-gc`, accepted by both
  runtimes): node goes multi-order on 4 cells, oam collapses to `immediate` first on all 15.
- **`--max-semi-space-size`**, the flag the measurements above used to prove the GC-task
  mechanism: oam rejects it, so it cannot be the case's lever.

So the case asserts the **5 cells that do not busy-wait** (`entry`/`timer`/`immediate`/`io`/
`tick`-no-busy) -- the ones decided without the busy-wait's GC task -- and the 15
busy-waiting cells stay *characterized* in `conformance/host-answers.json`, which still
carries all 20 per host because `scripts/conformance-host-probe.mjs` still measures all 20,
one cell at a time. Two of the five pin an order on every host (`timer-no-busy`,
`immediate-no-busy`); on win32 the other three accept both orders, because node itself flips
them there (13/200, 23/200, 31/200 in the committed row), so what they assert is that no
third order appears. Nothing above is lost by that: the `io-arm-busy` divergence these cells
were added to pin is pinned by this entry, with its mechanism and the #501/#503 fixes, and
the probe is what measures it. What is lost is a case that failed a release leg on the host
it was measured on. Verified after the change: 192 runs of the case per runtime at 16
concurrent copies, **0 non-zero exits**, one distinct stdout, byte-identical between node
and oam; and the 5 asserted cells at 16 concurrent copies, 320 runs/cell, **0/5** printing an
order outside the committed accepted set, under both runtimes.

### 70. Eval option spellings: `--print=src`, `-ep` and an empty `--eval=`

oam accepts node's eval spellings `-e code`, `--eval code`, `--eval=code`, `-p code`,
`--print code`, `--print=code`, `-pe code` and `-p -e code`, and a Worker's `execArgv`
gets the same `process._eval` and `process.execArgv` treatment as node's. Three spellings
differ from node v26.13.1 (measured on windows-aarch64):

- **`--print=src` runs and prints the source.** node lists the token in
  `process.execArgv` and prints only `undefined` -- its print option takes no `=` value, so
  the source is never evaluated; oam runs `src` and prints its completion value
  (`oam --print=4+4` prints `8`, node prints `undefined`).
- **`-ep src` is accepted as the bundled print+eval.** node's option parser refuses the
  flag (`bad option: -ep`, exit 9) on the command line and in a Worker's `execArgv`
  (`ERR_WORKER_INVALID_EXEC_ARGV`); oam accepts it in both.
- **An empty `--eval=` exits 0 and runs nothing.** node exits 9 with
  `--eval= requires an argument`; oam treats it as an empty eval source and exits 0.

`-pe`, `-p -e`, `--eval=src` and an empty `-e ""` behave as in node. In a Worker the
`execArgv` rows follow the same rules: `['-pe','5']` sets `_eval` to `"5"` in both
runtimes, `['--print=6']` sets no `_eval` in either, and `['-ep','5']` and `['--eval=']`
are refused by node with `ERR_WORKER_INVALID_EXEC_ARGV` where oam starts the worker with
`_eval` set to `"5"` for `-ep` and unset for an empty `--eval=`.

### 60. `process.abort()`: exit code 134, not an abort

node's `process.abort()` calls the C runtime's `abort()`. On Windows node v22.22.2 ends with
exit code 134, runs no `'exit'` listener, keeps what was already written to stdout, and prints
a native and a JavaScript stack trace to stderr (measured). On POSIX the process dies of
`SIGABRT` (a child's `spawnSync` reports `status: null, signal: 'SIGABRT'`) and may leave a
core dump.

oam has no abort primitive. `process.abort()` calls the same immediate exit native as
`process.reallyExit()` with 134: no `'exit'` event, already-written output kept, exit code 134
on every platform. That matches node's exit code and listener behaviour on Windows. What
differs:

- **POSIX: an exit code, not a signal.** A parent sees `status: 134, signal: null` (a shell's
  `$?` is 134 either way), and no core dump is written.
- **No stack trace on stderr.** node's `----- Native stack trace -----` /
  `----- JavaScript stack trace -----` report is not printed.

Builds through 0.19.2 called a native that does not exist (`processExit`), so
`process.abort()` threw `TypeError: natives.processExit is not a function`, the `'exit'`
listeners ran, and the run ended as an uncaught exception with exit code 1.
`conformance/cases/582-process-abort.mjs` pins the exit code, the skipped `'exit'` listener and
the kept stdout on Windows, and the death (either form) on POSIX.

### `fs` descriptor arguments: what still differs

Every `fs` call that takes a descriptor (`closeSync` / `close`, `fstat`, `read`,
`write`, `readv`, `writev`, `fsync`, `fdatasync`, `ftruncate`, `fchmod`, `fchown`,
`futimes`, their `*Sync` forms, `truncate(fd)`, `readFile(fd)` / `writeFile(fd)` /
`appendFile(fd)` and the streams' `fd` option) refuses one that is not an int32 in
`[0, 2**31-1]` as node v22.22.2 does: `ERR_OUT_OF_RANGE` / `ERR_INVALID_ARG_TYPE`,
thrown at the call, never `EBADF` (node's three exceptions included: `readFile(-1, cb)`
throws a tick later, as an uncaught exception; `writeFileSync(-1, utf8String)` is
`EBADF`, see `conformance/cases/240-*`; and `readFileSync(-1, "utf8")` is `EBADF`
`read`, node's stat-less utf8 read, see `conformance/cases/400-*`). Both of node's wordings are reproduced -- the JS
`getValidatedFd` (`read`, `write`, `readv`, `writev`, streams) and the C++ one (every
`*Sync` form and the other callback forms) -- and so is where each check sits relative
to the callback and the other arguments (`conformance/cases/246-*`, `247-*`). Before
this, oam passed `-1`, `1.5`, `"3"` or `undefined` to the OS and reported `EBADF`.

The other arguments are node's too, checked in JS before the descriptor as node
checks them (`conformance/cases/257-*`): `fchmod`'s mode (`parseFileMode`),
`ftruncate`'s `len` (an integer; a negative one is 0), `fchown`'s `uid` / `gid`
(`[-1, 2**32-1]`), `futimes`' times, the position of `read` / `readSync` /
`FileHandle.read` (`validatePosition`: an integer `>= -1` or a bigint), the
`buffer` / data, options object, `offset` and `length` of `read`, `readSync`,
`write` and `writeSync` with node's overloads, and the options then the data of
`writeFile` / `appendFile` in all four forms (`Sync`, callback, `fs/promises`,
`FileHandle`; `conformance/cases/260-*`), before the path or descriptor: node's
`getOptions` (a string or an object, a known encoding, an `AbortSignal`), a boolean
`flush`, then a string or a view -- or, for the promise forms, any other iterable,
written chunk by chunk. Their `flag` opens the path, and every open's flags are
node's `stringToFlags` (`conformance/cases/265-*`): an int32 of `O_*` bits, or one
of node's spellings -- anything else is `ERR_INVALID_ARG_VALUE` "flags", after the
path and before the mode -- so `writeFileSync(p, d, { flag: 'wx' })` fails `EEXIST`
on an existing file, where oam used to ignore the flag and overwrite it. `FileHandle`'s `write`, `chmod`, `chown` and `truncate` run
the same checks as their descriptor twins, after the closed-handle check
(`conformance/cases/261-*`): `fh.write(string[, position[, encoding]])` takes a
position, not an offset into the string, and `read`, `readv`, `write` and `writev`
resolve null-prototype objects, as node's do. The path forms check theirs too
(`conformance/cases/263-*`): `truncate` opens the path `"r+"` and ftruncates it, so a
missing file is `ENOENT` before the length is looked at and a bad length leaves the
file alone; `chmod` takes `parseFileMode`, `chown` / `lchown` the `uid` / `gid`
bound, `utimes` / `lutimes` name a bad time `"time"`; and the callback forms check
the path and these arguments at the call, in node's order, not through the callback.
(One order differs, on macOS only: node's `lchmodSync` and `fs/promises.lchmod` open
the path before checking the mode, so a missing path with a bad mode is `ENOENT`
there; oam reports the mode.) A write's position (and `readv`'s) is not
validated, as in node: anything but a safe integer -- `1.5`, `'x'`, a bigint -- and
`-1` are the cursor (oam used to round `1.5` down to a pwrite at 1). Any other
negative is what libuv makes of it (`conformance/cases/264-*`): the cursor on unix;
on Windows libuv hands it to the OS as the offset, so `-2` is the cursor without
moving it, an append handle appends, and anything else is `EINVAL` with the file
untouched -- where oam used to write at the cursor and report success.
A string write's encoding is node's too: only `'hex'` with an odd-length string is
refused, and a name the binding does not know (`'bogus'`) writes UTF-8 -- so
`fs.writeSync(-1, 'x', 0, 'bogus')` is the descriptor error, where oam used to throw
`ERR_UNKNOWN_ENCODING`.
What still differs:

- **`UV_FS_O_FILEMAP` opens no file mapping (Windows).** libuv does a
  `UV_FS_O_FILEMAP` descriptor's reads and writes through a file mapping, emulating
  `O_APPEND` and the access mode there. oam opens the file as libuv does -- a write-only
  open asks read access too, and a handle with no standard information fails the open
  with that query's error, so a console is `EISDIR` and the pipe namespace `EINVAL`, as
  in node v22.22.2 (#384, conformance case 543) -- but then hands out an ordinary
  handle. The two agree except together with `O_APPEND` (libuv opens that read-write
  without the append swap: node's descriptor can `ftruncate`, and a write through
  `O_RDONLY | O_APPEND | UV_FS_O_FILEMAP` is `EBADF` where oam's appends) or `O_DIRECT`.
- **An open under `--permission` needs the write grant unless it can only read.** node
  asks for it when the flags name a write (`O_WRONLY`, `O_RDWR`, `O_APPEND`, `O_CREAT`,
  `O_TRUNC`, and on Windows `O_TEMPORARY`). oam asks for it for every open whose flags are
  not read-only access plus a short list of flags that change nothing, so `O_EXCL` alone,
  `UV_FS_O_FILEMAP`, or a numeric flag it has no name for (`O_PATH`) needs the write grant
  where node's needs only the read one.
- **A negative position for `writev` / `readv` of several buffers, on Windows.**
  libuv offsets each buffer from the position in turn, so with `-2` the second
  buffer of `writevSync(fd, [a, b], -2)` lands at `-2 + a.length` -- `-1` is the
  end of the file -- and a `readvSync` stops there. oam gathers the buffers into
  one write (scatters one read), so all of them land at the cursor. A single
  buffer, and every position on unix, match.
- **An anonymous class instance as the descriptor** reads `Received an instance of
  Object` in the C++ wording on oam, where V8 names it after the variable it was
  assigned to (`an instance of vals`); JS cannot see that inferred name.
- **Descriptors 0-2.** Descriptors 0-2 are the process's
  stdin, stdout and stderr for every fd call, as in node (`fstatSync(0)`,
  `readSync(0)`, `readFileSync(0)`, `fsyncSync(1)`; `conformance/cases/258-*`), with
  libuv's Windows `fstat` shapes for a pipe, the console and NUL, and its close rule
  (0-2 stay open on Windows, are really closed on unix -- after `fs.closeSync(1)` a
  pipe's reader sees EOF and every later write to stdout, `console.log` aside, fails
  `EBADF`, as in node). One unix difference remains: node's descriptors are the OS's,
  so `fs.closeSync(1)` followed by `fs.openSync(file, 'w')` gets descriptor 1 back
  and stdout's writes go to the file; oam's `openSync` numbers its own descriptors,
  and stdout stays closed. `fchmod` reopens the handle as libuv's does (an anonymous pipe
  is `EBUSY`, NUL `EINVAL`; `conformance/cases/395-*`). A character device other than the console
  and NUL (a serial port) stats with NUL's shape on oam, where libuv reads its file
  information.
- **`fchown` of a closed descriptor on Windows.** node's (libuv's) Windows `fchown`
  is a no-op success for any descriptor, open or not; oam reports `EBADF` for one
  that is not open. (`fs.close` of a descriptor that is not open is `EBADF` through
  the callback, as node's is, and an uncaught exception without one --
  `conformance/cases/259-*`. So is `fs.rm` without a function callback: node's
  `rm` never checks it, so the removal runs and calling the missing callback when
  it settles is an uncaught `TypeError: callback is not a function`; oam does the
  same rather than refusing at the call, which it used to. `rm`, `rmSync` and
  `fs/promises.rm` validate their options as node's `validateRmOptions` does, and
  lstat the path first as it does: a directory without `recursive` is node's
  `SystemError` `ERR_FS_EISDIR` and nothing is removed, and a path that cannot be
  lstat'ed reports the `lstat`, except `ENOENT` under `force`.)

### Coded errors: the error objects

Node builds a coded error (`err.code` `ERR_*`) on a prototype of its own for that code,
between the instance and the base's prototype: its `constructor` answers the base, so
`err.constructor.name` is `Error` / `TypeError` / `RangeError`, its `toString` renders
`Name [CODE]: message` (and so does the stack header), and the instance's own properties
are `stack`, `message` and `code`. oam's are built the same way, from one registry
(`js/bootstrap.js`) that `node_compat.js`'s errors and the vendored streams' share, so two
errors with one code share a prototype whichever raised them -- `ERR_STREAM_DESTROYED`
from a `net.Socket` and from a `stream.Writable` (or `tls.TLSSocket`) alike
(`conformance/cases/248-net-end-write-after-destroy.mjs`). Up to 0.17.1 the streams'
errors were classes named after the code (`constructor.name` `ERR_STREAM_DESTROYED`), the
rest sat on `Error.prototype` with an own `toString`, and the stack's top frame was oam's
error factory. `url.fileURLToPath`'s refusals (`ERR_INVALID_URL_SCHEME`,
`ERR_INVALID_FILE_URL_PATH`, `ERR_INVALID_FILE_URL_HOST` -- `TypeError`s, as node's), fs
given a URL that is not a `file:` one, `ERR_DIR_CLOSED` and `ERR_UNKNOWN_CREDENTIAL` come
from the same registry (`conformance/cases/291-coded-errors-url-dir.mjs`; up to 0.17.1 they
were built by hand on `Error.prototype` and rendered `Error: message`, the URL path and host
ones as `Error`s). The refused URL is the error's `input`, set before its `message` as
node's message function sets it (own names `stack`, `code`, `input`, `message`).

node's `SystemError` -- the class of the codes node raises for a failure it decides itself
but reports in a system error's terms -- is oam's too: `name` `SystemError`, `info` with
`errno`, `syscall` and `path` as enumerable accessors over it, own names `stack`, `code`,
`name`, `message`, `info`, `errno`, `syscall`, `path`, and `toString` and the stack header
`SystemError [<code>]: <message>`. `fs.rm` of a directory raises one (`ERR_FS_EISDIR`), and so
do `fs.cp` and `fs.promises.cp`: a directory without `recursive` is `ERR_FS_EISDIR` ("Path is
a directory: cp returned EISDIR (... is a directory (not copied)) ..."), and a directory
copied onto something that exists and is not a directory, or a file onto a directory,
`ERR_FS_CP_DIR_TO_NON_DIR` / `ERR_FS_CP_NON_DIR_TO_DIR` -- before anything is copied, and
ahead of the `recursive` check (`conformance/cases/292-fs-cp-type-mismatch.mjs`; up to 0.17.1
oam failed on the directory's first entry with `ENOENT`, not at all when it was empty, and
with `EPERM` for a file onto a directory, and its no-`recursive` error was
`ERR_FS_CP_DIR_TO_NON_DIR` "cp: -r not specified; omitting directory '...'"). `cpSync`'s are
node's to the byte -- a plain `Error` with `code` alone ("Recursive option not enabled,
cannot copy a directory: ..." for a directory without `recursive`), the paths through
`path.toNamespacedPath` as node hands them to its C++, a directory's with a trailing
separator (measured on Windows; on Linux and macOS the paths are left as given, not
measured).

What is left: the `toString` on a coded error's prototype is oam's function, not node's
source text; a `SystemError`'s constructor is `SystemError`, where node's `cp` errors answer
`NodeError` (its `rm` error answers `SystemError`, as oam's); and below the top of the tree
node's `cpSync` copies in C++ and fails with the platform's own error (`EIO` "Access is
denied." on Windows), where oam's checks every entry as node's `cp` does and throws the same
coded error.

### `fs.mkdtemp`: what still differs

`mkdtempSync`, `fs.mkdtemp` and `fs/promises.mkdtemp` follow node v22.22.2's binding and
libuv's `uv_fs_mkdtemp`: the prefix as given (relative to the cwd, never joined to
`os.tmpdir()`), six characters of `[A-Za-z0-9]` from the OS CSPRNG (on macOS the whole trailing
run of X's, as Darwin's mkdtemp(3) does -- see the Linux and macOS caveat below), a fresh name only when
the last one exists, the options and prefix checks in node's order, the result in the
encoding asked for, the once-per-process warning for a template ending in `X`, and the path
each failure names (`conformance/cases/302-*`, `303-*`; up to 0.17.1 oam appended a 19-digit
timestamp and created relative prefixes under the temp directory). Measured on Windows,
what is left:

- **A Buffer prefix that is not UTF-8** is decoded to a string first, so a byte like `0xff`
  becomes U+FFFD: oam creates `a�-AbC123` where node on Windows fails `ENOENT`
  (libuv cannot convert the bytes) and node on Linux creates a name holding the raw byte.
  Every `fs` path argument shares this decode; a Buffer that is valid UTF-8 behaves as node's.
- **A Windows template longer than `MAX_PATH`.** node hands libuv the template unresolved and
  without the `\\?\` prefix it adds to other `fs` paths, so `CreateDirectoryW` fails
  `ENOENT` once the full path passes the legacy limit (a 300-character prefix, absolute or
  relative, on a machine with `LongPathsEnabled`). oam creates the directory: Rust's
  `create_dir` lengthens such paths itself. Refusing a path the file system accepts was not
  worth reproducing.

### `fs.readFile` into a caller's `buffer`: not implemented

node 26 lets `readFileSync`, `fs.readFile`, `fs/promises.readFile` and `FileHandle#readFile`
read into a buffer the caller supplies (`options.buffer`, a view or a function given the file's
size), refusing one too small with `ERR_INVALID_ARG_VALUE` -- "The property
'options.buffer.byteLength' is smaller than the file size of 6 bytes. Received 2" for a file
whose size is known up front (measured), "is too small to contain the entire file" when the
read runs past it. oam does not read the option: the read allocates its own Buffer, as without it, so a
caller that relies on the data landing in its buffer sees it unchanged, and a buffer that is
too small is not refused.

### `fs.Dir`: what still differs

`opendirSync`, `fs.opendir` and `fs/promises.opendir` follow node v22.22.2's
`lib/internal/fs/dir.js`: entries handed out `bufferSize` at a time, `recursive` walking in
node's order (breadth first while a directory fits in one chunk, interleaved past that), each
Dirent's own `parentPath`, the open of a vanished subdirectory failing its read with
`opendir` and the path, the read queue with `ERR_DIR_CONCURRENT_OPERATION`, and `for await` /
`entries()` closing the handle (`conformance/cases/414-*`; up to 0.19.1 `recursive` listed the
top level only, #286). Measured on Windows, what is left:

- **A directory is listed when it is opened, not as it is read.** node reads through a
  `uv_dir_t` handle chunk by chunk, so a file created after `opendirSync` and before the first
  read is listed there (measured); oam takes the top directory's entries at the open, and a
  subdirectory's when its Dirent is handed out, so that file is not. The order and the
  chunking are node's; only what changed in between differs.
- **`encoding` is checked but not applied**: names are strings, where `encoding: 'buffer'`
  gives node Buffers (and `'hex'` hex strings). `readdir` shares this.
- **A read that has to list the top directory, and a close, complete in the check phase** (as
  a `setImmediate` does), where node's complete in the poll phase: `close(cb)` and `close()`
  settle after a `setImmediate` made before them, where node's settle before it. The order of
  the reads, the queue behind them and the next-tick delivery of a buffered entry are node's.
  `process.getActiveResourcesInfo()` lists node's `FSReqCallback` for each such read and close
  while it is in flight, and also an `Immediate` beside it, which node does not. It is released
  as the read or close settles, so code just after `await dir.read()` or `await dir.close()`
  (or a microtask a read callback queues) no longer sees it, where node's still lists it.
- **A Buffer path is held as a string.** node keeps the Buffer as `dir.path` and as each
  Dirent's `parentPath`, so `opendirSync(buffer, { recursive: true })` throws
  `ERR_INVALID_ARG_TYPE` there at the first subdirectory (`path.join` refuses the Buffer);
  oam's `dir.path` is a string and the walk goes on. Reproducing that throw was not worth it.
- **`Dir.prototype` lacks node's `processReadResult` and `readSyncRecursive`**, public
  methods there only by accident of node's implementation.
- **A Dir is also sync-iterable** (`for (const d of dir)`), an extra node does not have, kept
  from before the class and pinned by the e2e test `dir_sync_iterator_is_an_intentional_oam_extra`.

### `fs.watch` and `fs.promises.watch`: what still differs

Both sit on OS change notifications, as node's do through libuv's `uv_fs_event_t`:
ReadDirectoryChangesW on Windows, inotify on Linux, FSEvents on macOS, reached through the
`notify` crate (`crates/oam_core/src/fs_watch.rs`). `FSWatcher` is node's: an EventEmitter
with `_handle`, `'change'` events typed `rename` / `change` by libuv's rule (a content or
attribute change is `change`, anything that makes or unmakes a name is `rename`), filenames
relative to the watched directory (the file's own name for a file watch), every encoding
including `'buffer'`, `recursive` on all three platforms, `close()` emitting `'close'` on the
next tick, `ref()` / `unref()` / `persistent: false` deciding whether the watcher keeps the
process alive, `signal`, and the `watch` error shapes. Each event is its own callback from the
event loop, as libuv's are through MakeCallback: `process.nextTick` and then the microtasks drain
after every listener call, and a listener's throw is an uncaught exception, after which the
remaining events still arrive. `fs.promises.watch` is node's async generator with `maxQueue` /
`overflow` (`conformance/cases/421-*`, `422-*`). Up to 0.19.0 `fs.watch`
polled the path's mtime every 100 ms (no `rename`, nothing from inside a directory, a watcher
that could never be unref'd) and `fs.promises.watch` did not exist. What is left:

- **One OS record is one event, as libuv's.** inotify and ReadDirectoryChangesW already map one
  record to one event. An FSEvents record carries a set of flags, and libuv's
  `uv__fsevents_event_cb` turns the whole record into one event -- `rename` when a
  create/remove/rename flag is set, `change` otherwise. notify 8.2.0 instead emitted one event
  per flag, so an ordinary write's record (`ItemCreated | ItemModified`) reached a listener as
  `rename` then `change` where node reports one `rename`; the vendored notify is patched to
  libuv's rule (`vendor/notify-8.2.0/src/fsevent.rs`, item 4 of its `OAM-PATCH.md`; issue #517),
  measured against node on macOS 2026-12-02. A file watch's own records take libuv's second rule
  too -- a create is a `change` there (libuv clears the rename-class flags for the watched path
  itself) -- so a write to a watched file is one `change` in both. Nothing portable could rely on
  an event count before that, and node's own counts still differ by platform.
- **A watched file is not followed to its new name, and survives its removal.** node follows a
  watched file: renaming `a.txt` while watching it reports `rename` naming the new name, and the
  watcher then reports writes to that new name. oam's watcher is rooted at the path it was
  given, so it reports `rename` naming `a.txt` and sees nothing after the rename. A file watch
  also outlives a removal in oam and not in node: node's FSEvents (and inotify) watch ends when
  the watched file goes -- the re-creation and every later write report nothing (measured on
  macOS 2026-12-02, 5/5 runs, 10 s past the re-creation) -- while oam keeps watching the path
  and reports the re-creation and later writes. A file watch's renames and removals are
  otherwise node's (one `rename`, measured on macOS 2026-12-02). This is macOS-only: on Windows
  ReadDirectoryChangesW reports the watched file's rename once, naming the OLD path, and the
  watch stays rooted there, so node and oam agree exactly -- a write to the new name is silent
  and a write to the old name is reported (measured on win32-arm64 2026-12-02 under node
  v26.14.0 and oam 0.23.0, 5/5 runs each, deterministic; conformance case 693 asserts those
  three rows, and prints a fixed placeholder on macOS where the two runtimes answer
  differently).
- **macOS uses FSEvents for a file watch too.** libuv watches a single file with kqueue.
  Both name the file; FSEvents' latency and coalescing apply.
- **Deleting a watched directory on Windows.** node v22.22.2 reports `rename` with the
  directory's full `\\?\` path in a tight loop (66,878 events in one second, measured) until
  the watcher is closed, and an unref'd watcher on it then keeps the process alive. oam reports
  that `rename` once, after the deletion's own events; the watcher stays open, so a referenced
  one keeps the process alive until it is closed, as node's does, and an unref'd one does not.
  A watched file whose directory is deleted fails as node's does: `'error'` with `EPERM`
  (`EPERM: operation not permitted, watch`, `filename` null), and the watcher is closed.
- **A recursive watch on Windows reports no `change` for the directories above a changed
  entry.** For each event libuv resolves the entry's long name (`GetLongPathNameW`), which
  reads every directory on the path and updates their last-access times; its own
  ReadDirectoryChangesW filter includes last-access changes, so writing `s1\s2\deep.txt`
  under a recursive watch also reports `change` for `s1` and `s1\s2` (measured: the same
  watch through notify reports them only when the callback calls `GetLongPathNameW`). oam
  watches last-access changes too, but does not resolve long names, so it reports what the
  writes themselves changed. The same resolution is why libuv matches an 8.3 short name (next
  item).
- **A file watch on Windows matches the name exactly.** libuv compares the changed name with
  the watched file's case-insensitively and against its 8.3 short name; oam (`notify`)
  compares the path as given, so `fs.watch('README.MD')` on a file spelled `README.md` sees
  nothing.
- **One native thread per watcher on Windows and macOS** (the `notify` backend's event loop:
  ReadDirectoryChangesW's completion thread, an FSEvents run loop), where libuv shares the
  process's loop. Fine for a CLI's watchers; thousands of watchers cost thousands of threads.
  On Linux every watcher of a run shares one inotify instance and one reader thread, as
  libuv shares one instance per loop, so `fs.watch` on each directory of a large tree is
  bounded by `fs.inotify.max_user_watches` (`ENOSPC`, node's message), not by the 128
  instances a user may hold.
- **A recursive watch on Linux is native.** node v22.22.2 runs a JS watcher there, for
  `fs.watch` and `fs.promises.watch` alike (`internal/fs/recursive_watch`: an `fs.watch` per
  file and per directory, and a `statSync` per event); its `ref()` and `unref()` do nothing
  and return `undefined`, its `close()` emits `'close'` at once, and it reports a new
  directory's entries as `rename` events but not the first write to a file it has just seen
  made. oam watches each directory of the tree on the shared inotify instance: nested entries
  are named by their path under the root in both, but which events a burst of changes
  becomes differs (measured: writing a new `s1/s2/deep` is `rename` in node, `rename` then
  `change` in oam), and oam's watcher is node's ordinary `FSWatcher`.
- **A queue overflow** (ReadDirectoryChangesW's, inotify's `IN_Q_OVERFLOW`, an FSEvents
  drop) is reported as one `rename` with a `null` filename on every platform; libuv does so
  on Windows only. On Windows oam's backend reads the OS buffer on a thread of its own, so it
  overflows later than node's loop does: four writers creating and renaming 3,000 files
  each overflowed node's watcher (17,764 to 28,251 of 48,000 events, with 87 to 121 `null`
  filenames) and not oam's (all 48,000).
- **No `ignore` option.** node 26's `fs.watch` and `fs.promises.watch` take `ignore` (a glob
  string, a RegExp, a function, or an array of them, matched against each event's filename)
  and drop the events it matches; oam does not read it, so it reports every event and does not
  validate the option.

### Windows: `require` of a `\\?\` or `\\.\` spelling of a module loads it

node's `fs` and module loader hand the OS every path through `path.toNamespacedPath`:
resolved against the cwd (which normalises `.` / `..` and drops a trailing separator) and
prefixed with `\\?\`, which turns off Win32 path normalisation, so the OS does not strip
trailing dots and spaces and does not treat DOS device names as devices. (`readdir` alone
keeps one trailing separator, in both runtimes: conformance case 393.) oam does the same
(up to 0.17.1 it passed the path as given) in its `fs` ops, `require`, `import`, the main
entry, `oam.readTextFile` and native addon loading: `readFileSync("sub/")` fails `EISDIR`
`read`, `readFileSync("NUL")` and `statSync(".env.")` fail `ENOENT`,
`writeFileSync("g.txt.", ...)` creates `g.txt.`, and `require("./mod.js.")` fails
`MODULE_NOT_FOUND`, as in node v22.22.2 (conformance case 377).

`fs.realpathSync` and `fs.realpath` of such a path run node's component walk before asking
the OS, and fail as node's do (`EISDIR`, `lstat 'C:'`; #361, conformance case 542). One
corner is left. `require` of an absolute `\\?\C:\...`, `\\.\C:\...` or `//?/C:/...`
spelling of an existing module loads it on oam; node v22.22.2 fails `EISDIR` (`lstat 'C:'`,
or `lstat '\\.\C:'`), because its module loader's realpath is that same walk, which takes
the first component after the prefix for a directory to lstat. oam's loader resolves in
Rust; reproducing a failure of node's own there was not worth it.

### Windows: a stat of the paging file

The system holds `pagefile.sys`, `swapfile.sys`, `hiberfil.sys` and `DumpStack.log.tmp`
open with no sharing. node v22.22.2 fails `lstatSync`, `statSync`, `fs.promises.stat` and
`realpathSync` of them `EPERM` (`lstat` for realpath), and `existsSync` is `false`. oam's
`lstatSync` succeeds (std's stat falls back to a directory listing on the sharing
violation), so `existsSync` is `true`; its `statSync` and `fs.promises.stat` fail `EBUSY`,
and so do `realpathSync` and `fs.realpath` (`EBUSY, realpath`, the OS's error: node's
component walk, which oam runs for node's error, completes on oam's lstat). `accessSync`
is `EBUSY` in both. Measured on Windows 11 build 26200 arm64. libuv opens such a file,
meets the sharing violation and looks the name up in its directory instead
(fs__stat_directory); where node's `EPERM` comes from on that path was not pinned down,
so oam does not imitate it. An ordinary file another process holds with no sharing stats
alike in both. The e2e test `realpath_of_the_paging_file_fails_as_the_os_does` holds oam's
realpath to failing.

### Windows `fs.symlink(target, path, 'junction')` makes a directory symlink

node makes an NTFS junction. oam stores the same target node does (resolved against the
link's parent and namespaced, so `readlinkSync` gives the same absolute path) but makes a
directory symlink, because std has no junction call on stable Rust. The link works the same
way; the difference is that a symlink needs the create-symlink privilege (Developer Mode or
an elevated process), which a junction does not, so where that privilege is missing oam's
call fails `EPERM` and node's succeeds. Measured against v22.22.2 (conformance case 377).

### A module `import()` loads is evaluated inside the import -- FIXED, no longer a divergence (#397)

This entry used to record that oam evaluated a module `import()` loads synchronously, inside
its import hook, with the importer's frame on the stack, and checkpointed microtasks there: the
module's top level ran before the importer's next statement, its `process.nextTick` callbacks
ran before the importer's continuation (`micro | tick | after import` where node prints `micro
| after import | tick`), and a CommonJS importer's own promise jobs ran ahead of its ticks.
`import()` now runs node's loader chain (js/esm_loader.js, docs/design/dynamic-import.md): the
specifier is resolved inside the call and everything else happens in promise jobs, on the turns
node's do (conformance cases 480 and 481). What is left is when a CommonJS module the graph
imports runs, which entry 52 records.

While the module was evaluated inside the import, that also kept a fatal `queueMicrotask`
throw from ending the run where node does (#398): a microtask the imported module queued ran
in a checkpoint taken with the importer's frame on the stack, which oam could not stop at
the throw, so the rest of that checkpoint and the importer's continuation ran before the
report. That went with the evaluation. `queueMicrotask(() => { throw new Error("qm"); });
Promise.resolve().then(() => console.log("p-after"))` in a module loaded by `await
import()` or `import().then()` prints only the report under both runtimes, exit 1 (measured
2026-11-10 on Windows, oam 0.19.5 against node v22.22.2; on 2026-10-16 oam printed
`p-after` and the importer's next line first). A module the entry imports statically never
was affected (conformance case 471).

An ES module's own top level orders ticks after its promise jobs, as node's does (#345,
conformance case 411). A `.js` file with no package.json "type" is decided by its syntax in
oam as in node (entry 7), and a `.ts` file with none always runs as an ES module in oam
(entry 24), where node decides it by its syntax too; for the order of a typeless file's
ticks oam decides as node does either way, by node's containsModuleSyntax test: an import or export
(`export {}` too), a top-level await, `import.meta`, or a top-level declaration of a name
CommonJS's wrapper owns make it an ES module's, none a CommonJS file's (ticks first, a
top-level throw an `'uncaughtException'`). For TypeScript the test sees the code oam runs, which
drops an import whose every name is a type, where node's stripping keeps it as
`import {} from ...`: such a file with no other module syntax gets CommonJS's order in oam and
an ES module's in node. Under `oam test`, though, a test file's `test()` bodies run after the
file's top-level `process.nextTick` callbacks; under `node --test` they run after its promise
jobs but before its ticks. oam runs the registered tests once the file's module has run and its
event loop has drained.

### `fs.cpSync` where node's C++ fails by its platform's std::filesystem

`fs.cpSync` of a directory with no `filter` runs in node's C++ (`CpSyncCopyDir`), over
std::filesystem. Four of its failures come out of the C++ library rather than node, so they
differ by platform. oam fails each as node does on Linux (libstdc++), on every platform:

- **`errorOnExist` with a file already there** (`force: false`). On Linux, a plain Error,
  `ERR_FS_CP_EEXIST` `[ERR_FS_CP_EEXIST]: Target already exists: cp returned EEXIST (<path>
  already exists)`. On Windows, node's check for `EEXIST` misses MSVC's
  `ERROR_FILE_EXISTS` (80), so it throws `errno` 80 with an empty `code` and the message
  `, The file exists. '<dir>'`.
- **A file copied where a directory is.** On Linux `ENOTSUP, Operation not supported '<dir>'`.
  On Windows `EIO, Access is denied. '<dir>'`.
- **A file already there that is the same file** (a hard link to the source). On Linux
  `ERR_FS_CP_EEXIST`, as for `errorOnExist`, whatever `force` says. On Windows MSVC reports a
  sharing violation, `EPIPE` 32 `The process cannot access the file because it is being used
  by another process.`, or with `errorOnExist` the errno-80 error above.
- **A directory copied where a file is.** node does not catch std::filesystem's exception
  and the process aborts (`SIGABRT` on Linux, `0xC0000409` on Windows). oam fails
  `EEXIST, File exists '<path>'` (`syscall` `cp`), the shape of node's other
  std::filesystem failures. So does a junction (Windows) that leads back into the tree it is
  in: node's C++ follows it until the path is too long, and aborts; oam fails `ELOOP`.

The texts of oam's other std::filesystem-shaped failures in that copy (a link that
cannot be made, a directory below the top that cannot be created) are glibc's `strerror`,
which is what node prints on Linux; on Windows node prints the system's message. The one
exception is the destination itself when it cannot be created (`create_directories`): on
Windows oam fails as node does there (#360, conformance cases 532 and 535) -- a file in the
way is `errno` 183, an empty `code` and `, Cannot create a file when that file already exists.
'<path>'`, a directory that may not be written in `errno` 5, `EIO`, `Access is denied.`, a
missing drive or a name too long `errno` 3, `ESRCH`, `The system cannot find the path
specified.`, and a name with a character Windows does not allow `errno` 123, `ENOPROTOOPT`,
`The filename, directory name, or volume label syntax is incorrect.` (a missing drive wins
over a bad name below it). mkdir reports those last two as one `ENOENT`, so oam tells them
apart by the drive root and the names in the path. Any other failure of it is Linux-shaped. All of them have node's key order (`errno`,
`code`, `path`, `syscall`). Measured against v22.22.2 on Windows and Linux; macOS (libc++)
is not measured. cp's and
`fs.promises.cp`'s copies, and cpSync with a `filter`, are node's JS and match it
(conformance case 410), except where a deep tree runs out of JS stack: oam's frames differ
from node's, so a 1500-deep chain that throws `RangeError` in node's filter walk copies in
oam's (see "Where deep JS recursion runs out" in the narrowed-surfaces table).

### File streams through `options.fs`: what still differs

`fs.ReadStream` and `fs.WriteStream` open, read, write, writev, fsync and close through
`options.fs`, or the live `fs.*`, as node's do, with node's arguments and node's checks of
`options.fs` (#356, conformance cases 530, 531 and 533). What is left is the timing of oam's
own callback forms when such a stream calls them: oam's `fs.write` (and `fs.writev`) writes
synchronously and calls back on a `process.nextTick`, where node's calls back from the thread
pool, on a later turn of the event loop. So a stream whose `options.fs.write` forwards to
`fs.write` has its write land sooner than node's, and batches what is written meanwhile
differently. Measured on v22.22.2, Windows 11: `write("one")` before `'ready'`, then
`cork()`, `write("two")`, `write("three")`, `uncork()`, `end("!")` after `'ready'` -- node
writes `one`, then one writev of `two`, `three` and `!`; oam writes `one`, a writev of `two`
and `three`, then `!`. The bytes in the file and `bytesWritten` are the same. A stream left
on oam's own `fs` functions (the default) does not call them: it uses the natives behind
them directly.

### `fs.realpath` under `--permission` — oam is stricter

Measured against Node v22.22.2: with `--permission` and no grants, node allows
`fs.realpathSync()` on any path, including absolute paths outside the cwd. Every other
path-based `fs` op it denies. oam requires a read grant for `realpath` like the rest of
the read family — a sandbox that answers "does this path exist, and where does it
resolve to" is leaking the thing the sandbox is for. This is the one place oam is
deliberately *tighter* than node's permission model, so code that relies on node's
carve-out needs `--allow-fs-read` for that path on oam.

### `stream/iter` and `--experimental-stream-iter` are not implemented

Node v26 ships an experimental iterator-based streams API, `node:stream/iter`, behind
`--experimental-stream-iter` (about 260 KB of `lib/internal/streams/iter/*`). oam does not
implement it and does not accept the flag. Without the flag oam answers as node does:
`node:stream/iter` is not a builtin (`isBuiltin` is false and `require` throws -- with
`MODULE_NOT_FOUND`, "No such built-in module: node:stream/iter", the message node's
`ERR_UNKNOWN_BUILTIN_MODULE` carries, while the `.code` stays `MODULE_NOT_FOUND` as node's
own CJS side reports), and the `Symbol.for('Stream.toAsyncStreamable')` method
every `Readable` carries throws `ERR_STREAM_ITER_MISSING_FLAG` (the vendored v26
`readable.js` asks `internal/options` for the flag, and oam's shim answers `false`). What
differs is the flag itself: `oam --experimental-stream-iter` is an unknown option, so the
`test-stream-iter-*` suite tests that pass it, and the halves of
`test-stream-iter-disabled.js` and `test-stream-iter-readable-interop-disabled.js` that
spawn with it, fail. Measured on v26.13.1.

### Builtin export names

A builtin's ESM named exports are its module object's own enumerable keys — oam derives
them in `cjs.rs::facade_with_prelude`, Node from `BuiltinModule`'s export keys. So a name
oam does not carry is **not** a lazy failure at the call site: `import { x } from
"node:fs"` fails at LINK time with `does not provide an export named 'x'`, and the whole
program dies before a line of it runs. A bundled CLI imports the union of everything its
dependency tree touches, so one absent name takes down a program that would never have
called it. (This is exactly how `statfsSync` — added to Node in v18.15 — killed a CLI on
oam that never called it.)

Per release platform, copied from each section's `counts` (and its `generatedAgainst`
Node) in [`conformance/surface-gaps.json`](../conformance/surface-gaps.json) on
2026-11-23. The windows section was regenerated on its host against the parity target,
Node v26.13.1; the linux and darwin sections were last regenerated on their hosts in #492,
against Node v22.23.5, and are to be regenerated against v26.13.1 on those hosts. **The
file wins over this table**: it is what the gate reads, and it moves with every name that
lands. Each section's `counts.missing` equals the number of names its lists hold.

| host | export names present | missing by name | in absent modules | modules absent |
|---|---|---|---|---|
| windows-aarch64 (Node v26.13.1) | 1620 / 1940 | 257 | 63 | 7 |
| linux-x64 (Node v22.23.5) | 1622 / 1888 | 256 | 10 | 4 |
| darwin-arm64 (Node v22.23.5) | 1619 / 1884 | 255 | 10 | 4 |

"Present" subtracts both columns: the per-name gaps *and* the export names living inside
the modules oam does not register at all (`sys`, which held 49 of them, is `util` under
its deprecated name since #368). Against Node v22.23.5 that is 10 names in 4 modules;
against v26.13.1 it is 63 names in 7, Node 26's `node:ffi`, `node:sea`, `node:sqlite`
and `node:test/reporters` among them (see the `node:sqlite`, `node:ffi`, `node:sea` row
above). The sections are not all recorded against the same Node, so the totals differ
both because Node's own surface does per platform and because it does per version. The
gate prints a note when a section's recorded Node does not match the one it is running
against, so a version bump does not get read as an oam regression.

Windows used to be the worst of the three by ~45 names, all of it `node:constants`:
Windows Node publishes a `WSA*` errno block with no POSIX counterpart, and oam published
none of it. oam now carries the Winsock names along with the rest of the host's errno
table (divergence 13 above), which closed 58 of those gaps. Against the same Node
(v22.23.5) Windows had the fewest missing names of the three, and outside `constants` the
three platforms had the *same* gaps, name for name — including `node:process`, whose
POSIX-only `getuid`/`setgid`/`initgroups` family oam implements in full. The windows
section's extra names today are Node 26's additions, not a Windows gap; the linux and
darwin sections pick them up when they are regenerated against v26.13.1.

Every absent name is enumerated in
[`conformance/surface-gaps.json`](../conformance/surface-gaps.json), which **gates**:
`cargo run -p xtask -- conformance` fails on a missing name that is not on the list, and
also on a listed name oam has since implemented, so the list can only shrink.

The file is keyed by platform, because Node's own surface is: `node:constants` publishes
the `WSA*` errnos on Windows and the POSIX signal set elsewhere, and `node:process` only
carries `getuid`/`setgid`/… on POSIX. `node scripts/gen-surface-gaps.mjs` rewrites **only
the section for the host it runs on** and leaves the others intact, so regenerating on
Linux cannot wipe the Windows baseline — run it on each release host and commit the
result. On a platform with no section yet the gate measures and reports but does not
gate, and says so loudly. It also refuses to record a section whose gap count has *grown*
unless you pass `--allow-regression`, since laundering a regression into "known debt" is
the one thing the ratchet exists to prevent.

Three modules are absent outright rather than partial: `inspector/promises`,
`wasi`, and `global:fetch.prototype` (`_stream_wrap` dropped off this list when node v26
removed it). The six `_http_*`
legacy names, `_tls_common` and `_tls_wrap` landed in 0.17.2 (divergence 49), with the few
names of node's own plumbing they still lack recorded per name.

The largest per-module gaps (counts from windows-aarch64), all tracked in that file:

| Module | Missing | Shape of the gap |
|---|---|---|
| `constants` | 46 win32 / 54 linux / 53 darwin | The legacy all-in-one table. Platform-conditional values — the `WSA*` block on Windows, `RTLD_*` on POSIX, plus `UV_DIRENT_*` and the `SSL_OP_*`/`ENGINE_METHOD_*` OpenSSL set everywhere. This module is the *entire* reason the ratchet is keyed by platform: a Windows-only baseline reports 16 phantom new gaps on Linux and 12 on darwin, every one of them here. `fs.constants` and `os.constants` are separately correct — see *Platform constant tables* above. |
| `dns/promises` | **0** | Closed after 0.19.2: `Resolver` and the 24 error-code constants (#453), then `resolveTlsa`, `get`/`setDefaultResultOrder` and `lookupService`. `node:dns` has no missing export names either. |
| `module` | 20 | The `Module._*` loader internals (`_load`, `_resolveFilename`, `_extensions`), `register`, `SourceMap`/`findSourceMap`. The compile-cache API landed in 0.19.1 (see *The compile cache is on by default* above). |
| `fs` | **0** | Closed in 0.9.1–0.9.2. Ownership and fd metadata (`chown`/`fchown`/`lchown`, `fchmod`/`lchmod`), durability (`fsync`/`fdatasync`), `ftruncate`, the `utimes`/`futimes`/`lutimes` family, `readv`/`writev`, `openAsBlob`, `statfs` and `glob`/`globSync` all landed. `node:fs` now has no missing export names on any platform, and `fs/promises` none since `watch` landed after 0.19.0. |
| `crypto` | 7 | The legacy class constructors `Cipher(iv)` and `Decipher(iv)`, `getCipherInfo`, `randomFill`, `setEngine`. `diffieHellman` landed for #489. |
| `stream/web` | 12 | The controller/reader/writer constructors and the queuing-strategy classes — the same constructors listed in the Web globals row above. |
| `v8` | 11 | `DefaultSerializer`/`DefaultDeserializer`, `GCProfiler`, `getCppHeapStatistics`, `isStringOneByteRepresentation`, `promiseHooks`, `queryObjects`, `setHeapSnapshotNearHeapLimit`, and Node 26's `setHeapProfileNearHeapLimit`, `startCpuProfile`, `startHeapProfile`. |
| `path` | 3 (one per of `path`, `path/posix`, `path/win32`) | `_makeLong` (a Windows long-path helper; not surfaced by `fs.glob`, which is in pure JS). |

---

## Known failures in the vendored suite

The failures behind the windows-aarch64 number against Node v26.13.1 (462/477
runnable), triaged honestly. Three are the entries marked `deliberate` in
`conformance/vendor/node/manifest.json`, whose `ratchet.maxDeliberate` caps the
count; they are expected to fail forever. The other twelve are Node 26
behavior oam does not have yet, each with its reason below. Per-platform
denominators differ because the harness skips POSIX-only tests on Windows —
see "POSIX-only gaps" below. The macOS and Linux receipts are still the v22.23.5
measurements until those hosts re-run the suite against v26.13.1.

| Test | Status |
|---|---|
| `test-process-versions.js` | **Deliberate.** Divergence 1 above — oam will not publish version strings for libraries it does not contain. This test is expected to fail forever. It genuinely runs: the `deps/acorn` and `deps/undici` package.json fixtures are vendored verbatim from upstream v26.13.1, real Node passes it (exit 0) from this tree, and oam fails at the key-set assertion — whose diff prints exactly the honest key set oam publishes instead. |
| `test-buffer-backing-arraybuffer.js` | **Deliberate.** Divergence 31 above — the test asserts the on-heap typed-array layout of V8 12-14 (`arrayBufferViewHasBuffer` false at lengths 0 and 48), and the V8 oam links, 15.0.245.89, has no such layout, so every view has a buffer and the op answers true. Real Node v26.13.1 (V8 14.6.202.34) reproduces the expected table and exits 0 from this tree, as v22.22.2 (V8 12.4.254.21) did; oam fails at the first case. The op is a faithful wrapper over `v8::ArrayBufferView::has_buffer()` — it is the expectation that expired, not the implementation. |
| `test-process-binding-internalbinding-allowlist.js` | **Deliberate.** On v26.13.1 the test asserts 19 legacy `process.binding` names truthy unconditionally, plus `icu` (`common.hasIntl` is true on oam). oam serves the ones it can back with the real implementation (`constants`, `util`, `tty_wrap.isTTY`) and throws for the rest — the first, `buffer`, already throws — which are mostly libuv handle classes (`TCP`, `UDP`, `Pipe`, `JSStream`, `FSEvent`) it has nothing behind. Returning `{}` would claim them, and would send a package that feature-detects `process.binding('tcp_wrap')` past its fallback branch into a `TypeError` of its own. |

The twelve that are not deliberate:

| Test | Why it fails |
|---|---|
| `test-process-timeout.js`, `test-process-timeout-blocked.js` | `--process-timeout` exits on time with node's exit code, but prints no report of what the main thread or a blocked worker was doing (divergence 68). |
| `test-timers-async-store-leak.js` | Runs under `--no-async-context-frame`, which oam refuses: `AsyncLocalStorage` has one implementation (divergence 67). |
| `test-util-getcallsites-sourcemap.js` | The `--enable-source-maps` flag is accepted now, but `module.getSourceMapsSupport()` is absent and the remap-through-a-declared-map half (`getCallSites({ sourceMap: true })`) returns generated positions (divergence 25). |
| `test-stream-iter-disabled.js`, `test-stream-iter-readable-interop-disabled.js` | Both assert the behavior of `node:stream/iter` with its flag off, including that `--experimental-stream-iter` makes `require('node:stream/iter')` succeed; oam has no `node:stream/iter` at all and does not accept the flag, so the flagged `require` still fails (divergence: the `stream/iter` row above). |
| `test-util-debounce.js`, `test-util-throttle.js` | The `util` functions behave as node's; the tests also watch `async_hooks` for the `Timeout` resource each call creates, and oam's `async_hooks.createHook` fires `init` for `TickObject` only (the `async_hooks` row above). |
| `test-util-throttle-timing.js` | Drives time with `node:test`'s `mock.timers`, which oam's `node:test` does not have. |
| `test-util-convert-signal-to-exit-code.mjs` | The `util` part passes; the test then kills a child it spawned, and the killed child's `stdout` never emits `'end'` on oam. A `child_process` bug, open. |
| `test-stream-finished.js` | Times out in its http block: a paused client `IncomingMessage` never notices the server destroying its socket, so `finished()` never calls back. An http client bug, open. |
| `test-stream-pipeline.js` | Fails in its v26 http block: for a GET whose body is unframed, oam's server response emits `'finish'` where node's never does. An http server bug, open. |

`test-process-dlopen-error-message-crash.js` is not in this table because it is
**unrunnable, not a failure.** The test's actual assertion — that a
`%s`-bearing filename is never passed to a format function — passes in oam. It
then calls `fs.accessSync('test/addons/not-a-binding')`, a compiled-addon
fixture the vendored subset does not ship, and dies there. Verified: real Node
v22.22.2 fails this test identically from the same vendored tree.

Both `test-stream-iter-disabled.js` and
`test-stream-iter-readable-interop-disabled.js` are in the table now: since oam
carries node's unknown-builtin sentence, child 1's `assert.match` on that
sentence passes and the parent's rejection reports whichever sibling's
assertion fires -- stably the flagged child's `strictEqual(code, 0)` (12/12
measured runs each), because the flagged child fails first at the `Promise.all`
barrier. The Input-dump ambiguity that once flipped the missing-module
classification (denominator 476 vs 477) is gone: the old oam text that
`missing_builtin` grepped for out of an AssertionError's Input no longer
exists in oam's output.

`test-stream-pipeline.js` sat in this table once before as a real bug (it hung
on a full-duplex echo against v22). That one is fixed -- the engine no longer
reaps a streamed request body when the response starts, and GET/HEAD writes
follow Node's dispatch-on-first-write shape (divergence 16) -- and the v22.23.5
run had `stream` at 100% on all three release platforms. The failure above is a
different block the v26.13.1 copy of the test added.

### POSIX-only gaps (measured 2026-08-04)

The Windows number is not the whole story, and this is the honest rest of
it. A cross-platform sweep on the real release hosts that morning measured
**392 passing on macos-aarch64 (of 408 runnable) and 392 on linux-x86_64
(of 409)** versus 400/401 on windows-aarch64. (Those are the figures of that
day, kept as the record of the gap; the current per-host pass floors are in
`conformance/vendor/node/manifest.json` under `ratchet.minPassByHost`.) The
denominators differ
because Windows skips POSIX-only tests the other hosts actually run, and
that is where every extra failure sat — all in `process`, `path`, and
`url`, none in `stream`, `http`, or `buffer`.

**Closed the same day** (verified on macos-aarch64; the Windows number is
unchanged because these tests never ran there):

- **`path.resolve` on POSIX.** Node's path module reads `process.cwd()` —
  the patchable JS function — and oam went straight to an internal syscall,
  so a program that overrides `process.cwd` (Node's own suite does, to prove
  `resolve()` degrades to `'.'` when the cwd is unavailable) saw its
  override ignored. Both the posix and win32 resolvers now read it.
- **`url.fileURLToPath`.** Three bugs: the Node v22 `{ windows }` option was
  missing entirely; encoded `%5C` was rejected on POSIX, where a backslash
  is a **legal filename character**, making `file:///foo%5Cbar` — a real,
  addressable file — unopenable; and a URL with a host silently dropped it
  instead of throwing `ERR_INVALID_FILE_URL_HOST`, returning a path that
  pointed somewhere else.
- **The whole uid/gid family** (`uid-gid`, `euid-egid`, `getgroups`,
  `setgroups`, `initgroups`). These were stubs: `getuid()` returned a
  hardcoded `0`, **claiming the process was root** — false, and load-bearing,
  since real code branches on `getuid() === 0`. They are real syscalls now,
  and the setters validate arguments exactly as Node does (including naming
  the offending index in `groups[N]`) instead of accepting anything.
- **`process.env.TZ`.** Assigning it changed a string in a JS object and
  nothing else, so every `Date` kept the zone the process started in.
  Writes now run `tzset(3)` and notify V8 to re-detect, matching Node.
  (Windows uses a different TZ format; Node skips its own test there, and
  so does this.)
- **`O_NOATIME`** is now present on Linux and absent everywhere else.

**Closed in a second pass:**

- **`process.execve` is implemented** on POSIX (5 of its 6 tests passed that
  day; the sixth, `test-process-execve-abort`, passes since — below). It really
  does replace the process image:
  `'exit'` handlers do not run, open sockets are gone in the new image, and
  a failure reports the errno. Workers get `ERR_WORKER_UNSUPPORTED_OPERATION`
  and Windows keeps `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, both matching Node.
- **`removeAllListeners` now emits `'removeListener'`**, which it never did.
  That was not cosmetic: oam disarms its signal watchers on that event, so
  `process.removeAllListeners('SIGINT')` left the native watcher armed and
  the next SIGINT was caught and discarded — **the process became unkillable
  by it**. The apparent "flaky hang" was this plus a startup race: if the
  first signal beat the watcher being armed, the process died by default
  disposition and the test passed for the wrong reason.
- **Removing the last listener for a signal restores the OS default.** tokio's
  signal registration is a one-time global with no way back to `SIG_DFL`, so
  the watcher task now stays alive but dormant and reproduces the default
  itself (restore + re-raise) when no listener remains.

- **`process.execPath` is the resolved binary path**, not `argv[0]`. Launched
  through a symlink, Node reports the symlink's target and keeps the invoked
  name in `process.argv0`; oam returned `argv[0]` for both.

With those — and the harness change that stopped excluding flagged tests
oam can run — the POSIX hosts finished the day at **420/423 (99.3%) on
macos-aarch64 and 421/424 (99.3%) on linux-x86_64**, from 392 each that
morning, against denominators ~15 larger. Every remaining failure on both is
deliberate or architectural; neither platform has a known open correctness
bug in the suite.

**Closed since:**

- **`test-process-execve-abort` now passes, without fabricating anything.**
  It was a deliberate non-pass while every oam builtin frame rendered as
  `<anonymous>`: the test wants the stack to contain
  `execve (node:internal/process/per_thread`, and inventing that frame would
  have pointed readers at a file that did not exist. The fix was to make the
  frame TRUE instead — builtins are compiled with real script origins, and
  execve moved into a module genuinely named `internal/process/per_thread`
  (js/internal/process/per_thread.js). The trace now resolves to a module that
  is really in the builtin registry, at the line the throw is really on.

These were gaps to close, not documented behavior, and they are recorded here
because the alternative — quoting the Windows figure and staying quiet about
two platforms measuring 392 — would have made the headline number mean less
than it claimed.

---

## Unverified — needs checking

Listed so they are filed rather than forgotten. Each is a suspicion backed by a source
comment, **not** something measured. Do not rely on either the claim or its negation.

- **`net.Socket` read-side state.** oam's socket reads in flowing mode unless a
  `'readable'` listener switches it to paused mode (`read()` hands out what is buffered,
  `'end'` follows the last null), and once the last `'readable'` listener goes, data is
  held until `resume()` or a `'data'` listener, as Node's `readableFlowing` null does
  (case 125). A socket nobody reads still emits `'data'` into the void where Node's would
  buffer, and `_readableState.length` is `0` except in paused mode. A socket `pause()`d holds
  what a read already under way brings until `resume()`, as Node's (a server's socket paused
  in its `'connection'` listener included, `conformance/cases/288-net-paused-accepted-socket.mjs`;
  up to 0.17.1 that first chunk was emitted while paused); it then reads no further, where
  Node's goes on reading into its buffer up to the high-water mark.
- **`end()` then `resetAndDestroy()` on a socket still looking up its host.** oam resets at
  connect, before the end()'s shutdown goes out, as Node does on macOS and Windows
  (`conformance/cases/297-net-end-then-reset-while-looking-up.mjs`). Node on Linux issues the
  shutdown first, refuses the reset with `EINVAL`, and its client then never emits `'close'`
  (measured on v22.22.2 and v22.23.2, whatever answers the lookup); oam keeps the macOS and
  Windows order there too, and the case does not run on Linux.
- **A reset that arrives before Node's connect callback, on Linux.** A loopback connect
  completes in the connect() call there, and libuv reports it a loop turn later, reading
  `SO_ERROR` then: a server that resets in its `'connection'` listener, or on the first bytes
  of the request, has reset by then, and Node's client fails with `connect ECONNRESET
  <address>:<port>` (syscall `connect`). oam reports the same reset at the first read (`read
  ECONNRESET`, syscall `read`), as Node does on macOS and Windows; the error code is the same
  (`conformance/cases/254-http-reset-and-destroy.mjs` compares only the code on Linux).
- **A Windows resolver failure with `WSANO_DATA`** is reported as `ENOTFOUND` (errno
  `-3008`), the row `WSAHOST_NOT_FOUND` uses. libuv's table has no row for it, so its generic
  translation would say `ENOENT` (`-4058`); the code could not be triggered on the dev box to
  see what Node shows. _(source: `crates/oam_core/src/net_connect.rs` `classify_resolve`)_
- **`fs.mkdtemp` on Linux and macOS.** Derived from libuv, glibc and node source, not run:
  an async failure names the last name mkdtemp(3) tried (`mkdtemp 'nope/x-AbC123'`) where
  Windows names the template, and the sync one names the template everywhere. On macOS,
  Darwin's mkdtemp(3) replaces the template's whole trailing run of X's, not the last six,
  and oam does the same there: `mkdtempSync("aX")` makes `a` plus seven random characters
  (on Windows and Linux `aX` plus six), and an empty prefix's five-X template is filled
  rather than refused `EINVAL`. That is read from Darwin's Libc `_gettemp` and node's own fs
  docs, not yet run on a Mac; cases 302 (empty prefix) and 303 (a prefix of X's) check it
  against node the next time conformance runs on darwin.
- **`oam run --record` / `--replay`** may not capture `crypto.getRandomValues` /
  `randomUUID`, or wall-clock reads inside timer callbacks.


---

## Reporting something that is not on this list

If oam behaves differently from Node and it is not documented here, that is a bug. File it
publicly with the oam version (`oam --version`), the platform, and a script that runs on
both runtimes — a Node-vs-oam diff is the fastest thing to triage.

The exception is anything with a security consequence: those go through GitHub's private
vulnerability reporting, per [SECURITY.md](../SECURITY.md). A compat divergence with no
security consequence is an ordinary bug; file it in the open.
