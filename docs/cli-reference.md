# CLI and environment reference

`oam --help` and `oam <command> --help` are authoritative. This page is the
overview, plus the environment variables, which `--help` does not list.

## Commands

| Command | What it does |
|---|---|
| `oam run <file>` | Run a JS/TS file. TypeScript runs with its types stripped and unchecked, as in node. `--check=warn` checks it concurrently and reports after the program ends; `--check=block` checks it first and refuses to run on a type error. |
| `oam test` | Run `*.test.*` / `*.spec.*` / `*_test.*`, each file in a fresh isolate. Import `oam:test`. Does not block on types. |
| `oam repl` | Interactive typed REPL. Also the default with no subcommand. |
| `oam check` | Type-check a file or project with tsgo (TypeScript 7 native). |
| `oam daemon` | Inspect or stop the per-project type-check daemon. |
| `oam mcp` | Serve oam's introspection to coding agents over MCP (stdio). E.g. `claude mcp add oam -- oam mcp`. |
| `oam serve <file>` | `oam run` with `PORT`/`HOST` set from `--port`/`--host`. |
| `oam install` | Install from the lockfile. Resolves and writes the lockfile first when it is missing or no longer matches `package.json` (a dependency added, removed, or its range changed), then installs from it. A version already pinned that still satisfies its range keeps its version, so making a lockfile current does not churn what it did not have to; a lockfile that is already current means no network work at all. `--registry` overrides the default registry. |
| `oam install --frozen-lockfile` | The CI mode: require the lockfile to exist and match `package.json`, and refuse to resolve or write it. A missing lockfile is `OAM-PKG0019`; a stale one is `OAM-PKG0020`, and the message names the difference. |
| `oam ci` | `oam install --frozen-lockfile` spelled the npm way: install exactly the committed lockfile and never resolve or rewrite it. Takes `--precompile`, `--allow-scripts`, `--strict-scripts` and `--registry`, and reports the same diagnostics as the frozen install. |
| `oam install --allow-scripts=<pkg[,pkg...]>` | Allow lifecycle scripts for the named packages for THIS invocation only, unioned with the trust list. No trust file is written. Repeatable; package names (`esbuild`, `@scope/pkg`). `--strict-scripts` (or `OAM_STRICT_SCRIPTS=1`) fails the install when any package's scripts are skipped (every `OAM-PKG0007`: untrusted, identity mismatch, `OAM_IGNORE_SCRIPTS`, malformed trust file) instead of warning and exiting 0. Also accepted by `oam add` and `oam update`. |
| `oam install --precompile` | `oam install`, plus transpile the TypeScript shipped inside installed packages into `node_modules/.oam/precompile/` so the first run pays no transpile cost. Walks every package in the lockfile — a warm (already-installed) tree is populated or refreshed too, and entries invalidate automatically when a package's source, oam's transpiler, or the effective JSX settings change. |
| `oam remove <pkg>...` | Remove packages from `package.json` and the lockfile, then reconcile `node_modules`. Drops each name from every dependency section, prunes the packages nothing depends on any more **without re-hoisting** (as npm does), and recomputes the `dev` / `optional` / `devOptional` / `peer` flags. `--no-install` edits the two documents only; `--dry-run` reports without writing. A name that is not a dependency is a warning, not a failure. Refused, with nothing changed, for a workspace or a `file:` link dependency. Writes are atomic and the lockfile is written before `package.json`, so an interrupted run is recoverable with `oam install`. |
| `oam add <pkg>...` | Add packages from the registry. Resolves each spec (`name`, `name@1.2.3`, `name@^1.2.0`, `name@next`), writes npm's `save-prefix` range into `package.json` (`^` by default; `--save-exact` for a bare version), rewrites the lockfile from the resolved tree, and installs. `-D` / `-O` / `--save-peer` choose the dependency map. A version already pinned in the lockfile that still satisfies its range is reused, so adding one package does not churn the rest. `--registry` overrides the default; `--no-install` and `--dry-run` behave as for `remove`. Registry packages only for now: git, remote-tarball and `file:` specs and `npm:` alias specs are refused by name (`OAM-PKG0015`), and a project whose `package.json` declares `workspaces` is refused by name (`OAM-PKG0012`). |
| `oam update [pkg...]` | Update packages to the newest version their ranges already allow. Re-resolves each named package -- or every package, when none is named -- to the best version allowed by `package.json` and by the packages that depend on it, rewrites the lockfile, and installs. A range is never crossed (`^1.2.0` moves from 1.2.3 to the newest 1.x, never to 2.x) and `package.json` is never edited; widen a range with `oam add <pkg>@<range>`. Optional peers (`peerDependenciesMeta: {optional: true}`) are never fetched on their own: one with no provider in the tree is skipped, one whose provider is already installed is linked to it, and a present but incompatible provider is given up on rather than failing the resolve (npm 11 exits `ERESOLVE` there). A package already at the newest version its range allows leaves the lockfile byte-identical. A name that is not a dependency is a warning, not a failure. `--registry` overrides the default; `--no-install` and `--dry-run` behave as for `remove`. A trusted package whose version moves is named before the install, since the trust list is keyed by name alone. To update the oam binary itself use `oam self-update`: `oam update` was that command's alias through v0.23.1, and `oam update --version` is now refused with a hint pointing there (`OAM-PKG0022`). |
| `oam trust` | Manage the trust list for package lifecycle scripts. |
| `oam compile <file>` | Embed a **pre-bundled** JS file into a standalone executable. Bundle it yourself first (esbuild/rollup); this does not bundle. |
| `oam self-update` | Update in place. Verifies the release's signed `RELEASE-MANIFEST` against the release keys built into oam (before v0.18.0: a pinned `SHA256SUMS` digest), then the binary against it. Refuses a downgrade unless `--version` names the tag. Through v0.23.1 `oam update` was a visible alias of this command; it is now the dependency-upgrade command, so `self-update` is the only spelling for updating the binary. |
| `oam cache info` / `oam cache clean` | Inspect or delete the caches oam keeps on disk: the V8 bytecode cache (see `OAM_CODE_CACHE` below), the transpile cache beside it (`OAM_TRANSPILE_CACHE`), and the package tarball cache (`OAM_TARBALL_CACHE`), and the ETag packument cache (`OAM_PACKUMENT_CACHE`). `info` prints each directory, entry count and total size; `clean` deletes all four (safe at any time -- each repopulates itself). |

Global: `--json` emits machine-readable ODIF JSONL on stderr instead of
pretty-printed errors — the form agents should consume. The envelope is
documented at <https://oamjs.org/docs/odif>, and every code it can carry at
<https://oamjs.org/docs/errors>.

### Registries and `.npmrc`

`oam add` / `oam install` / `oam update` read npm's `.npmrc` to choose a
registry and, for a private one, what credential to send. `--registry <url>`
overrides it outright. Honoured keys:

| Key | Effect |
|---|---|
| `registry=<url>` | The default registry (npm's public one when unset). |
| `@scope:registry=<url>` | That scope's own registry, e.g. `@acme:registry=https://npm.internal.example.com`. |
| `//host[:port]/path/:_authToken=<token>` | Sent as `Authorization: Bearer <token>`, but **only** to URLs under `//host/path/`. |
| `//host[:port]/path/:_auth=<base64>` | Sent as `Authorization: Basic <base64>`, npm's older spelling. |

Layering is npm's: the nearest `.npmrc` at or above the project directory
**wins over** the user file, and `${VAR}` in either file expands against the
environment. On Unix the user file is `$XDG_CONFIG_HOME/npm/npmrc` (when that
variable names an absolute path) first, else `~/.npmrc` -- an oam addition:
npm itself ignores `XDG_CONFIG_HOME`. On Windows (like npm) it is
`~/.npmrc`, with the home directory from `HOME` then `USERPROFILE`. There is no
default form: npm has no `${VAR-default}`, an unset `${VAR}` stays the literal
text `${VAR}` rather than becoming empty, and `${VAR?}` is the blank fallback.

A credential is scoped to a **URL prefix**, never to the registry in general:
a token for `npm.internal.example.com` is not sent to `registry.npmjs.org`, and
a scope's registry does not inherit the default registry's token — the two
leaks that "attach the registry's token" would cause. The **longest** matching
prefix wins, and a prefix must end at a `/`, so `//host/team/` does not match
`//host/team-other/`. A registry that redirects a request to another host does
not take the `Authorization` header with it (reqwest strips it on a
host/port/scheme change).

Not honoured, and reported by name in an `OAM-PKG0023` warning so a request
never goes out silently misconfigured: `proxy`, `https-proxy`, `noproxy`,
`strict-ssl`, `always-auth`, `cafile`, `ca`, `cert`, `key`, `username`,
`_password`, and the `fetch-retries*` knobs. A registry that needs one of them
answers 401/403 rather than being reached. The same `OAM-PKG0023` warning is
raised when the USER `~/.npmrc` sets `registry` or `@scope:registry` to a value
that is not a usable registry URL: that entry is skipped (the request falls
back to the default registry) and the warning names the key.

A value the PROJECT `.npmrc` gets wrong is an error, not a warning:
`OAM-PKG0025` fails the command, nothing is written and no request is sent, so
a typo'd `registry=` cannot quietly send the request (and no credential) to
the public registry. The same code covers a credential key (`_authToken` /
`_auth`) with no `//host/` scope.

One spec family the resolver does not model is warned rather than fatal: when
a transitive dependency asks for one (a git repository, a remote tarball, a
`file:` path, or an `npm:` alias), oam names the requester and the spec in an
`OAM-PKG0024` warning and leaves that dependency out of the lockfile. At the
top level the same shapes (including an `npm:` alias, which `oam add` also
refuses by name) are refused outright with `OAM-PKG0015`, or `OAM-PKG0012`
for a project that declares `workspaces`, and nothing is changed.

Every check -- `oam check`, and the one `oam run --check=warn` or
`--check=block` makes -- also sees oam's own declarations for the `oam:` modules
(`oam:mcp`, `oam:test`, `oam:ai`, `oam:permissions`) and the `oam` global.
Nothing to install and no `tsconfig.json` edit: for a project they arrive
through a generated config that `extends` yours, so your `compilerOptions`,
`include`, `paths`, `types` and `references` still decide what is checked
and how. That config is written under `node_modules/.oam/ts-decls/` at
your project's nearest `node_modules` (the directory oam's `--precompile`
output already lives in, gitignored there), because TypeScript resolves a
`types` entry from the root config's directory and that has to be where
your own `@types` are. It goes under oam's own cache dir only when there
is no `node_modules` at or above the project, or that directory cannot be
written; a project that names a package in `types` is then checked against
its own tsconfig alone, with TS2307 on `oam:` imports, and `OAM_DEBUG=1`
says so. `${configDir}` in any config of the `extends` chain is honoured:
the generated config restates each key it affects with your project's own
directory substituted, so the program checked is the one
`tsgo -p tsconfig.json` builds; `OAM_DEBUG=1` lists the keys restated.
Node's own globals are a separate question -- `process`, `Buffer` and
friends still want `@types/node` in the project, because those are Node's
types to publish, not oam's. A project that carries its own ambient
`declare const oam` (hand-written, or copied from oam's demo before 0.14)
should drop it -- two declarations of one global are a redeclaration error.

## Node compatibility flags

oam accepts the Node flags it implements, so existing invocations keep working.
Notable ones:

These are runtime options: like node takes them before the script, oam takes
them **before the subcommand** — `oam --throw-deprecation run app.ts`. The
same flags are also accepted right after the subcommand, the `deno run
--flag` shape: `oam run --throw-deprecation app.ts` is the same run. `oam
--help` lists the whole set. `--inspect` / `--inspect-brk` are `run`/`serve`
options, as always. `--` after `run` still passes arguments to the script.
Without it, a flag or positional after `oam run <file>` is rejected as an
unexpected argument (and `oam run <file> --help` prints `run`'s own help);
the bare `oam <file> args` form hands them to the script, as node does. See
`docs/node-divergences.md`, entry 10.

| Flag | Notes |
|---|---|
| `--permission` | Denies everything, then grants back with the `--allow-*` flags below. |
| `--allow-fs-read=<paths>` / `--allow-fs-write=<paths>` | `*` for everything, otherwise a comma-separated allow-list (Node v22 takes one path per flag; see `docs/node-divergences.md`, entry 4). Repeat the flag to add more paths. An entry ending in `/*` (or `\*` on Windows) grants the directory and everything under it, and `dir*` every path starting with `dir`, as in Node. Both take the list with `=`; neither has a bare form. |
| `--allow-net[=<hosts>]` / `--allow-env[=<names>]` | Bare grants everything; the `=` form takes a comma-separated allow-list, and a repeated flag adds to it. A net entry without a port (`example.com`) grants the host on every port; one with a port (`example.com:443`) grants that port alone, for raw sockets and HTTP clients alike (`https://example.com/` is port 443). |
| `--allow-child-process` | Spawning **and** `process.execve`, which replaces the image. |
| `--allow-worker` | Starting a `worker_threads` Worker or an `oam.fork()` isolate. Does **not** imply `--allow-child-process` — a child isolate inherits the parent's permissions, so it cannot spawn unless the parent could. |
| `--allow-addons` | Loading native addons. Enforced at `require()` of a `.node` file: without the grant the load throws `ERR_ACCESS_DENIED` carrying `permission: 'Addon'`, and `OAM_ENABLE_NATIVE_ADDONS=1` does **not** override it -- an environment variable cannot widen a permission the caller withheld. The two switches are independent and both must pass: this flag is the sandbox grant, the variable is the alpha opt-in. Requires a binary built with the `napi` cargo feature (the default); a build without it rejects the flag at startup rather than granting a permission it cannot honour. |
| `--experimental-vm-modules` | Enables `vm.SourceTextModule`. |
| `--expose-internals` | Resolves `internal/*` from the builtin registry. |
| `--expose-gc`, `--no-warnings`, `--no-deprecation`, `--pending-deprecation` | As in Node, `--pending-deprecation` included: `process.binding()` emits its once-per-process `[DEP0111] DeprecationWarning` ("process.binding() is deprecated. Please use public APIs instead."), and a `NODE_OPTIONS`- or `execArgv`-supplied flag reaches a Worker's own environment. |
| `--enable-source-maps`, `--no-enable-source-maps` | Accepted before the subcommand, after `run` and in `NODE_OPTIONS`, and reflected in `process.execArgv` as spelled (`--enable-source-maps=false` included, which node treats as the flag). Neither switches anything: oam's source-position remap of transpiled files is always on (see `docs/node-divergences.md`, entry 25). |
| `--process-timeout=<n>ms\|s\|m\|h` | Ends a process still running after the deadline (exit 124, node's line on stderr). Reflected in `process.execArgv` as spelled and in argv order (`--process-timeout=30s` as one token, `--process-timeout 30s` as two, repeats all listed), so a `fork()` child inherits it; refused in `NODE_OPTIONS` and in a Worker's `execArgv` as node refuses it. No report of what was running -- see `docs/node-divergences.md`, entry 68. |
| `--throw-deprecation` | As in Node: `process.throwDeprecation` is set (read-only), so a deprecation warning is thrown on the next tick as an uncaught exception instead of printed; `--no-deprecation` still silences it. Also read from `NODE_OPTIONS`, and a `Worker`'s own `execArgv` carries it. |
| `--trace-warnings`, `--trace-deprecation` | As in Node: the default warning printer writes the warning's stack, for every warning or for deprecations only, and sets `process.traceProcessWarnings` / `process.traceDeprecation`. Also read from `NODE_OPTIONS`. |
| `--tls-min-v1.0`, `--tls-min-v1.1`, `--tls-min-v1.2`, `--tls-min-v1.3`, `--tls-max-v1.2`, `--tls-max-v1.3` | As in Node: the initial `tls.DEFAULT_MIN_VERSION` / `DEFAULT_MAX_VERSION`, so the default version range of every TLS connection and server (`NODE_OPTIONS` takes them too, several resolve in Node's precedence, and `--tls-min-v1.3` with `--tls-max-v1.2` is refused at startup with exit 9, as Node refuses it). A floor below TLS 1.2 is accepted and raised to 1.2, which is what Node negotiates too -- see `docs/node-divergences.md`, entry 34. |
| `--env-file=<path>`, `--env-file-if-exists=<path>` | As in Node, a missing file included (`<exe>: <path>: not found`, exit 9; `<path> not found. Continuing without it.` for the `-if-exists` form). A file that is there but does not load (a directory, one that cannot be read) is reported with the error's own message instead of Node's `not found` / `invalid format`, and the `-if-exists` form continues past it, where Node exits 9 on a directory (measured on v22.22.2, Windows). Both are listed in `process.execArgv`, in the `=` spelling. |
| `--v8-pool-size=<n>` | As in Node: the number of V8 platform worker threads (concurrent GC and background compilation). Default 4, capped at one per core but one; `0` (or anything below 1) sizes it from the core count. Also read from `NODE_OPTIONS`, reflected in `process.execArgv` (so a `fork()` child inherits it), and wins over `OAM_V8_POOL_SIZE`. |
| `--max-old-space-size=N` | The V8 heap cap in megabytes, the same cap `OAM_MAX_HEAP_MB` sets (see Environment variables below). Accepted on the command line and in `NODE_OPTIONS`, both `--max-old-space-size=N` and `--max-old-space-size N` forms. Precedence: argv, then `NODE_OPTIONS`, then `OAM_MAX_HEAP_MB`. A value that is not a whole number (`512m`, `abc`, `1.5`) or a missing value exits 9 with node's `illegal value for flag` message, from argv or `NODE_OPTIONS`; a negative value prints V8's out-of-bounds message and is ignored; `0` or an empty value means "use the default" and leaves `OAM_MAX_HEAP_MB` in force. The flag is not written into the environment, so a spawned child of `oam --max-old-space-size=N` does not inherit the cap (one set in `NODE_OPTIONS` reaches children through `NODE_OPTIONS`, as in node); the argv flag round-trips through `process.execArgv`, so a `fork()` child does. A value under 16 is raised to oam's 16 MB minimum, the smallest cap oam starts with comfortably; the OOM banner then says so. An OOM banner reads `set by --max-old-space-size` or `set by NODE_OPTIONS --max-old-space-size`. See [node-divergences.md section 5a](node-divergences.md#5a---max-old-space-size-and-oam_max_heap_mb). |
| `-e` / `--eval`, `-p` / `--print`, `-pe` | As in Node, including the bundled form. |

## Debugging

`oam run` and `oam serve` take the V8 Inspector flags, and so do executables
built by `oam compile`. `oam test`, `oam check` and `oam repl` do not, and
reject them rather than ignoring them.

| Flag | Notes |
|---|---|
| `--inspect[=[host:]port]` | Attach the V8 Inspector (Chrome DevTools Protocol) and run immediately. Default `127.0.0.1:9229`; a bare port binds loopback. |
| `--inspect-brk[=[host:]port]` | As `--inspect`, but execute nothing until a debugger attaches, then break on the first statement. Wins if both are given. |

One debugger at a time: a second concurrent client is refused with 503, and
reconnecting after the first disconnects is supported. CDP has no
authentication, so a non-loopback bind hands the process to the network.

A TypeScript entry is transpiled before V8 compiles it and oam attaches no
source map for the debugger, so the Sources panel shows generated JavaScript
with reflowed line numbers. Printed stack traces are mapped back to the `.ts`
line; the debugger is not. Full story:
<https://oamjs.org/docs/inspector>.

## Environment variables

### Runtime

| Variable | Effect |
|---|---|
| `OAM_ENABLE_NATIVE_ADDONS=1` | Enable N-API addon loading. **Off by default and alpha**: an addon compiled against `node.exe` can deadlock the OS loader inside oam, before any oam code runs, so the default is a clean throw that lets a package's JS fallback take over. This is the *runtime* switch; there is also a *compile-time* one — the `napi` cargo feature (on by default). A binary built `--no-default-features` has no N-API layer and no exported `napi_*` ABI at all, so `require()` of a `.node` throws `OAM-NATIVE0002` and this variable does nothing. |
| `OAM_MAX_HEAP_MB` | Cap the V8 heap, in megabytes. Set this (or `--max-old-space-size`) to match a container memory limit. Unset or empty, the cap is 75% of the container (cgroup) memory limit when that figure is at least 128 and under 8192 (a limit from about 171 MiB to about 10.7 GiB), else 8192. The 8192 default is a deliberate divergence from Node's 4096: oam targets the memory-hungry build and code-generation workloads, and the cap is per isolate, so a process running N workers can reach N times it -- set `OAM_MAX_HEAP_MB` to a per-isolate figure when running many at once. A cgroup limit smaller than that is not used -- oam needs room to start -- so under one, set the cap by hand: otherwise a program that grows to the limit is ended by the kernel (exit 137) with no `OAM-RT-OOM` line. There is always a cap: `0`, a negative or a non-numeric value is not "unlimited" -- it prints one warning on stderr and keeps the default. A value under 16 is raised to 16 (see [node-divergences.md section 5a](node-divergences.md#5a---max-old-space-size-and-oam_max_heap_mb)). Reaching the cap exits 134 with an `error[OAM-RT-OOM]` line naming the cap and where it came from; a container-derived cap's line says to raise it with `--max-old-space-size` or `OAM_MAX_HEAP_MB`. Node's `--max-old-space-size=N` flag sets the same cap and wins over this variable, which is then not read (see Node compatibility flags above). |
| `OAM_V8_POOL_SIZE` | The V8 worker-thread count when `--v8-pool-size` is not given; same values, except that a value that is not a whole integer prints one warning and keeps the default (the flag, as in Node, reads it as `0`). Default 4 (one per core but one on a smaller machine). Earlier releases started one per core but one in every process, which on a many-core box running many oam processes added up to hundreds of mostly idle threads; set `0` to get that back for a single large program that wants every core for GC. |
| `OAM_PRIORITY` | Lower this process's scheduling priority at startup: `normal`, `below_normal`, `idle` (alias `low`), or a number from 0 to 19 on Node's `os.setPriority` scale. Applied before any thread starts, and inherited by child processes (the variable itself is in their environment too, so every `oam` in a fork tree applies it). Lowering only: a process already started at that priority or lower (`start /low`, `nice`, an idle `oam` parent) is left where it is, so `normal` changes nothing unless the process started above normal; an unrecognized value prints one warning and is ignored. Meant for background work -- test suites, sidecars, hooks -- that should yield to interactive processes. |
| `OAM_ECOQOS=1` | Also `true` or `on`. Windows: opt the process into EcoQoS (execution-speed power throttling), so the scheduler favours efficiency cores and lower clocks for it. No effect elsewhere. |
| `OAM_MAX_BODY_BYTES` | Aggregate cap on queued HTTP request-body bytes across all in-flight requests (default 512MB). Past it, excess uploads are shed rather than buffered. Per-request backpressure is the first line of defence; this bounds the total once concurrency is high. |
| `OAM_CODE_CACHE` | V8 bytecode cache across runs. On by default; `0`, `off`, `false` or `no` turns it off entirely -- no consume, no produce, no write. Blobs live under `<cache dir>/bytecode`, content-addressed by source text + V8 build, so a stale blob is a miss, never a wrong hit. Housekeeping is automatic: at most once a day a run sweeps the directory on a background thread, deleting orphaned `.tmp` files older than 10 minutes, blobs not written in 30 days, and -- past the total-size cap (`OAM_CODE_CACHE_MAX_BYTES`, default 512 MiB) -- the oldest-written blobs until the rest fit. `oam cache info` prints the directory, entry count and total size; `oam cache clean` deletes it (safe at any time -- the next run recompiles and repopulates). |
| `OAM_CODE_CACHE_MAX_BYTES` | Total-size cap, in bytes, on the `.v8c` blobs the sweep keeps under one cache root (default 512 MiB). Past it the oldest-written blobs are removed until the total fits (with their `.seedrej` tombstones); the newest-written blob is always kept, even when it alone exceeds the cap. Blobs are never rewritten on a hit, so mtime is the write time. Unset, empty, `0` or non-numeric keeps the default. |
| `OAM_TRANSPILE_CACHE` | Transpile output cache across runs (TypeScript/TSX -> JS). On by default; `0`, `off`, `false` or `no` turns it off entirely -- no read, no write. Entries live under `<cache dir>/transpile`, content-addressed by source text + transpile settings, so a stale entry is a miss, never a wrong hit. Every filesystem failure is a silent miss: the fallback (transpile again) is always correct. Housekeeping matches the bytecode cache: at most once a day a run that stores an entry sweeps the directory on a background thread, deleting orphaned temp files older than 10 minutes and entries not written in 30 days; `oam cache clean` deletes the directory. |
| `OAM_TARBALL_CACHE` | Package tarball cache across runs (`oam install` / `add` / `update`). On by default; `0`, `off`, `false` or `no` turns it off entirely -- no read, no write. A downloaded tarball lives under `<cache dir>/tarballs`, named for the SRI `integrity` the lockfile records, percent-encoded into a single path component (a base64 `/` becomes `%2F`), so the name is a deterministic, injective encoding of the content address rather than the address itself: every read re-hashes the bytes against the `integrity` the caller passes and treats a mismatch as a miss, deleting the entry. A tarball without an `integrity` is never cached (there is nothing to key it by), and bytes are verified before they are stored. Housekeeping sweeps the `.tmp-<pid>-<seq>` files an interrupted write left behind, at most once per process. `oam cache info` reports it and `oam cache clean` deletes the directory; a cached tarball is a pure accelerator, so removing it only costs a future download. |
| `OAM_PACKUMENT_CACHE` | ETag packument cache across runs (`oam install` / `add` / `update`). On by default; `0`, `off`, `false` or `no` turns it off entirely -- no read, no write. A packument a registry served with an `ETag` is stored under `<cache dir>/packuments`, keyed by registry base URL + package name + Accept variant, and the next fetch sends `If-None-Match`: a `304 Not Modified` serves the stored document (no body), a changed `200` replaces it. A registry with a credential never uses the disk cache. Every filesystem failure is a silent miss; `oam cache info` reports it and `oam cache clean` removes it. |
| `OAM_CACHE_DIR` | Where oam keeps its caches (bytecode, transpile output, type-check daemon state). Default: `%LOCALAPPDATA%\oam` on Windows, `$XDG_CACHE_HOME/oam` or `~/.cache/oam` elsewhere; when none of those resolve (a scrubbed environment), the system temp dir -- never the working directory. An empty value counts as unset, and a relative one is taken against the directory oam was started in. |
| `OAM_IO_URING` | Opt into the Linux io_uring FS path with `1`, `true`, `on` or `yes`; any other value leaves it off. Off by default — it benchmarked as not a win. No effect elsewhere. |
| `OAM_GRAPH_PREFETCH` | Parallel prefetch of an ES module graph: the files a graph will load are read and prepared off the JS thread ahead of the loader reaching them. On by default; `0`, `off`, `false` or `no` restores the strictly serial load path. Read once at startup. |
| `OAM_EXPERIMENTAL_VM_MODULES` / `OAM_EXPOSE_INTERNALS` | Env equivalents of the flags above; set by the CLI, readable by the loader. |

### Type checking

| Variable | Effect |
|---|---|
| `OAM_TSGO` | Path to the tsgo binary. Without it, oam prefers the project's `node_modules/.bin/tsgo` (nearest, walking up), then PATH. |
| `OAM_TSGO_TIMEOUT_MS` | Wall-clock bound on one tsgo run (default 300000). A run past it is killed — whole process tree — and reported as `OAM-TS0006`. |
| `OAM_CHECK_WAIT_MS` | How long `oam run --check=warn` waits for the concurrent checker after the program exits (default 10000). |
| `OAM_DAEMON_IDLE_MS` | How long the type-check daemon stays warm before exiting. |
| `OAM_DEBUG` | `1` prints why a check fell back from the daemon to one-shot (normally swallowed by the never-worse-than-one-shot contract). |

### Install and update

| Variable | Effect |
|---|---|
| `OAM_VERSION` | Pin the version the installer fetches (e.g. `v0.8.0`). |
| `OAM_INSTALL_DIR` | Install target. Default `~/.oam/bin`, or `%LOCALAPPDATA%\oam\bin`. |
| `OAM_INSTALL_BASE` | Asset base URL, for a mirror or CDN. Default is GitHub Releases. Requires `OAM_VERSION`. |
| `OAM_INSECURE_SKIP_SIGNATURE` | `1` lets the installer put a `v0.18.0`+ release on a host with no usable `ssh-keygen`, without checking its signature. A bad signature still fails. |
| `OAM_SELF_UPDATE_URL` | Fetch the release files `oam self-update` installs from this base instead of GitHub Releases (needs `--version`). They must still carry a valid signature. When unset, `oam self-update` reads `OAM_INSTALL_BASE` the same way. |
| `OAM_GH_API` | GitHub API base, for GitHub Enterprise. |
| `OAM_SKIP_PATH_SHADOW` | `1` (exactly) lets the Windows installer (`install.ps1`) proceed when another `oam` earlier on `PATH` would still be the one that runs, with a loud warning instead of a refusal. The install does not take effect until `PATH` is reordered. |
| `GH_TOKEN` / `GITHUB_TOKEN` | Optional. The repo and its releases are public, so a normal install needs no token. The installer falls back to it only when the unauthenticated download fails -- for example a GitHub Enterprise mirror (`OAM_GH_API`) that requires auth. In a pipeline put it on `sh`, not on `curl`: `curl -fsSL … \| GH_TOKEN=… sh`. |
| `OAM_IGNORE_SCRIPTS` | Skip package lifecycle scripts during install. |
| `OAM_STRICT_SCRIPTS` | `1`, `true`, `on` or `yes`: fail the install when any package's lifecycle scripts are skipped (every `OAM-PKG0007`), instead of warning and exiting 0. Same as `--strict-scripts`; the diagnostic says strict mode is on. Gates `oam install` / `add` / `update`; `oam remove` has no `--strict-scripts` flag and ignores the variable, so a removal that was written is never turned into a failure by a skipped script of a surviving package. |
| `OAM_TRUST_FILE` | Absolute path to a JSON trust file (same `{ "packages": [...] }` schema as `trust.json`) read IN PLACE of the global and project-local trust files by `oam install` / `add` / `update` / `remove`. Nothing is written to it. Empty or relative values are ignored. A path that does not exist is reported as `OAM-PKG0007` (a warning normally, an error under `--strict-scripts` / `OAM_STRICT_SCRIPTS=1`), like an unreadable or malformed one. `oam trust add` / `remove` / `list` keep using the default files. |

### Diagnostics

| Variable | Effect |
|---|---|
| `OAM_NAPI_TRACE` | Trace N-API calls. |
| `OAM_CRASH_SELFTEST` | Set to `panic` (the only value read) to panic at startup, for testing the fatal reporter. |
| `OAM_CLUSTER_WORKER` | Set by oam when it forks a cluster worker; the worker reads it at startup and removes it from its environment (as Node does `NODE_UNIQUE_ID`). Not something you set yourself. |

Two names that look like runtime variables are not. `OAM_DEP_VERSIONS` and
`OAM_GIT_SHA` are read by the compiler while oam is being built, so setting
either when you run oam does nothing. `OAM_DEP_VERSIONS` is emitted by oam's
own build script from `Cargo.lock` and becomes the dependency entries of
`process.versions`. `OAM_GIT_SHA` is an optional input to the build: a build
whose environment sets it names that commit in the crash banner. No build
script sets it, so a binary built the ordinary way prints `unknown` there and
the version identifies the build.

## Related

- [why-oam.md](why-oam.md) — how oam compares to Node, Deno and Bun, and when to
  pick one of them instead.
- [node-divergences.md](node-divergences.md) — every place oam knowingly differs
  from Node, and why.
- [../BENCHMARKS.md](../BENCHMARKS.md) — numbers, and how to reproduce them.
- <https://oamjs.org/docs/inspector> -- debugging with `--inspect` /
  `--inspect-brk`, in full.
- <https://oamjs.org/docs/errors> -- every `OAM-*` diagnostic code, by family.
  Diagnostics link here themselves, anchored at the code.
- <https://oamjs.org/docs/odif> -- the ODIF envelope behind `--json`, field by
  field.
