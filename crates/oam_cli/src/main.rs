//! The `oam` CLI.
//!
//! M1 slice 1 surface: `oam run <file.{js,mjs,cjs,ts,mts,cts}>`. TypeScript
//! is transpiled (types stripped, enums lowered) before execution — strictly
//! more than Node's strip-only support, and typed where Bun is types-blind.
//! All failures render from ODIF diagnostics: `--json` emits the JSONL
//! source of truth, the pretty printer is a renderer over the same data.

mod self_update;

use clap::{Parser, Subcommand};
use oam_diagnostics::own_files::{self, Audience};
use oam_diagnostics::{Diagnostic, Origin, Severity};
use oam_loader::SourceKind;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "oam",
    version,
    about = "oam — the reliable TypeScript runtime for the AI era",
    // Issue #471: the node compatibility flags were only in the docs, so
    // nothing on the command line said they exist or where they go, and
    // people wrote `oam run --throw-deprecation x.ts` the way they would
    // write `deno run --flag`. Named here, with their position.
    after_help = NODE_FLAGS_HELP
)]
struct Cli {
    /// No subcommand drops into the typed REPL.
    #[command(subcommand)]
    command: Option<Command>,
    /// Emit machine-readable ODIF JSONL on stderr instead of pretty errors.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CheckMode {
    /// Check concurrently with execution; report after the program ends,
    /// waiting up to OAM_CHECK_WAIT_MS for the checker.
    Warn,
    /// Check BEFORE execution; type errors prevent the run (CI gate).
    Block,
    /// No type checking (default), as node runs TypeScript.
    Off,
}

#[derive(Subcommand)]
enum Command {
    /// Run a JavaScript or TypeScript file. TypeScript runs with its types
    /// stripped and unchecked, as node runs it; --check=warn or
    /// --check=block (or `oam check`) adds the type check.
    ///
    /// The node-style runtime flags (--throw-deprecation, --no-warnings,
    /// --dns-result-order, ...) work in BOTH positions: before the
    /// subcommand, the way node takes them before the script, or right
    /// after `run` (the `deno run --flag` shape) -- they are lifted to the
    /// front and parsed once. `--` still passes arguments to the script.
    Run {
        file: PathBuf,
        /// Type-check policy for TypeScript entries. Off by default: warn
        /// mode reports after the program ends, so a short run's exit
        /// waited for the checker -- seconds for a file with no tsconfig,
        /// whose check starts a fresh tsgo every time.
        #[arg(long, value_enum, default_value = "off")]
        check: CheckMode,
        /// Alias for --check=off.
        #[arg(long)]
        no_check: bool,
        /// Attach the V8 Inspector (Chrome DevTools Protocol). Optional
        /// value is `[host:]port` (default 127.0.0.1:9229), given with `=`.
        ///
        /// require_equals matches node (`node --inspect=9229`) and is load
        /// bearing: without it clap greedily takes the next argument as the
        /// value, so `oam run --inspect app.ts` consumed the FILE and failed
        /// with "the following required arguments were not provided: <FILE>".
        /// That is the first line of the published docs page.
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "127.0.0.1:9229", value_name = "[host:]port")]
        inspect: Option<String>,
        /// Like --inspect, but wait for a debugger to attach and break on the
        /// first line. Optional value is `[host:]port`.
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "127.0.0.1:9229", value_name = "[host:]port")]
        inspect_brk: Option<String>,
        /// Record all non-deterministic I/O to FILE (JSON Lines). Mutually
        /// exclusive with --replay.
        #[arg(long, value_name = "FILE", conflicts_with = "replay")]
        record: Option<PathBuf>,
        /// Replay non-deterministic I/O from a FILE previously captured with
        /// --record. Timers fire instantly; Math.random/Date.now return
        /// recorded values. Mutually exclusive with --record.
        #[arg(long, value_name = "FILE", conflicts_with = "record")]
        replay: Option<PathBuf>,
        /// Arguments passed to the script (process.argv) after `--`.
        #[arg(last = true)]
        script_args: Vec<String>,
    },
    /// Run tests (*.test.* / *.spec.* / *_test.* files; import 'oam:test').
    /// Each file runs in a fresh isolate. Type checking stays with `oam
    /// check` — the runner never blocks on types.
    Test {
        /// Files or directories to search (default: current directory).
        paths: Vec<PathBuf>,
        /// Run only tests whose full name matches (regex, else substring).
        #[arg(short = 't', long)]
        test_name_pattern: Option<String>,
    },
    /// Interactive typed REPL (also the default with no subcommand).
    Repl,
    /// Type-check a file or project with tsgo (TypeScript 7 native).
    Check {
        /// A .ts file or a directory; the nearest tsconfig.json upward wins.
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Skip the type-check daemon; run a one-shot check.
        #[arg(long)]
        no_daemon: bool,
    },
    /// Inspect or stop the per-project type-check daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Serve oam's introspection to coding agents over MCP (stdio transport).
    /// Register with e.g.: claude mcp add oam -- oam mcp
    Mcp,
    /// Start a server from a JS/TS entry file. Equivalent to `oam run`
    /// with `PORT` and `HOST` env vars set from `--port` / `--host`.
    Serve {
        file: PathBuf,
        /// Port to listen on (sets the PORT env var; default: an inherited
        /// PORT, else 3000).
        #[arg(short, long)]
        port: Option<u16>,
        /// Bind address (sets the HOST env var; default: an inherited HOST
        /// that is an IP address or `localhost`, else 0.0.0.0).
        #[arg(long)]
        host: Option<String>,
        /// Number of worker isolates for request dispatch. 0 = single-process
        /// (handler file runs directly). >0 = pool mode (handler file must
        /// export a default `(req, res) => ...` function).
        #[arg(short, long, default_value = "0")]
        workers: u16,
        /// Attach the V8 Inspector (Chrome DevTools Protocol). Optional
        /// value is `[host:]port` (default 127.0.0.1:9229).
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "127.0.0.1:9229", value_name = "[host:]port")]
        inspect: Option<String>,
        /// Like --inspect, but wait for a debugger to attach and break on the
        /// first line. Optional value is `[host:]port`.
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "127.0.0.1:9229", value_name = "[host:]port")]
        inspect_brk: Option<String>,
    },
    /// Install packages from the lockfile (npm ci equivalent).
    Install {
        /// Require the lockfile to be present and current; refuse to resolve or
        /// write it. This is the CI mode.
        ///
        /// Without it, `oam install` resolves and writes the lockfile when it is
        /// missing or no longer matches package.json, then installs from it. A
        /// dependency already pinned in the lockfile that still satisfies its
        /// range keeps its version, so making a lockfile current does not churn
        /// what it did not have to.
        #[arg(long)]
        frozen_lockfile: bool,
        /// Pre-compile TypeScript files in installed packages to .js at install
        /// time. Cached under node_modules/.oam/precompile/ for faster first run.
        #[arg(long, default_value = "false")]
        precompile: bool,
        /// Allow lifecycle scripts for these packages FOR THIS INSTALL ONLY,
        /// as a comma-separated list of package names (`esbuild`, `@scope/pkg`).
        /// Unioned with the trust list; no trust file is written. Repeatable.
        ///
        /// The alternative to `oam trust add <pkg>` when a caller (a tool
        /// installing a sidecar, say) may run a package's scripts without
        /// changing who is trusted on disk afterwards.
        #[arg(long, value_name = "PKG[,PKG...]", value_delimiter = ',', action = clap::ArgAction::Append)]
        allow_scripts: Vec<String>,
        /// Fail the install when any package's lifecycle scripts are skipped
        /// (an untrusted package, an identity mismatch, OAM_IGNORE_SCRIPTS, or
        /// an unparseable trust file -- every OAM-PKG0007), instead of warning
        /// and exiting 0. Same as OAM_STRICT_SCRIPTS=1.
        #[arg(long)]
        strict_scripts: bool,
        /// Use this registry instead of the default, when resolving.
        #[arg(long)]
        registry: Option<String>,
    },
    /// Install exactly the committed lockfile (npm ci): always
    /// `--frozen-lockfile` -- the lockfile must exist and match package.json,
    /// never resolved or rewritten. An alias for `oam install
    /// --frozen-lockfile` with nothing to pass.
    Ci {
        /// Pre-compile TypeScript files in installed packages to .js at install
        /// time. Cached under node_modules/.oam/precompile/ for faster first run.
        #[arg(long, default_value = "false")]
        precompile: bool,
        /// Allow lifecycle scripts for these packages FOR THIS INSTALL ONLY,
        /// as a comma-separated list of package names (`esbuild`, `@scope/pkg`).
        /// Unioned with the trust list; no trust file is written. Repeatable.
        #[arg(long, value_name = "PKG[,PKG...]", value_delimiter = ',', action = clap::ArgAction::Append)]
        allow_scripts: Vec<String>,
        /// Fail the install when any package's lifecycle scripts are skipped
        /// (every OAM-PKG0007), instead of warning and exiting 0.
        #[arg(long)]
        strict_scripts: bool,
        /// Use this registry instead of the default, when resolving.
        #[arg(long)]
        registry: Option<String>,
    },
    /// Remove packages from package.json and the lockfile (npm uninstall).
    ///
    /// Drops each name from every dependency section of package.json and from
    /// the lockfile, prunes the packages nothing depends on any more (without
    /// re-hoisting, as npm does), and recomputes the dev / optional / peer
    /// flags. `node_modules` is then reconciled: stale directories and the
    /// .bin shims of removed packages go.
    ///
    /// Refused, with nothing changed, for a workspace or a `file:` link
    /// dependency -- shapes this transform does not model yet.
    Remove {
        /// One or more npm package names.
        #[arg(required = true)]
        packages: Vec<String>,
        /// Change package.json and the lockfile, but do not touch
        /// node_modules.
        #[arg(long)]
        no_install: bool,
        /// Report what would change, without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Add packages to package.json and the lockfile (npm install <pkg>).
    ///
    /// Resolves each name against the registry, writes the version range into
    /// package.json (npm's `save-prefix`, `^` by default), rewrites the
    /// lockfile with the resolved tree, and installs. A package already in the
    /// tree that still satisfies its range keeps its version, so adding one
    /// package does not churn the rest.
    ///
    /// Registry packages only for now: git, remote-tarball and `file:`
    /// dependencies are refused by name, as are workspaces.
    Add {
        /// One or more specs: `name`, `name@1.2.3`, `name@^1.2.0`, `name@next`.
        #[arg(required = true)]
        packages: Vec<String>,
        /// Save to `devDependencies`.
        #[arg(short = 'D', long = "save-dev")]
        save_dev: bool,
        /// Save to `optionalDependencies`.
        #[arg(short = 'O', long = "save-optional")]
        save_optional: bool,
        /// Save to `peerDependencies`.
        #[arg(long = "save-peer")]
        save_peer: bool,
        /// Save the exact version, with no `^` prefix.
        #[arg(short = 'E', long = "save-exact")]
        save_exact: bool,
        /// Use this registry instead of the default.
        #[arg(long)]
        registry: Option<String>,
        /// Change package.json and the lockfile, but do not touch
        /// node_modules.
        #[arg(long)]
        no_install: bool,
        /// Report what would change, without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Allow lifecycle scripts for these packages for THIS invocation only
        /// (comma-separated; repeatable). Same as for `oam install`.
        #[arg(long, value_name = "PKG[,PKG...]", value_delimiter = ',', action = clap::ArgAction::Append)]
        allow_scripts: Vec<String>,
        /// Fail when a package's lifecycle scripts are skipped (OAM-PKG0007).
        /// Same as for `oam install`, or OAM_STRICT_SCRIPTS=1.
        #[arg(long)]
        strict_scripts: bool,
    },
    /// Update packages to the newest version their ranges already allow
    /// (npm update).
    ///
    /// Re-resolves each named package -- or every package, when none is named
    /// -- to the best version allowed by the ranges in package.json and by the
    /// packages that depend on it, rewrites the lockfile, and installs. A
    /// range is never crossed: `oam update` moves `^1.2.0` from 1.2.3 to the
    /// newest 1.x, never to 2.x, and it never edits package.json. Use
    /// `oam add <pkg>@<range>` to widen a range, or `oam self-update` to
    /// update the oam binary itself.
    Update {
        /// Package names to update; every package when none is given.
        packages: Vec<String>,
        /// Use this registry instead of the default.
        #[arg(long)]
        registry: Option<String>,
        /// Change the lockfile, but do not touch node_modules.
        #[arg(long)]
        no_install: bool,
        /// Report what would change, without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Allow lifecycle scripts for these packages for THIS invocation only
        /// (comma-separated; repeatable). Same as for `oam install`.
        #[arg(long, value_name = "PKG[,PKG...]", value_delimiter = ',', action = clap::ArgAction::Append)]
        allow_scripts: Vec<String>,
        /// Fail when a package's lifecycle scripts are skipped (OAM-PKG0007).
        /// Same as for `oam install`, or OAM_STRICT_SCRIPTS=1.
        #[arg(long)]
        strict_scripts: bool,
    },
    /// Manage the trust list for lifecycle scripts.
    ///
    /// oam install skips all lifecycle scripts (preinstall, install, postinstall)
    /// by default. Trusting a package makes `oam install` RUN that package's
    /// scripts, through the platform shell, with your privileges -- it is not a
    /// way to quiet the OAM-PKG0007 warning. Trust a package only if you would
    /// run its install script by hand. OAM_IGNORE_SCRIPTS=1 skips every script
    /// regardless of the trust list.
    ///
    /// Effects that do not write the trust list:
    /// `oam install --allow-scripts=<pkg[,pkg...]>` allows those packages for
    /// that one invocation; `OAM_TRUST_FILE=<absolute path>` reads the trust
    /// list from that JSON file instead of the global and project-local ones;
    /// `oam install --strict-scripts` (or OAM_STRICT_SCRIPTS=1) fails the
    /// install when any package's scripts are skipped.
    Trust {
        #[command(subcommand)]
        action: TrustAction,
    },
    /// Compile a pre-bundled JS file into a standalone executable.
    /// The user bundles externally (esbuild/rollup); this embeds the result.
    Compile {
        /// Pre-bundled JS/CJS entry file.
        entry: PathBuf,
        /// Output binary path.
        #[arg(short, long)]
        output: PathBuf,
        /// Carrier binary to embed into, instead of the running oam. Point it
        /// at an oam release binary for another OS/arch to cross-compile --
        /// the JS payload is platform-independent, only the carrier is not.
        /// Without this, compile always produces a binary for the platform it
        /// runs on, so shipping N targets needed N machines. V8 bytecode is
        /// bound to the compiling binary, so a foreign carrier gets a JS-only
        /// payload and builds its own bytecode cache lazily on first run.
        #[arg(long, value_name = "PATH")]
        carrier: Option<PathBuf>,
        /// Reserved for future use; accepted, prints a notice, changes nothing
        /// (the source is embedded as written).
        #[arg(long)]
        minify: bool,
    },
    /// Inspect or delete the V8 bytecode cache (`oam cache --help`).
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Update oam in place to the latest release. The release's signed
    /// RELEASE-MANIFEST is verified against the release keys compiled into
    /// this binary (tags before v0.18.0: a pinned SHA256SUMS digest), then the
    /// binary is checked against it and replaces the running one. Any failure
    /// leaves the installed oam as it was; no flag skips a check.
    /// OAM_INSTALL_DIR updates `<dir>/oam` instead; OAM_SELF_UPDATE_URL (or,
    /// when unset, OAM_INSTALL_BASE) fetches the release's files from another
    /// base (with --version), and they must still carry a valid signature.
    // `update` USED to be a visible alias of this command (v0.21.1 through
    // v0.23.1). It is now `oam update`, the dependency-upgrade command, which
    // is what npm/pnpm/bun all mean by the word and what its `oam install`
    // neighbours read as. `self-` stays canonical and is now the ONLY
    // spelling for updating the binary -- the docs, installers and env vars
    // already named it. `oam update --version` used to reach this command; it
    // is refused with a hint pointing here (`self_update_flag_redirect`),
    // because a silent change from "update the binary" to "update the
    // dependencies" is exactly the surprise this project refuses elsewhere.
    SelfUpdate {
        /// Install a specific tag (e.g. v0.18.0) instead of the latest. An
        /// older tag is allowed only when named here.
        #[arg(long, value_name = "TAG")]
        version: Option<String>,
        /// Verify the release and print what would be installed, without
        /// downloading the binary or changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Internal: type-check daemon server process. Not for direct use.
    #[command(name = "__oamd-ts", hide = true)]
    DaemonServe { tsconfig: PathBuf },
}

#[derive(Subcommand)]
enum CacheAction {
    /// Print the bytecode cache directory, its entry count and total size.
    Info,
    /// Delete the bytecode cache and the transpile cache beside it. Safe at
    /// any time: the next run recompiles and repopulates them.
    Clean,
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Report whether the project's daemon is running (JSON).
    Status {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Stop the project's daemon.
    Stop {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum TrustAction {
    /// Allow a package's lifecycle scripts to RUN during `oam install`.
    ///
    /// This executes arbitrary code from the package through the platform shell
    /// at install time. It is not a warning-suppression switch.
    Add {
        /// npm package name (e.g. "esbuild" or "@scope/pkg").
        package: String,
        /// Write to the global trust list (~/.config/oam/trust.json) instead of
        /// the project-local .oam/trust.json.
        #[arg(long)]
        global: bool,
    },
    /// Remove a package from the trust list.
    Remove {
        /// npm package name.
        package: String,
        /// Remove from the global list instead of the project-local list.
        #[arg(long)]
        global: bool,
    },
    /// Show trusted packages.
    List {
        /// Show only the global list.
        #[arg(long, conflicts_with = "local")]
        global: bool,
        /// Show only the project-local list (default).
        #[arg(long)]
        local: bool,
    },
}

/// The node-style runtime flags oam takes BEFORE the subcommand, spelled as
/// argv spells them. Every one is a long flag; the value-taking ones
/// ([`SPACED_VALUE_FLAGS`]) accept both `--flag=v` and `--flag v`, and the
/// ones whose `=`-value is optional (`--allow-net`, `--allow-env`, and the
/// `run` options `--inspect`/`--inspect-brk`) accept a value only with `=`.
///
/// This is the list `lift_node_flags_after_subcommand` lifts from after a
/// subcommand to the front of argv (#471), and `NODE_FLAGS_HELP` restates
/// it for `oam --help`: add a flag to the pre-parse in `main` here too, or
/// a flag accepted before the subcommand is silently refused after one
/// (clap's misleading `-- <flag>` tip is what the user then sees).
/// (`--inspect`/`--inspect-brk` are NOT here: they are `run`/`serve`
/// options, accepted after the subcommand.)
const NODE_STYLE_FLAGS: &[&str] = &[
    "--pending-deprecation",
    "--enable-source-maps",
    "--no-enable-source-maps",
    "--input-type",
    "--env-file",
    "--env-file-if-exists",
    "--permission",
    "--allow-fs-read",
    "--allow-fs-write",
    "--allow-net",
    "--allow-env",
    "--allow-child-process",
    "--allow-worker",
    "--allow-addons",
    "--expose-gc",
    "--expose-internals",
    "--experimental-vm-modules",
    "--allow-natives-syntax",
    "--zero-fill-buffers",
    "--experimental-webstorage",
    "--no-experimental-webstorage",
    "--webstorage",
    "--no-webstorage",
    "--tls-min-v1.0",
    "--tls-min-v1.1",
    "--tls-min-v1.2",
    "--tls-min-v1.3",
    "--tls-max-v1.2",
    "--tls-max-v1.3",
    "--max-http-header-size",
    "--max-old-space-size",
    "--v8-pool-size",
    "--insecure-http-parser",
    "--trace-require-module",
    "--dns-result-order",
    "--title",
    "--no-warnings",
    "--no-deprecation",
    "--trace-warnings",
    "--trace-deprecation",
    "--throw-deprecation",
    "--trace-uncaught",
    "--disable-warning",
    "--redirect-warnings",
    "--abort-on-uncaught-exception",
    "--process-timeout",
    "--report-on-process-timeout",
    "--no-report-on-process-timeout",
];

/// True when `arg` is a node-style runtime flag as argv spells it: the flag
/// itself, or `--flag=value`.
fn is_node_style_flag(arg: &str) -> bool {
    NODE_STYLE_FLAGS.iter().any(|f| {
        arg == *f
            || arg
                .strip_prefix(*f)
                .is_some_and(|rest| rest.starts_with('='))
    })
}

/// The node-style flags whose value may be the next token (`--flag v`).
/// `lift_node_flags_after_subcommand` and the pre-parse in `main` both read
/// this list, so they agree on which tokens are values.
const SPACED_VALUE_FLAGS: &[&str] = &[
    "--env-file",
    "--env-file-if-exists",
    "--input-type",
    "--max-http-header-size",
    "--max-old-space-size",
    "--v8-pool-size",
    "--trace-require-module",
    "--dns-result-order",
    "--disable-warning",
    "--redirect-warnings",
    "--allow-fs-read",
    "--allow-fs-write",
    "--title",
    // `--process-timeout` takes the next token as its value when that token
    // is not dash-led, as node's parser does (`--process-timeout 30s`); the
    // pre-parse reads it that way, so the lift must carry the value with it
    // (`oam run --process-timeout 30s app.ts`).
    "--process-timeout",
];

/// Whether a spaced flag takes the next token as its value WHATEVER it is,
/// a dash-led one included. Every other flag in [`SPACED_VALUE_FLAGS`]
/// refuses a dash-led next token as "requires an argument" (exit 9), as
/// node's option parser does: node v26.13.1 answers `--title --no-warnings`
/// that way, and reads `--env-file --no-warnings` as a file named
/// `--no-warnings` (measured). `--max-old-space-size` is read whatever it
/// is so that a dash-led `-5` is refused naming the flag.
fn spaced_value_may_start_with_dash(flag: &str) -> bool {
    matches!(
        flag,
        "--env-file" | "--env-file-if-exists" | "--max-old-space-size"
    )
}

/// The value behind the spaced string option at `raw[i]`, by node's rule:
/// the next token, unless it starts with `-` (see
/// [`spaced_value_may_start_with_dash`]).
fn spaced_value(raw: &[String], i: usize) -> Option<&String> {
    raw.get(i + 1).filter(|v| !v.starts_with('-'))
}

/// The node compatibility flags `oam --help` shows, as one block under a
/// heading of their own (issue #471: they were docs-only, so nothing on the
/// command line said they exist or where they go -- the exact gap that sent
/// people to `oam run --flag`). `-e`/`-p` and `--inspect` are clap options
/// and already show in their own sections.
const NODE_FLAGS_HELP: &str = "\
Node compatibility flags:

These are runtime options, the way node's are: they apply to the whole run.
NODE_OPTIONS carries them too, except --input-type, --env-file,
--env-file-if-exists, --expose-internals, --allow-natives-syntax,
--js-float16array and -e/-p.
They go BEFORE the subcommand, and the same flags are also accepted right
after `run` (the `deno run --flag` shape):

  oam --throw-deprecation run app.ts
  oam run --throw-deprecation app.ts        # the same run
  oam --permission --allow-net --allow-env=HOME script.js
  oam --env-file=.env serve app.ts

`--` after `run` passes arguments to the script, as before. (--inspect and
--inspect-brk ARE run options; see `oam run --help`.)

  --permission --allow-fs-read=P --allow-fs-write=P --allow-net[=hosts]
  --allow-env[=names] --allow-child-process --allow-worker --allow-addons
  --env-file=P --env-file-if-exists=P --input-type=commonjs|module
  --pending-deprecation --enable-source-maps --no-enable-source-maps
  --no-warnings --no-deprecation --trace-warnings
  --trace-deprecation --throw-deprecation --trace-uncaught
  --disable-warning=CAT --redirect-warnings=P --expose-gc
  --expose-internals --experimental-vm-modules --allow-natives-syntax
  --zero-fill-buffers --title=T --v8-pool-size=N
  --webstorage --no-webstorage --experimental-webstorage
  --no-experimental-webstorage
  --max-http-header-size=N --max-old-space-size=N --insecure-http-parser
  --trace-require-module=all|no-node-modules
  --dns-result-order=verbatim|ipv4first|ipv6first
  --tls-min-v1.0 .. --tls-min-v1.3 --tls-max-v1.2 --tls-max-v1.3
  --process-timeout=<n>ms|s|m|h
  -e, --eval <code>, -p, --print <code>, -pe (also before the subcommand)
";

/// Lift node-style runtime flags given right after a subcommand to the
/// FRONT of argv (issue #471, the `deno run --flag` shape): `oam run
/// --throw-deprecation app.ts` parses as `oam --throw-deprecation run
/// app.ts`, the same flags the pre-parse already reads. Both shapes mean
/// the same thing -- a runtime option, not a script arg -- so moving one
/// changes only where the parser finds it, never what the run does.
///
/// The scan stops at the first token that is neither a node-style flag nor
/// the value of one, so script args after the file are untouched: only the
/// option block between the subcommand and the file is considered. A
/// `--flag=v` token is one token; a spaced value (`--dns-result-order
/// ipv4first`) is two, and both lift. `--` ends the option block (it is
/// clap's script-args separator there too) and is left alone, as is
/// anything after it.
///
/// A flag NOT on the allowlist is left exactly where it was, so clap keeps
/// answering unknown flags in run position with its own error, as before.
fn lift_node_flags_after_subcommand(mut argv: Vec<String>) -> Vec<String> {
    // Which argv position holds the subcommand: 1 when a node flag block
    // already precedes it, else the position the first non-flag token lands
    // at. Walk once, tracking whether a value-taking flag is waiting for
    // its value.
    //
    // `--json` is treated as transparent here: it is oam's own GLOBAL flag
    // (clap takes it before or after the subcommand), not a node-style one,
    // and leaving it out of the walk would make the first non-flag token
    // the subcommand in `oam --json run --flag x` but an unknown-flag stop
    // in `oam run --json --flag x`... no: --json is not bare, so without
    // this arm BOTH spellings would stop the scan and nothing after a
    // --json would lift. Skip it, wherever it appears, so the option block
    // boundary does not depend on where the user put oam's own global.
    let mut i = 1;
    let mut subcommand_at: Option<usize> = None;
    let mut consumed_as_value = false;
    let mut stopped_at_unknown_flag = false;
    let mut is_bare_script = false;
    while i < argv.len() {
        let arg = argv[i].clone();
        if arg == "--json" {
            i += 1;
            continue;
        }
        if consumed_as_value {
            // The value of a spaced flag before the subcommand; not itself
            // a flag, and not the subcommand unless it spells one (which
            // would be nonsense, but the scan does not have to judge).
            consumed_as_value = false;
            i += 1;
            continue;
        }
        if !arg.starts_with('-') {
            // First bare token. A real subcommand is liftable-around; a
            // BARE SCRIPT is not: node passes everything after the script
            // path to the script (`node x.js --no-warnings` gives argv
            // ["--no-warnings"], measured on v22.22.2 and on main), so the
            // second walk must not scan past a script. SUBCOMMANDS is the
            // exact list the bare-script dispatch below uses, so the two
            // agree by construction.
            subcommand_at = Some(i);
            is_bare_script = !SUBCOMMANDS.contains(&arg.as_str());
            break;
        }
        if arg == "--" {
            // Ends the pre-subcommand block; nothing to lift, ever.
            return argv;
        }
        if is_node_style_flag(&arg) {
            // Spaced-value flags take the next token as their value by the
            // pre-parse's own rule (`spaced_value`): one that is not itself
            // a flag, or for the few node reads whatever follows, any next
            // token. `--flag=v` is self-contained. The optional-value
            // inspector flags are NOT in the list.
            if SPACED_VALUE_FLAGS.contains(&arg.as_str()) {
                consumed_as_value = if spaced_value_may_start_with_dash(&arg) {
                    i + 1 < argv.len()
                } else {
                    spaced_value(&argv, i).is_some()
                };
            }
            i += 1;
            continue;
        }
        // An unknown flag before the subcommand: stop scanning. The
        // pre-parse stops at the same token, so nothing from here on is
        // read by it -- including anything after the subcommand. Mark the
        // stop and let the second walk skip lifting entirely (blocked =
        // argv[stop] is an unknown flag, not the subcommand): moving a
        // flag from beyond the pre-parse's horizon would desync the two
        // parsers and resurrect clap's misleading tip.
        stopped_at_unknown_flag = true;
        subcommand_at = Some(i);
        break;
    }
    let Some(sub) = subcommand_at else {
        return argv; // flags only, no subcommand: nothing after them to lift
    };
    if stopped_at_unknown_flag || is_bare_script {
        // The pre-parse stopped before the subcommand (an unknown flag), or
        // the bare token is a SCRIPT whose following args belong to the
        // script, not to the runtime (node's argv shape). Lift nothing.
        return argv;
    }
    // Subcommand is at `sub` (never argv[0]). Walk the option block after
    // it: node-style flags (and their spaced values) lift to the front,
    // ahead of the subcommand, keeping their relative order; the first
    // token that is not one (the file, `--`, or an unknown flag) ends it.
    let mut lifted: Vec<String> = Vec::new();
    // The argv POSITIONS of the lifted tokens. The reassembly below removes
    // by position, never by value: a flag value may spell the subcommand
    // (`oam run --env-file run app.ts`) or repeat an unlifted token, and a
    // by-value filter would delete those too.
    let mut lifted_at: Vec<usize> = Vec::new();
    let mut j = sub + 1;
    let mut value_pending = false;
    while j < argv.len() {
        let arg = argv[j].clone();
        if value_pending {
            // The value of a flag just lifted; it moves with it.
            lifted.push(arg);
            lifted_at.push(j);
            value_pending = false;
            j += 1;
            continue;
        }
        if arg == "--" {
            break; // script-args separator: everything after stays put
        }
        if arg == "--json" {
            // oam's own global, transparent to the block scan (see the
            // first walk). It stays where it is -- NOT lifted, so a
            // `--json` given after the subcommand keeps arriving after it,
            // which clap accepts for a global.
            j += 1;
            continue;
        }
        if !arg.starts_with('-') {
            break; // the file positional; the block is over
        }
        if is_node_style_flag(&arg) {
            let takes_spaced_value = SPACED_VALUE_FLAGS.contains(&arg.as_str());
            // A spaced-value flag with NO value behind it cannot lift: in
            // front of the subcommand, the pre-parse would read the
            // subcommand itself as its value (a bare trailing `oam run
            // --env-file` used to lift alone and consume `run`, sending a
            // no-FILE clap parse into the REPL). Such a flag is left in
            // place and the block ends there, so clap answers it with its
            // own unexpected-argument error (exit 2), not node's exit 9
            // "requires an argument": the pre-parse never sees a token
            // behind the subcommand. The run it belonged to cannot proceed
            // either way.
            //
            // `--max-old-space-size` is the exception: like the pre-parse,
            // it takes the next token whatever it is (`-5` is a value node
            // reads), and with none it lifts alone, so the pre-parse refuses
            // it in node's words (it refuses `run` as a size) instead of clap
            // calling it unexpected. `--env-file`, which the pre-parse lets
            // take a dash-led file name as node does, does not lift one: a
            // flag-shaped token after it stays a flag for clap to answer
            // rather than being read as a file name (with
            // `--env-file-if-exists`, silently).
            if arg == "--max-old-space-size" {
                value_pending = j + 1 < argv.len();
            } else if takes_spaced_value && spaced_value(&argv, j).is_none() {
                break;
            } else if takes_spaced_value {
                value_pending = true;
            }
            lifted.push(arg);
            lifted_at.push(j);
            j += 1;
            continue;
        }
        break; // an unknown flag: clap answers it, in place, as before
    }
    if lifted.is_empty() {
        return argv;
    }
    // Reassemble: [exe..sub, lifted..., subcommand, skipped --jsons, j..].
    // Everything in the option block except the lifted flags stays in its
    // original order: the skipped `--json` tokens (transparent to the scan)
    // keep their position relative to the subcommand, and nothing between
    // j and the end moves.
    let mut head = argv[..sub].to_vec();
    head.extend(lifted.iter().cloned());
    let mut tail: Vec<String> = (sub..j)
        .filter(|at| !lifted_at.contains(at))
        .map(|at| argv[at].clone())
        .collect();
    tail.extend_from_slice(&argv[j..]);
    argv = head;
    argv.extend(tail);
    argv
}

/// The process arguments as Strings, decoded lossily. `std::env::args()`
/// PANICS on the first argument that is not valid Unicode (a raw 0xFF byte on
/// unix, a lone surrogate on Windows), where node starts normally. What does
/// not decode becomes U+FFFD.
fn lossy_args() -> Vec<String> {
    std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// `oam update` used to be a visible alias of `oam self-update`, so
/// `oam update --version v1.2.3` downloaded a release. It is now the
/// dependency-upgrade command, which has no `--version`; rather than let clap
/// answer "unexpected argument '--version'", intercept the spelling that
/// means "update the binary" and name `oam self-update`.
///
/// Only `--version` (and `--version=<tag>`) trips this. `--dry-run` does not:
/// both commands have one, and `oam update --dry-run` means the npm thing
/// (report the dependency changes it would make), which is the command the
/// user just asked for. Redirecting it would break a correct invocation.
/// `-V` does not either: `self-update`'s `--version` is a long flag
/// (`#[arg(long, value_name = "TAG")]`), so `-V` never reached it and there is
/// no retired spelling to honour.
///
/// Returns `None` for every other command line, so this is one scan for a
/// process that is not `oam update --version`.
fn self_update_flag_redirect(argv: &[String]) -> Option<ExitCode> {
    // `update` must be the first token that is not a flag (argv[0] is the
    // executable, which is why the scan starts at 1). Every flag that may
    // precede a subcommand here is boolean or `=`-valued (`--json`, the node
    // runtime flags), so no flag's VALUE is mistaken for the subcommand.
    let sub_at = argv
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, arg)| !arg.starts_with('-'))
        .filter(|(_, arg)| arg.as_str() == "update")
        .map(|(index, _)| index)?;
    let rest = &argv[sub_at + 1..];
    // Stop at `--`: everything after it is a positional, never a flag.
    let flags_end = rest
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(rest.len());
    let arg = rest[..flags_end]
        .iter()
        .find(|arg| *arg == "--version" || arg.starts_with("--version="))?;
    let tag = match arg.strip_prefix("--version=") {
        Some(value) => format!(" --version {value}"),
        None => " --version <tag>".to_owned(),
    };
    eprintln!(
        "error[OAM-PKG0022]: `oam update` updates the project's dependencies; it no longer \
         updates the oam binary.\nTo update oam itself: `oam self-update{tag}`"
    );
    // Clap's usage-error code, which is what a bad command line exits with.
    Some(ExitCode::from(2))
}

fn main() -> ExitCode {
    // `oam update --version ...` used to reach `oam self-update` through the
    // `update` visible alias, which `oam update` now replaces with the
    // dependency-upgrade command. Intercepted BEFORE clap so the change of
    // meaning is stated rather than answered as a clap usage error. This
    // costs one scan per process and needs nothing initialized, so it runs
    // first.
    if let Some(exit) = self_update_flag_redirect(&lossy_args()) {
        return exit;
    }
    // What --process-timeout measures from: the start of the process.
    let process_start = std::time::Instant::now();
    // Crash reporter FIRST: a structured stderr banner + a crash file under the
    // oam cache dir on any Rust panic or V8 OOM (internal diagnostics, not
    // public telemetry). Installed before anything can panic.
    oam_engine::install_panic_hook();
    // OAM_PRIORITY / OAM_ECOQOS, before any thread exists: a nice value is
    // per-thread on Linux and inherited by the threads a thread creates, and
    // the V8 pool, the tokio runtime and every child process should all run
    // at the lowered priority.
    oam_engine::priority::apply_env();
    // Before anything opens a file: the descriptors we hold RIGHT NOW are, by
    // definition, the ones a parent handed us. Taken this early because on unix
    // a file oam opens for itself would otherwise be indistinguishable from an
    // inherited one -- see oam_core::snapshot_inherited_fds.
    oam_engine::snapshot_inherited_fds();
    // Nothing we were born holding may reach a child by inheritance, as
    // node's PlatformInit makes sure with uv_disable_stdio_inheritance: on
    // Windows the std handles and the CRT fds a parent passed, on unix
    // FD_CLOEXEC on fds 3 and up (never 0-2). Otherwise a detached child with
    // stdio 'ignore' holds a parent's stdout pipe open after we exit, and any
    // child holds an extra-fd pipe the parent gave us. Only the inheritance
    // flag changes: our own writes and adopted fds are unaffected, and a
    // child given one of these (stdio 'inherit', stdio [..., n]) gets a
    // fresh duplicate. Reads the snapshot just taken. Before
    // extract_embedded, so a compiled binary gets it too.
    oam_engine::disable_stdio_inheritance();
    // And the file mode creation mask a parent handed us, before a program
    // can set its own: what oam writes for itself keeps the modes this one
    // gives (oam_diagnostics::own_files).
    oam_engine::snapshot_inherited_umask();
    register_worker_host();
    // Internal self-test hook (env-gated; see docs/cli-reference.md):
    // exercises the crash path deterministically in CI without needing a JS-reachable panic.
    if std::env::var("OAM_CRASH_SELFTEST").as_deref() == Ok("panic") {
        panic!("oam crash-reporter self-test");
    }
    if let Some((source, bytecode)) = extract_embedded() {
        return run_embedded(&source, bytecode, lossy_args());
    }

    // Node-style top-level flags, intercepted before clap (they are not
    // subcommands): `oam [-flags] -e <code>` / `--eval`, `-p` / `--print`,
    // and `oam --pending-deprecation <script>` (bare-script, node argv
    // shape). Suite children spawn process.execPath with these shapes --
    // the compat surface that unblocks spawnPromisified-shaped tests.
    {
        // Node-style runtime flags given right after a subcommand (#471,
        // the `deno run --flag` shape) are lifted to the FRONT of argv, so
        // the same pre-parse that reads `oam --flag run x.ts` reads them
        // too: one parser, one spelling, one behavior. Both shapes mean the
        // same thing -- the flag is a runtime option, not a script arg --
        // so moving it cannot change what the run does, only where the
        // parser finds it. `--` and script args stay put, and a flag that
        // is NOT on the allowlist is left exactly where it was, for clap to
        // answer as before. `raw` is the lifted argv, the only copy this
        // scan reads; clap's fallback below re-reads the process arguments.
        let raw = lift_node_flags_after_subcommand(lossy_args());
        let mut i = 1;
        // NODE_OPTIONS, read into flags of its own and merged UNDER argv's
        // once argv is parsed (`NodeFlags::merged`): an explicit
        // command-line flag wins, and process.execArgv reflects argv alone,
        // as node's does. Node gates the variable behind an allowlist and so
        // does this: it is a strict allowlist of process-level toggles, it
        // never touches `raw`/`i` (so no environment token can reach clap and
        // brick a subcommand), and it deliberately excludes everything that
        // executes code or names a file -- `-e`/`--eval`/`-p`/`--input-type`/
        // `--env-file`. The permission flags are on it, as they are on node's:
        // a child process started under `--permission` gets them in
        // NODE_OPTIONS, as node's does. An unrecognized token is ignored
        // rather than fatal, because NODE_OPTIONS is usually set globally in
        // a shell profile and may legitimately carry flags oam has no
        // opinion on.
        let mut env_flags = NodeFlags::default();
        let from_env = apply_node_options_env(&mut env_flags);
        // node v26.13.1 refuses the process-timeout options in NODE_OPTIONS
        // (they would reach every child process), exit 9.
        if let Some(refused) = std::env::var("NODE_OPTIONS")
            .ok()
            .and_then(|raw| process_timeout_in_node_options(&split_node_options(&raw)))
        {
            let exe = raw.first().map(String::as_str).unwrap_or("oam");
            eprintln!("{exe}: {refused} is not allowed in NODE_OPTIONS");
            return ExitCode::from(9);
        }
        // What argv gives, alone, until the merge below.
        let mut flags = NodeFlags::default();
        // Node accepts eval flags in any order and in several spellings:
        // `-e code`, `--eval code`, `--eval=code`, `-p code`, `-pe code`
        // (bundled: print + eval), and `-p -e code`. print and eval compose;
        // a later source wins. Leading node-level flags may precede them.
        let mut print = false;
        let mut eval_source: Option<String> = None;
        let mut saw_eval_flag = false;
        let mut bad_flag: Option<&str> = None;
        let mut warned_abort_on_uncaught = false;
        // --process-timeout's deadline, in milliseconds, and whether
        // --report-on-process-timeout was given.
        let mut process_timeout: Option<u64> = None;
        let mut report_on_process_timeout = false;
        // oam's own --json global, transparent to this scan. Remembering it
        // matters twice: the paths this scan dispatches itself (eval, bare
        // script) must render machine-readable too, and the scan position
        // below must not READ a skipped --json as if a node flag had been
        // consumed (#473: `i > 1` sent `oam --json run x` down the filtered
        // path, which dropped the flag before clap ever saw it).
        let mut json_flag = false;
        while i < raw.len() {
            let token_start = i;
            let arg = raw[i].as_str();
            if arg == "--json" {
                // oam's own global (clap takes it anywhere); transparent to
                // this scan so a node flag after it is still read -- the
                // same transparency `lift_node_flags_after_subcommand`
                // gives it. Not consumed: clap still sees it.
                json_flag = true;
                i += 1;
                continue;
            }
            if arg == "--pending-deprecation" {
                flags.pending_deprecation = true;
                i += 1;
            } else if arg == "--enable-source-maps"
                || arg.starts_with("--enable-source-maps=")
                || arg == "--no-enable-source-maps"
                || arg.starts_with("--no-enable-source-maps=")
            {
                // A boolean flag in node (an `=value` on it is ignored:
                // `--enable-source-maps=false` still enables, measured on
                // v26.15.1) and reflected in execArgv as spelled. oam's own
                // remap of transpiled positions is always on, so neither
                // spelling switches anything here (docs/node-divergences.md
                // entry 25).
                flags.source_maps.push(arg.to_string());
                i += 1;
            } else if let Some(v) = arg.strip_prefix("--input-type=") {
                flags.input_type = Some(v.to_string());
                i += 1;
            } else if arg == "--input-type" {
                match spaced_value(&raw, i) {
                    Some(v) => {
                        flags.input_type = Some(v.clone());
                        i += 2;
                    }
                    None => {
                        eprintln!("oam: --input-type requires an argument");
                        return ExitCode::from(9);
                    }
                }
            } else if let Some(v) = arg.strip_prefix("--env-file=") {
                flags.env_files.push((v.to_string(), true));
                i += 1;
            } else if let Some(v) = arg.strip_prefix("--env-file-if-exists=") {
                flags.env_files.push((v.to_string(), false));
                i += 1;
            } else if matches!(arg, "--env-file" | "--env-file-if-exists") {
                let required = arg == "--env-file";
                match raw.get(i + 1) {
                    Some(v) => {
                        flags.env_files.push((v.clone(), required));
                        i += 2;
                    }
                    None => {
                        eprintln!("oam: {arg} requires an argument");
                        return ExitCode::from(9);
                    }
                }
            } else if arg == "--" {
                // End of node options: everything after is the script and
                // its arguments. Consume it (it is a separator, never part
                // of execArgv) and stop option parsing.
                i += 1;
                break;
            } else if arg == "--permission" {
                flags.permission = true;
                i += 1;
            } else if let Some(list) = arg.strip_prefix("--allow-fs-read=") {
                // Each occurrence of a list flag adds to the earlier ones, as
                // node's do (#363): they were replaced, dropping a grant.
                flags.allow_fs_read.push(list.to_string());
                i += 1;
            } else if let Some(list) = arg.strip_prefix("--allow-fs-write=") {
                flags.allow_fs_write.push(list.to_string());
                i += 1;
            } else if matches!(arg, "--allow-fs-read" | "--allow-fs-write") {
                // The spaced form, which node takes too (`--allow-fs-read
                // /data`); the lift moves it here as two tokens.
                let Some(list) = spaced_value(&raw, i) else {
                    eprintln!("oam: {arg} requires an argument");
                    return ExitCode::from(9);
                };
                if arg == "--allow-fs-read" {
                    flags.allow_fs_read.push(list.clone());
                } else {
                    flags.allow_fs_write.push(list.clone());
                }
                i += 2;
            } else if let Some(list) = arg.strip_prefix("--allow-net=") {
                flags.allow_net.push(list.to_string());
                i += 1;
            } else if arg == "--allow-net" {
                // Bare form grants everything, stored as the same "*" the list
                // form uses so `grant()` below needs no extra case.
                if let Some(msg) = space_form_hint("--allow-net", raw.get(i + 1)) {
                    eprintln!("{msg}");
                    return ExitCode::from(9);
                }
                flags.allow_net.push("*".to_string());
                i += 1;
            } else if let Some(list) = arg.strip_prefix("--allow-env=") {
                flags.allow_env.push(list.to_string());
                i += 1;
            } else if arg == "--allow-env" {
                if let Some(msg) = space_form_hint("--allow-env", raw.get(i + 1)) {
                    eprintln!("{msg}");
                    return ExitCode::from(9);
                }
                flags.allow_env.push("*".to_string());
                i += 1;
            } else if arg == "--allow-child-process" {
                flags.allow_child_process = true;
                i += 1;
            } else if arg == "--allow-worker" {
                flags.allow_worker = true;
                i += 1;
            } else if arg == "--allow-addons" {
                // Built without the `napi` cargo feature: no `.node` addon can
                // ever load, so granting the permission would be a silent
                // no-op that reads as "addons are on". Fail loudly instead --
                // a wrong-build diagnosis at startup beats a confusing
                // OAM-NATIVE0002 throw from deep inside require().
                #[cfg(not(feature = "napi"))]
                {
                    eprintln!(
                        "oam: --allow-addons is not supported by this build: it was compiled \
                         without the `napi` cargo feature, so native .node addons cannot be \
                         loaded at all."
                    );
                    return ExitCode::from(9);
                }
                #[cfg(feature = "napi")]
                {
                    flags.allow_addons = true;
                    i += 1;
                }
            } else if arg == "--expose-gc" {
                flags.expose_gc = true;
                i += 1;
            } else if arg == "--expose-internals" {
                flags.expose_internals = true;
                i += 1;
            } else if arg == "--experimental-vm-modules" {
                flags.experimental_vm_modules = true;
                i += 1;
            } else if arg == "--allow-natives-syntax" {
                flags.allow_natives_syntax = true;
                i += 1;
            } else if arg == "--zero-fill-buffers" {
                flags.zero_fill_buffers = true;
                i += 1;
            } else if let Some(spelling) = webstorage_flag(arg) {
                flags.webstorage.push(spelling);
                i += 1;
            } else if arg == "--tls-min-v1.0" {
                flags.tls_min_v1_0 = true;
                i += 1;
            } else if arg == "--tls-min-v1.1" {
                flags.tls_min_v1_1 = true;
                i += 1;
            } else if arg == "--tls-min-v1.2" {
                flags.tls_min_v1_2 = true;
                i += 1;
            } else if arg == "--tls-min-v1.3" {
                flags.tls_min_v1_3 = true;
                i += 1;
            } else if arg == "--tls-max-v1.2" {
                flags.tls_max_v1_2 = true;
                i += 1;
            } else if arg == "--tls-max-v1.3" {
                flags.tls_max_v1_3 = true;
                i += 1;
            } else if let Some(v) = arg.strip_prefix("--max-http-header-size=") {
                if v.is_empty() {
                    eprintln!("oam: --max-http-header-size= requires an argument");
                    return ExitCode::from(9);
                }
                flags.max_http_header_size = Some(v.to_string());
                flags.max_http_header_size_spaced = false;
                i += 1;
            } else if arg == "--max-http-header-size" {
                match spaced_value(&raw, i) {
                    Some(v) => {
                        flags.max_http_header_size = Some(v.clone());
                        flags.max_http_header_size_spaced = true;
                        i += 2;
                    }
                    None => {
                        eprintln!("oam: --max-http-header-size requires an argument");
                        return ExitCode::from(9);
                    }
                }
            } else if let Some(v) = arg.strip_prefix("--v8-pool-size=") {
                if v.is_empty() {
                    eprintln!("oam: --v8-pool-size= requires an argument");
                    return ExitCode::from(9);
                }
                flags.v8_pool_size = Some(v.to_string());
                flags.v8_pool_size_spaced = false;
                i += 1;
            } else if arg == "--v8-pool-size" {
                match spaced_value(&raw, i) {
                    Some(v) => {
                        flags.v8_pool_size = Some(v.clone());
                        flags.v8_pool_size_spaced = true;
                        i += 2;
                    }
                    None => {
                        eprintln!("oam: --v8-pool-size requires an argument");
                        return ExitCode::from(9);
                    }
                }
            } else if arg == "--insecure-http-parser" {
                flags.insecure_http_parser = true;
                i += 1;
            } else if arg == "--trace-require-module" || arg.starts_with("--trace-require-module=")
            {
                // node's two values; anything else, or no value, is node's
                // exit 9 (the value is not optional, unlike most trace flags).
                let (value, spaced) = match arg.strip_prefix("--trace-require-module=") {
                    Some(v) => (Some(v.to_string()), false),
                    None => (spaced_value(&raw, i).cloned(), true),
                };
                let Some(value) = value else {
                    eprintln!("oam: --trace-require-module requires an argument");
                    return ExitCode::from(9);
                };
                if !is_trace_require_module_value(&value) {
                    eprintln!("oam: invalid value for --trace-require-module");
                    return ExitCode::from(9);
                }
                flags.trace_require_module = Some(value);
                flags.trace_require_module_spaced = spaced;
                i += if spaced { 2 } else { 1 };
            } else if arg == "--dns-result-order" || arg.starts_with("--dns-result-order=") {
                // The value is checked once both sources are in (below): node
                // refuses a bad one from argv and NODE_OPTIONS alike, exit 1.
                // A missing one (none, an empty `=`, or a next token that is
                // itself a flag) is node's option parser's exit 9 instead.
                let (value, spaced) = match arg.strip_prefix("--dns-result-order=") {
                    Some(v) => (Some(v.to_string()).filter(|v| !v.is_empty()), false),
                    None => (
                        raw.get(i + 1).filter(|v| !v.starts_with('-')).cloned(),
                        true,
                    ),
                };
                let Some(value) = value else {
                    let exe = raw.first().map(String::as_str).unwrap_or("oam");
                    let flag = if spaced {
                        "--dns-result-order"
                    } else {
                        "--dns-result-order="
                    };
                    eprintln!("{exe}: {flag} requires an argument");
                    return ExitCode::from(9);
                };
                flags.dns_result_order = Some(value);
                flags.dns_result_order_spaced = spaced;
                i += if spaced { 2 } else { 1 };
            } else if let Some(v) = arg.strip_prefix("--max-old-space-size=") {
                // The value is read HERE so a bad one is refused naming the
                // flag, node's exit 9 and words. An empty value or `0` is
                // node's "use the default": accepted, and applied as no
                // request at all (`resolve_max_old_space`).
                if classify_max_old_space_size(v) == MaxOldSpace::Illegal {
                    let exe = raw.first().map(String::as_str).unwrap_or("oam");
                    eprintln!("{}", max_old_space_illegal(exe, arg));
                    return ExitCode::from(9);
                }
                flags.max_old_space_mb = Some(v.to_string());
                flags.max_old_space_mb_spaced = false;
                i += 1;
            } else if arg == "--max-old-space-size" {
                // The next token is the value whatever it is, so one that is
                // not a number -- a subcommand, a script path, another flag --
                // is refused rather than swallowed, and so is no token at
                // all. node names the bare flag either way (v22.22.2).
                let value = raw
                    .get(i + 1)
                    .filter(|v| classify_max_old_space_size(v) != MaxOldSpace::Illegal);
                let Some(v) = value else {
                    let exe = raw.first().map(String::as_str).unwrap_or("oam");
                    eprintln!("{}", max_old_space_illegal(exe, arg));
                    return ExitCode::from(9);
                };
                flags.max_old_space_mb = Some(v.clone());
                flags.max_old_space_mb_spaced = true;
                i += 2;
            } else if let Some(v) = arg.strip_prefix("--title=") {
                flags.title = Some(v.to_string());
                i += 1;
            } else if arg == "--title" {
                let Some(v) = spaced_value(&raw, i) else {
                    eprintln!("oam: --title requires an argument");
                    return ExitCode::from(9);
                };
                flags.title = Some(v.clone());
                i += 2;
            } else if arg == "--no-warnings" {
                flags.no_warnings = true;
                i += 1;
            } else if arg == "--no-deprecation" {
                flags.no_deprecation = true;
                i += 1;
            } else if arg == "--trace-warnings" {
                flags.trace_warnings = true;
                i += 1;
            } else if arg == "--trace-deprecation" {
                flags.trace_deprecation = true;
                i += 1;
            } else if arg == "--throw-deprecation" {
                flags.throw_deprecation = true;
                i += 1;
            } else if arg == "--trace-uncaught" {
                flags.trace_uncaught = true;
                i += 1;
            } else if let Some(v) = arg.strip_prefix("--disable-warning=") {
                flags.disabled_warnings.push(v.to_string());
                i += 1;
            } else if arg == "--disable-warning" {
                match spaced_value(&raw, i) {
                    Some(v) => {
                        flags.disabled_warnings.push(v.clone());
                        i += 2;
                    }
                    None => {
                        eprintln!("oam: --disable-warning requires an argument");
                        return ExitCode::from(9);
                    }
                }
            } else if let Some(v) = arg.strip_prefix("--redirect-warnings=") {
                flags.redirect_warnings = Some(v.to_string());
                i += 1;
            } else if arg == "--redirect-warnings" {
                match spaced_value(&raw, i) {
                    Some(v) => {
                        flags.redirect_warnings = Some(v.clone());
                        i += 2;
                    }
                    None => {
                        eprintln!("oam: --redirect-warnings requires an argument");
                        return ExitCode::from(9);
                    }
                }
            } else if arg == "--abort-on-uncaught-exception" {
                // Recognized so a node-shaped launcher does not die at clap
                // with exit 2, NOT implemented -- and the difference is worth
                // one line of stderr.
                //
                // The whole value of this flag is that V8 aborts AT the throw
                // site, with the throwing frame still on the stack, so a
                // debugger breaks there or the OS writes a core dump. oam has
                // no primitive to build that on: process.abort() is the
                // immediate exit native, exit(134), in js/node_compat.js -- not a raised
                // SIGABRT, and not Windows' 0x80000003 exception breakpoint --
                // and anything reachable from the uncaught-exception path
                // already runs after the stack unwound. Forwarding the token
                // to V8 is worse than doing nothing: oam catches on the Rust
                // side, so V8 sees CAUGHT_BY_EXTERNAL, which is inside its
                // abort condition -- it would abort on exceptions JS goes on
                // to catch -- and rusty_v8 150 binds no
                // SetAbortOnUncaughtExceptionCallback to narrow that.
                //
                // Hence: accepted, inert, and said out loud. Silent acceptance
                // would be its own small lie -- somebody passing this flag is
                // asking for a crash dump, and would otherwise get a clean
                // exit code, no dump, and nothing explaining the gap.
                // NODE_OPTIONS already tolerates the token (it falls through
                // the allowlist in `apply_node_options_env`); this is the
                // spelling a user types deliberately, so it gets the notice.
                if !warned_abort_on_uncaught {
                    warned_abort_on_uncaught = true;
                    eprintln!(
                        "oam: --abort-on-uncaught-exception is accepted for launcher \
                         compatibility but is not implemented: oam reports the uncaught \
                         exception and exits, it does not abort at the throw site, so no \
                         core dump or debugger break is produced."
                    );
                }
                i += 1;
            } else if let Some(v) = arg.strip_prefix("--eval=") {
                saw_eval_flag = true;
                eval_source = Some(v.to_string());
                i += 1;
            } else if let Some(v) = arg.strip_prefix("--print=") {
                saw_eval_flag = true;
                print = true;
                eval_source = Some(v.to_string());
                i += 1;
            } else if matches!(arg, "-e" | "--eval" | "-p" | "--print" | "-pe" | "-ep") {
                saw_eval_flag = true;
                if arg != "-e" && arg != "--eval" {
                    print = true;
                }
                // -p alone may still be followed by -e; a source consumes.
                if matches!(arg, "-e" | "--eval" | "-pe" | "-ep") || raw.len() > i + 1 {
                    match raw.get(i + 1) {
                        Some(next)
                            if !matches!(
                                next.as_str(),
                                "-e" | "--eval" | "-p" | "--print" | "-pe" | "-ep"
                            ) =>
                        {
                            eval_source = Some(next.clone());
                            i += 2;
                        }
                        Some(_) => i += 1, // another eval flag follows
                        None => {
                            bad_flag = Some(if print { "-p" } else { "-e" });
                            i += 1;
                        }
                    }
                } else {
                    i += 1;
                }
            } else if arg == "--process-timeout" || arg.starts_with("--process-timeout=") {
                let (value, spaced) = match arg.strip_prefix("--process-timeout=") {
                    Some(v) => (Some(v.to_string()), false),
                    // A dash-led next token is node's missing argument
                    // (`--process-timeout --no-warnings` -> requires an
                    // argument, exit 9, measured on v26.13.1).
                    None => (spaced_value(&raw, i).cloned(), true),
                };
                let exe = raw.first().map(String::as_str).unwrap_or("oam");
                let Some(value) = value else {
                    eprintln!("{exe}: --process-timeout requires an argument");
                    return ExitCode::from(9);
                };
                // node v26.13.1 reads an empty `=` value as a missing one, and
                // an empty spaced value as no timeout at all (it unsets an
                // earlier one; measured).
                if value.is_empty() {
                    if !spaced {
                        eprintln!("{exe}: --process-timeout= requires an argument");
                        return ExitCode::from(9);
                    }
                    process_timeout = None;
                    // node lists the pair as given, the empty value included
                    // (`--process-timeout ""` -> ["--process-timeout", ""],
                    // measured on v26.15.1).
                    flags.process_timeout_argv.push("--process-timeout".into());
                    flags.process_timeout_argv.push(String::new());
                    flags.argv_order.push("--process-timeout".into());
                    flags.argv_order.push(String::new());
                    i += 2;
                    continue;
                }
                let Some(ms) = parse_process_timeout(&value) else {
                    eprintln!(
                        "{exe}: invalid value for --process-timeout: '{value}'. Expected a \
                         positive integer followed by a unit (ms, s, m or h), e.g. 30s"
                    );
                    return ExitCode::from(9);
                };
                process_timeout = Some(ms);
                // node reflects every occurrence in process.execArgv as
                // spelled: `=` as one token, a spaced one as two, repeats
                // included in order (measured on v26.15.1).
                if spaced {
                    flags.process_timeout_argv.push("--process-timeout".into());
                    flags.process_timeout_argv.push(value.clone());
                    i += 2;
                } else {
                    flags.process_timeout_argv.push(arg.to_string());
                    i += 1;
                }
            } else if arg == "--report-on-process-timeout" {
                report_on_process_timeout = true;
                flags.process_timeout_argv.push(arg.to_string());
                i += 1;
            } else if arg == "--no-report-on-process-timeout" {
                report_on_process_timeout = false;
                flags.process_timeout_argv.push(arg.to_string());
                i += 1;
            } else if arg == "--no-process-timeout" || arg.starts_with("--no-process-timeout=") {
                // A value option: node's parser refuses its negation, exit 9.
                let exe = raw.first().map(String::as_str).unwrap_or("oam");
                eprintln!("{exe}: {arg} is an invalid negation because it is not a boolean option");
                return ExitCode::from(9);
            } else if let Some(refusal) = removed_node_flag(arg) {
                // A flag node 26 no longer has: its option parser's exit 9,
                // after argv[0] as it was given, before anything runs.
                let exe = raw.first().map(String::as_str).unwrap_or("oam");
                eprintln!("{exe}: {refusal}");
                return ExitCode::from(9);
            } else {
                break;
            }
            // argv-order spelling for process.execArgv: node reflects argv's
            // flags in the order given, as spelled -- the eval flags and their
            // source included (`--no-warnings -e code` is
            // ["--no-warnings","-e","code"], `--eval=code` one token;
            // measured on v26.13.1).
            flags.argv_order.extend(raw[token_start..i].iter().cloned());
        }
        // --process-timeout's option checks (node v26.13.1,
        // src/node_options.cc), exit 9 before anything runs: the report flag
        // needs the timeout, and the timeout rules out the modes that run no
        // ordinary process (`--run`, `--build-snapshot`, `node inspect`),
        // which the scan stopped at.
        if process_timeout.is_none() && report_on_process_timeout {
            let exe = raw.first().map(String::as_str).unwrap_or("oam");
            eprintln!("{exe}: --report-on-process-timeout must be used with --process-timeout");
            return ExitCode::from(9);
        }
        if let Some(ms) = process_timeout {
            let exe = raw.first().map(String::as_str).unwrap_or("oam");
            if let Some(next) = raw.get(i) {
                let name = next.split_once('=').map_or(next.as_str(), |(name, _)| name);
                if matches!(name, "--run" | "--build-snapshot") {
                    eprintln!("{exe}: either --process-timeout or {name} can be used, not both");
                    return ExitCode::from(9);
                }
                if next == "inspect" {
                    eprintln!("{exe}: --process-timeout cannot be used with `node inspect`");
                    return ExitCode::from(9);
                }
            }
            if report_on_process_timeout {
                // node writes a diagnostic report as the timeout expires;
                // oam writes no diagnostic reports (process.report's
                // writeReport is a stub), so the combination is refused
                // rather than accepted and silently not honoured.
                eprintln!(
                    "oam: --report-on-process-timeout is not supported: oam does not write \
                     diagnostic reports"
                );
                return ExitCode::from(9);
            }
            start_process_timeout(process_start, ms);
        }
        // A `--max-old-space-size` node refuses in NODE_OPTIONS: its exit 9,
        // before anything runs.
        if let Some(refusal) = &env_flags.max_old_space_refused {
            let exe = raw.first().map(String::as_str).unwrap_or("oam");
            eprintln!("{}", refusal.message(exe));
            return ExitCode::from(9);
        }
        // Hand `--max-old-space-size` to the engine with where it came from,
        // for `resolve_heap_cap` and the OOM banner. Must happen here (before
        // any early return below: eval, bare-script, dispatch) -- before the
        // first isolate. A usable value wins over `OAM_MAX_HEAP_MB`; one that
        // asks for nothing (`0`, empty) leaves the variable in force. Not
        // written into the environment: that would reach process.env and
        // every child process, which would then take the cap as its own.
        let (max_old_space, warnings) = resolve_max_old_space(&env_flags, &flags);
        for warning in warnings {
            eprintln!("{warning}");
        }
        if let Some((mb, source)) = max_old_space {
            oam_engine::set_max_old_space_size(mb, source);
        }
        // Everything from here on runs with both sources: NODE_OPTIONS under
        // argv, argv kept aside for execArgv.
        let flags = env_flags.merged(flags);
        // V8 flags must be set before V8::initialize, i.e. before any
        // JsRuntime is constructed.
        // The loader decides whether `internal/...` resolves, and it reads
        // this rather than taking a plumbed argument: resolution happens in
        // several places (require, dynamic import, the ESM path) and a
        // process-wide toggle keeps them from disagreeing.
        // The HTTP parser flags are process-wide: every server that sets no
        // option of its own, `http.maxHeaderSize`, and the response-head
        // limit of the fetch transport read them.
        flags.apply_http_parser_flags();
        if flags.expose_internals {
            // SAFETY: single-threaded startup, before any runtime exists.
            unsafe { std::env::set_var("OAM_EXPOSE_INTERNALS", "1") };
        }
        // Same reason: the `vm` module is built inside the snapshot, long
        // before argv is parsed, so the gate has to be readable at call time.
        if flags.experimental_vm_modules {
            // SAFETY: single-threaded startup, before any runtime exists.
            unsafe { std::env::set_var("OAM_EXPERIMENTAL_VM_MODULES", "1") };
        }
        // The V8 platform's worker pool is sized when V8 initializes, so the
        // flag is recorded before anything below can initialize it.
        if let Some(v) = &flags.v8_pool_size {
            oam_engine::set_v8_pool_size(v);
        }
        // Collect every node flag that is really a V8 flag: they all have to
        // go in ONE call, because V8::initialize runs on the first one and
        // later calls are ignored.
        {
            let mut v8_flags: Vec<&str> = Vec::new();
            if flags.expose_gc {
                v8_flags.push("--expose-gc");
            }
            if flags.allow_natives_syntax {
                v8_flags.push("--allow-natives-syntax");
            }
            if !v8_flags.is_empty() {
                oam_engine::init_platform_with_flags(&v8_flags);
            }
        }
        // node (src/node_options.cc, EnvironmentOptions::CheckOptions): the
        // one pair of --tls-* flags it refuses, a floor of 1.3 over a ceiling
        // of 1.2 -- from argv or NODE_OPTIONS alike, whatever else was given
        // -- exit 9 before anything runs, node's line after argv[0] as it was
        // given (`node: ...` from a shell, the path when spawned by one;
        // src/node.cc prints args.at(0); measured on v22.22.2).
        if flags.tls_min_v1_3 && flags.tls_max_v1_2 {
            let exe = raw.first().map(String::as_str).unwrap_or("oam");
            eprintln!("{exe}: either --tls-min-v1.3 or --tls-max-v1.2 can be used, not both");
            return ExitCode::from(9);
        }
        // A --dns-result-order with no value in NODE_OPTIONS: node's option
        // parser refuses it before anything runs, exit 9 (argv's is refused
        // where it is parsed, above).
        if let Some(flag) = flags.dns_result_order_missing {
            let exe = raw.first().map(String::as_str).unwrap_or("oam");
            eprintln!("{exe}: {flag} requires an argument");
            return ExitCode::from(9);
        }
        // A bad --dns-result-order VALUE is refused as the runtime starts
        // (`install`: node checks it in JS, initializeDns, from argv or
        // NODE_OPTIONS alike, and dies of the TypeError's fatal report with
        // exit 1, not 9; measured on v22.22.2).
        if let Some(source) = eval_source {
            return run_eval(&source, print, &raw[i..], &flags, json_flag);
        }
        if saw_eval_flag {
            // Node: `-e` with no code exits 9; bare `-p` reads stdin, which
            // oam does not implement -- report rather than silently hang.
            let f = bad_flag.unwrap_or("-e");
            eprintln!(
                "oam: {f} requires an argument (reading the program from stdin is not supported)"
            );
            return ExitCode::from(9);
        }
        let saw_node_flag = i > 1;
        if i < raw.len() {
            let flag = raw[i].as_str();
            // Bare-script node shape, only when a node flag preceded it AND
            // the argument is an existing file. Node's `node script.js` shape
            // is accepted too: every tool that re-invokes the runtime through
            // process.execPath uses it (test runners, build scripts, and the
            // vendored suite's `"${process.execPath}" "${__filename}" child`).
            // A real SUBCOMMAND always wins, so `oam test` still runs the
            // test runner even if a file named `test` sits in the cwd.
            if !flag.starts_with('-') && !SUBCOMMANDS.contains(&flag) && script_is_file(flag) {
                let file = PathBuf::from(flag);
                drain_loader_warnings_on_hard_exit(json_flag);
                let outcome = run_file_with_flags(
                    &file,
                    &raw[i + 1..],
                    None,
                    oam_engine::ReplayMode::Off,
                    &flags,
                );
                report_loader_warnings(json_flag);
                return match outcome {
                    Ok(code) => ExitCode::from(code),
                    Err((diagnostics, code)) => {
                        for d in &diagnostics {
                            render(d, json_flag);
                        }
                        ExitCode::from(code)
                    }
                };
            }
        }
        // Node flags followed by an oam SUBCOMMAND (`oam --no-warnings run
        // x.js`) -- the shape child_process.fork emits as
        // [...execArgv, "run", file]. Hand clap the argv with the node
        // flags stripped, and stash them for the run to install; without
        // this, ANY fork({execArgv}) dies with a clap "unexpected argument".
        // Stash whenever anything set flags -- including NODE_OPTIONS alone,
        // where argv carries no flag at all and the run paths would
        // otherwise start with defaults.
        if saw_node_flag || from_env {
            NODE_FLAGS.set(flags.clone()).ok();
        }
        if saw_node_flag {
            // The scan skipped over any `--json` before `i` (transparent,
            // never consumed); raw[i..] alone would drop it before clap ever
            // sees it -- `oam --json cache info` ran as if --json were never
            // given (#473). Re-inject those tokens: clap's global accepts
            // --json anywhere, so placing them right after argv[0] is the
            // same flag, in front of the subcommand.
            let kept_jsons: Vec<String> = raw[1..i]
                .iter()
                .filter(|a| a.as_str() == "--json")
                .cloned()
                .collect();
            let filtered: Vec<String> = std::iter::once(raw[0].clone())
                .chain(kept_jsons)
                .chain(raw[i..].iter().cloned())
                .collect();
            let cli = Cli::parse_from(filtered);
            return dispatch(cli);
        }
    }

    // Lossy like the pre-parse above, not args(): std::env::args() panics on
    // an argument that is not valid Unicode. A script argument that does not
    // decode reaches process.argv with U+FFFD in it; a script PATH that does
    // not decode names no file and is reported as not found.
    dispatch(Cli::parse_from(lossy_args()))
}

/// Node process-level flags parsed before the subcommand, stashed for the
/// run paths to install (set at most once, before dispatch).
static NODE_FLAGS: std::sync::OnceLock<NodeFlags> = std::sync::OnceLock::new();

/// The options this process runs with (argv's and NODE_OPTIONS's, with
/// NODE_PENDING_DEPRECATION folded in), set by the first `install`: what a
/// worker_threads Worker that is given neither `env` nor `execArgv` runs with.
static PARENT_OPTIONS: std::sync::OnceLock<NodeFlags> = std::sync::OnceLock::new();

/// A non-enumerable, read-only global the JS side reads a flag from.
fn define_flag_global(name: &str, value: String) -> String {
    format!(
        "Object.defineProperty(globalThis, '{name}', \
           {{ value: {value}, writable: false, enumerable: false, configurable: false }});"
    )
}

/// The flags prelude of a new worker_threads Worker (#370), decided as node's
/// Worker constructor decides its options (src/node_worker.cc): one given
/// neither `env` nor `execArgv` (`inherit`) shares its creator's options --
/// `creator`'s, the creating worker's as it resolved them, or this process's
/// when the main thread creates it; otherwise it starts from the defaults,
/// applies NODE_PENDING_DEPRECATION and NODE_OPTIONS from the environment it
/// starts with, then `exec_argv` (its own, or its creator's process.execArgv
/// when it was given none). A worker never takes its creator's
/// per-environment flags otherwise. NODE_NO_WARNINGS is read from the
/// worker's own environment either way, as node's JS reads it from the
/// worker's process.env. The process-wide flags (`--title`,
/// `--zero-fill-buffers`) are every thread's. Returns the prelude and the
/// options the worker resolved to, for the workers it creates in turn.
fn worker_flags_js(
    creator: Option<&oam_engine::WorkerFlagsOptions>,
    inherit: bool,
    exec_argv: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> (String, oam_engine::WorkerFlagsOptions) {
    let process = PARENT_OPTIONS.get().cloned().unwrap_or_default();
    let options = if inherit {
        creator
            .and_then(|creator| creator.downcast_ref::<NodeFlags>())
            .unwrap_or(&process)
            .clone()
    } else {
        let mut options = NodeFlags {
            pending_deprecation: env("NODE_PENDING_DEPRECATION").as_deref() == Some("1"),
            ..NodeFlags::default()
        };
        if let Some(raw) = env("NODE_OPTIONS") {
            apply_node_options(&mut options, &raw);
        }
        apply_node_option_tokens(&mut options, exec_argv);
        options
    };
    let mut js = options.environment_js(env("NODE_NO_WARNINGS").as_deref() == Some("1"));
    js.push_str(&process.process_js());
    (js, std::sync::Arc::new(options))
}

fn dispatch(cli: Cli) -> ExitCode {
    let Some(command) = &cli.command else {
        return repl_command();
    };
    match command {
        Command::Repl => repl_command(),
        Command::Run {
            file,
            check,
            no_check,
            inspect,
            inspect_brk,
            record,
            replay,
            script_args,
        } => {
            let inspect = match resolve_inspect(inspect.as_deref(), inspect_brk.as_deref()) {
                Ok(value) => value,
                Err(message) => {
                    eprintln!("oam run: {message}");
                    return ExitCode::FAILURE;
                }
            };
            let replay_mode = if let Some(path) = record {
                oam_engine::ReplayMode::Record(path.clone())
            } else if let Some(path) = replay {
                oam_engine::ReplayMode::Replay(path.clone())
            } else {
                oam_engine::ReplayMode::Off
            };
            run_command(
                file,
                *check,
                *no_check,
                cli.json,
                script_args,
                inspect,
                replay_mode,
            )
        }
        Command::Test {
            paths,
            test_name_pattern,
        } => test_command(paths, test_name_pattern.as_deref(), cli.json),
        Command::Check { path, no_daemon } => check_path(path, cli.json, *no_daemon),
        Command::Daemon { action } => match action {
            DaemonAction::Status { path } => {
                let status = oam_ts::daemon::status(path);
                println!(
                    "{}",
                    serde_json::to_string(&status).expect("status serializes")
                );
                ExitCode::SUCCESS
            }
            DaemonAction::Stop { path } => {
                let stopped = oam_ts::daemon::stop(path);
                println!("{{\"stopped\":{stopped}}}");
                ExitCode::SUCCESS
            }
        },
        Command::Mcp => match oam_mcp::serve_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("oam mcp: stdio transport failed: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Serve {
            file,
            port,
            host,
            workers,
            inspect,
            inspect_brk,
        } => {
            let port = port.map(|p| p.to_string());
            let settings = serve_env_settings(port.as_deref(), host.as_deref(), |name| {
                std::env::var_os(name)
            });
            // SAFETY: single-threaded at this point (before JsRuntime::new), so
            // the process-wide env mutation races no other thread's getenv.
            unsafe {
                for (name, value) in settings {
                    std::env::set_var(name, value);
                }
            }
            let inspect = match resolve_inspect(inspect.as_deref(), inspect_brk.as_deref()) {
                Ok(value) => value,
                Err(message) => {
                    eprintln!("oam serve: {message}");
                    return ExitCode::FAILURE;
                }
            };
            if *workers > 0 {
                serve_with_workers(file, *workers, cli.json, inspect)
            } else {
                // No type check, as `oam run`'s default: a server's
                // shutdown should not wait on a checker either.
                run_command(
                    file,
                    CheckMode::Off,
                    false,
                    cli.json,
                    &[],
                    inspect,
                    oam_engine::ReplayMode::Off,
                )
            }
        }
        Command::Install {
            frozen_lockfile,
            precompile,
            allow_scripts,
            strict_scripts,
            registry,
        } => install_command(
            InstallCmd::Install,
            *frozen_lockfile,
            *precompile,
            allow_scripts,
            *strict_scripts,
            registry.as_deref(),
            cli.json,
        ),
        Command::Ci {
            precompile,
            allow_scripts,
            strict_scripts,
            registry,
        } => install_command(
            InstallCmd::Ci,
            true,
            *precompile,
            allow_scripts,
            *strict_scripts,
            registry.as_deref(),
            cli.json,
        ),
        Command::Remove {
            packages,
            no_install,
            dry_run,
        } => remove_command(packages, *no_install, *dry_run, cli.json),
        Command::Add {
            packages,
            save_dev,
            save_optional,
            save_peer,
            save_exact,
            registry,
            no_install,
            dry_run,
            allow_scripts,
            strict_scripts,
        } => add_command(
            packages,
            AddSaveOptions {
                save_dev: *save_dev,
                save_optional: *save_optional,
                save_peer: *save_peer,
                save_exact: *save_exact,
                registry: registry.as_deref(),
                no_install: *no_install,
                dry_run: *dry_run,
                lifecycle: oam_loader::install::InstallOptions {
                    allow_scripts: allow_scripts.clone(),
                    strict_scripts: *strict_scripts,
                    strict_scripts_from_env: true,
                },
            },
            cli.json,
        ),
        Command::Update {
            packages,
            registry,
            no_install,
            dry_run,
            allow_scripts,
            strict_scripts,
        } => update_command(
            packages,
            registry.as_deref(),
            *no_install,
            *dry_run,
            &oam_loader::install::InstallOptions {
                allow_scripts: allow_scripts.clone(),
                strict_scripts: *strict_scripts,
                strict_scripts_from_env: true,
            },
            cli.json,
        ),
        Command::Trust { action } => {
            let code = trust_command(action);
            // A malformed trust file is a queued loader warning (the loader
            // never prints); drain it here like every other command does.
            report_loader_warnings(cli.json);
            code
        }
        Command::Compile {
            entry,
            output,
            carrier,
            minify,
        } => {
            // Accepted and inert, so say so: a build that asked for a
            // minified payload should not finish looking as if it got one.
            if *minify {
                eprintln!(
                    "oam compile: --minify is reserved and not implemented; \
                     the source is embedded as written"
                );
            }
            compile_command(entry, output, carrier.as_deref())
        }
        Command::Cache { action } => cache_command(action, cli.json),
        Command::SelfUpdate { version, dry_run } => {
            self_update::command(version.as_deref(), *dry_run)
        }
        Command::DaemonServe { tsconfig } => match oam_ts::daemon::serve(tsconfig) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("oam type-check daemon failed: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

/// Daemon first (instant repeat checks), one-shot on ANY daemon trouble:
/// the daemon may never make checking less reliable than no daemon.
// result_large_err: cold path, deliberate — same stance as oam_loader/oam_ts.
#[allow(clippy::result_large_err)]
fn run_check(path: &Path) -> Result<Vec<Diagnostic>, Diagnostic> {
    run_check_with(path, &oam_ts::TsgoHandle::new())
}

/// [`run_check`] whose one-shot tsgo (the fallback path) is registered on
/// `handle`, so a caller that stops waiting can kill it instead of leaving
/// a type-check running after `oam run` has exited. The daemon path needs
/// no handle: its tsgo belongs to the detached daemon, which finishes the
/// check and caches it for the next run.
#[allow(clippy::result_large_err)]
fn run_check_with(path: &Path, handle: &oam_ts::TsgoHandle) -> Result<Vec<Diagnostic>, Diagnostic> {
    match oam_ts::daemon::check_via_daemon(path) {
        Ok(diagnostics) => Ok(diagnostics),
        Err(reason) => {
            // The daemon's failure is swallowed by contract; OAM_DEBUG
            // surfaces it (a daemon that cannot start otherwise costs every
            // check its spawn wait with no observable reason).
            if std::env::var_os("OAM_DEBUG").is_some_and(|v| !v.is_empty() && v != "0") {
                eprintln!("oam check: daemon unavailable ({reason}); running one-shot");
            }
            oam_ts::check_cancellable(path, handle)
        }
    }
}

/// How long warn-mode `oam run` waits for the checker after the program
/// exits: `OAM_CHECK_WAIT_MS`, default 10s (CI on a loaded box can lengthen
/// it instead of skipping tests).
fn check_wait() -> std::time::Duration {
    std::env::var("OAM_CHECK_WAIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
        .unwrap_or(std::time::Duration::from_secs(10))
}

fn error_count(diagnostics: &[Diagnostic]) -> usize {
    diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count()
}

/// The `PORT` / `HOST` values `oam serve` sets before running the entry
/// file. A flag wins. Without one, an inherited non-empty `PORT` is kept (a
/// platform that assigns the port), and an inherited `HOST` is kept only
/// when it names a bind address: an IP literal or `localhost` (an operator
/// who scoped the server to loopback). csh and tcsh export `HOST` as the
/// machine's hostname, so any other value is treated as unrelated to binding
/// and replaced by the default 0.0.0.0. `inherited` reads the environment.
fn serve_env_settings(
    port: Option<&str>,
    host: Option<&str>,
    inherited: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, String)> {
    let usable = |name: &str| {
        inherited(name).is_some_and(|v| match name {
            "HOST" => v.to_str().is_some_and(|s| {
                // An IPv6 literal may carry a zone (`fe80::1%eth0`, which
                // node's net.isIP reports as 6); `IpAddr` does not parse the
                // zone, so the address before it is checked instead.
                let ip_literal = match s.split_once('%') {
                    Some((addr, zone)) => {
                        !zone.is_empty() && addr.parse::<std::net::Ipv6Addr>().is_ok()
                    }
                    None => s.parse::<std::net::IpAddr>().is_ok(),
                };
                ip_literal || s.eq_ignore_ascii_case("localhost")
            }),
            _ => !v.is_empty(),
        })
    };
    [("PORT", port, "3000"), ("HOST", host, "0.0.0.0")]
        .into_iter()
        .filter_map(|(name, given, default)| match given {
            Some(value) => Some((name, value.to_owned())),
            None if usable(name) => None,
            None => Some((name, default.to_owned())),
        })
        .collect()
}

/// Resolve the `--inspect` / `--inspect-brk` flags into an optional
/// (address, break-on-start) pair. `--inspect-brk` wins if both are given.
/// The value is `PORT` or `HOST:PORT`; a bare port binds 127.0.0.1.
fn resolve_inspect(
    inspect: Option<&str>,
    inspect_brk: Option<&str>,
) -> Result<Option<(std::net::SocketAddr, bool)>, String> {
    let (value, brk) = match (inspect_brk, inspect) {
        (Some(v), _) => (v, true),
        (None, Some(v)) => (v, false),
        (None, None) => return Ok(None),
    };
    let with_host = if value.parse::<u16>().is_ok() {
        format!("127.0.0.1:{value}")
    } else {
        value.to_string()
    };
    let addr = with_host
        .parse::<std::net::SocketAddr>()
        .map_err(|_| format!("invalid --inspect address '{with_host}' (expected [host:]port)"))?;
    Ok(Some((addr, brk)))
}

/// `oam run` with the typed loop: strip-and-run starts immediately; the
/// checker runs concurrently (warn), gates (block), or stays off.
fn run_command(
    file: &Path,
    check: CheckMode,
    no_check: bool,
    json: bool,
    script_args: &[String],
    inspect: Option<(std::net::SocketAddr, bool)>,
    replay_mode: oam_engine::ReplayMode,
) -> ExitCode {
    drain_loader_warnings_on_hard_exit(json);
    let mode = if no_check { CheckMode::Off } else { check };
    // Only TypeScript entries are checkable; .js and .tsx flow through
    // their normal paths untouched.
    let checkable = oam_loader::classify(file) == SourceKind::TypeScript;

    if mode == CheckMode::Block && checkable {
        match run_check(file) {
            Err(failure) => {
                render(&failure, json);
                return ExitCode::FAILURE;
            }
            Ok(diagnostics) => {
                let errors = error_count(&diagnostics);
                for d in &diagnostics {
                    render(d, json);
                }
                if errors > 0 {
                    if !json {
                        eprintln!(
                            "oam run: {errors} type error(s) — not executing (--check=block)"
                        );
                    }
                    return ExitCode::FAILURE;
                }
            }
        }
    }

    // Warn mode: the check races execution on a thread; we collect it after
    // the program finishes. Execution NEVER waits for the checker to start.
    // The handle lets the deadline path below kill a one-shot tsgo the
    // checker thread still owns, so no orphan outlives this process.
    let pending = (mode == CheckMode::Warn && checkable).then(|| {
        let path = file.to_path_buf();
        let handle = oam_ts::TsgoHandle::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let checker_handle = handle.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run_check_with(&path, &checker_handle));
        });
        (rx, handle)
    });

    let outcome = run_file(file, script_args, inspect, replay_mode);
    report_loader_warnings(json);
    let exit = match outcome {
        Ok(code) => ExitCode::from(code),
        Err((diagnostics, code)) => {
            for d in &diagnostics {
                render(d, json);
            }
            // The fatal path's exit code honors 'exit'-handler mutations of
            // process.exitCode (Node parity); never 0 -- a fatal stays fatal
            // unless a handler explicitly reset it, which run_file reports.
            ExitCode::from(code)
        }
    };

    if let Some((rx, handle)) = pending {
        match rx.recv_timeout(check_wait()) {
            Ok(Ok(diagnostics)) => {
                let errors = error_count(&diagnostics);
                for d in &diagnostics {
                    render(d, json);
                }
                if errors > 0 && !json {
                    eprintln!(
                        "oam run: {errors} type error(s) (execution was not blocked; use --check=block to gate)"
                    );
                }
            }
            Ok(Err(failure)) => {
                // Checker unavailable (e.g. no tsgo): report once — never
                // fail a successful run over it. JSON mode emits the ODIF
                // (stable OAM-TS0000, the documented skip signal for tooling
                // and the e2e suite); human mode gets one quiet line. Fully
                // silent json output here masked a missing tsgo on the linux
                // builder as "typecheck ran clean".
                if json {
                    render(&failure, json);
                } else {
                    eprintln!("oam run: type check skipped: {}", failure.message);
                }
            }
            Err(_) => {
                // Checker still running when the wait deadline hit. Same
                // contract as the unavailable case above: the json stream
                // must say the check did not happen -- a silently empty
                // stream reads as "typecheck ran clean" (this exact silence
                // flaked the e2e suite under full-parallel load).
                //
                // Three honest shapes. A one-shot tsgo the checker thread
                // still owns (no tsconfig, or the daemon fell back) is
                // killed here, so it is CANCELLED, not "still running", and
                // nothing warms for the next run. Only a project with a
                // tsconfig has a daemon that finishes the work and caches
                // it. (The e2e skip commit 8d7b515 attributed its flake to
                // "daemon warmth" for a tsconfig-less fixture, which takes
                // the one-shot path -- there was never a daemon to warm.)
                let killed = handle.cancel();
                let has_tsconfig = oam_ts::find_tsconfig(file).is_some();
                let message = if killed {
                    format!(
                        "type check cancelled: it did not finish within {}ms of the program exiting \
                         (no daemon served this run); re-run `oam check {}` for results \
                         (OAM_CHECK_WAIT_MS lengthens the wait)",
                        check_wait().as_millis(),
                        file.display()
                    )
                } else if has_tsconfig {
                    "type check did not finish before the program exited (daemon warming); \
                     results are instant on the next run"
                        .to_string()
                } else {
                    format!(
                        "type check did not finish before the program exited; single-file checks \
                         have no daemon, so re-run `oam check {}` for results \
                         (OAM_CHECK_WAIT_MS lengthens the wait)",
                        file.display()
                    )
                };
                if json {
                    render(
                        &Diagnostic::new(
                            "OAM-TS0005",
                            Severity::Warning,
                            Origin::Typecheck,
                            message,
                        ),
                        json,
                    );
                } else {
                    eprintln!("oam run: {message}");
                }
            }
        }
    }
    exit
}

fn check_path(path: &Path, json: bool, no_daemon: bool) -> ExitCode {
    let result = if no_daemon {
        oam_ts::check(path)
    } else {
        run_check(path)
    };
    report_loader_warnings(json);
    match result {
        Err(failure) => {
            render(&failure, json);
            ExitCode::FAILURE
        }
        Ok(diagnostics) => {
            for d in &diagnostics {
                render(d, json);
            }
            let errors = diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .count();
            if !json {
                // Human summary only; --json stays pure JSONL.
                if errors == 0 {
                    eprintln!(
                        "oam check: clean ({} non-error diagnostic(s))",
                        diagnostics.len()
                    );
                } else {
                    eprintln!("oam check: {errors} error(s)");
                }
            }
            if errors == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// Brace/paren/bracket balance ignoring string/template and comment
/// contents — the REPL's multi-line continuation heuristic.
///
/// It is a heuristic, not a lexer, and it errs toward "balanced": a wrong
/// "balanced" hands the text to the parser, whose error is the user's to
/// read, while a wrong "unbalanced" holds the prompt in continuation mode.
/// So a `'` or `"` string ends at the end of its line unless the newline is
/// escaped (JS has no other multi-line form for them; only a template
/// spans lines), and `//` and `/* */` comments are skipped, which keeps an
/// apostrophe in a comment or in a regex literal from opening a string that
/// never closes.
fn input_balanced(source: &str) -> bool {
    let mut depth: i64 = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut block_comment = false;
    // The previous code character, so the `/` of an escaped `\/` inside a
    // regex literal is not read as the start of a comment.
    let mut prev = '\0';
    let mut chars = source.chars().peekable();
    while let Some(ch) = chars.next() {
        if block_comment {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                block_comment = false;
            }
            continue;
        }
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q || (ch == '\n' && q != '`') {
                quote = None;
            }
            continue;
        }
        match ch {
            '/' if prev != '\\' && chars.peek() == Some(&'/') => {
                // Line comment: nothing up to the newline counts.
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                prev = '\0';
                continue;
            }
            '/' if prev != '\\' && chars.peek() == Some(&'*') => {
                chars.next();
                block_comment = true;
                prev = '\0';
                continue;
            }
            '\'' | '"' | '`' => {
                quote = Some(ch);
                prev = '\0';
                continue;
            }
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth -= 1,
            _ => {}
        }
        prev = ch;
    }
    depth <= 0 && quote.is_none() && !block_comment
}

/// The typed REPL: every line runs through the oxc TypeScript strip, so
/// annotations just work. A reader thread feeds lines over a channel
/// while the main thread ticks the event loop between inputs — timers
/// and async ops stay LIVE at the prompt.
fn repl_command() -> ExitCode {
    use std::io::{BufRead, Write};

    drain_loader_warnings_on_hard_exit(false);
    // Same construction-time rule as `test_command`: `oam --permission` used to
    // drop into an all-granted REPL, so every line you pasted at the prompt ran
    // outside the sandbox you asked for.
    let flags = NODE_FLAGS.get().cloned().unwrap_or_default();
    let mut rt = oam_engine::JsRuntime::new_with_permissions(flags.permissions());
    // The REPL doesn't call execute_module/execute_cjs (which run
    // reset_run_slots and create a CoreRuntime). Init it here so
    // tick() and repl_eval() have a Tokio runtime to drive ops on.
    rt.ensure_core_runtime();
    // The process-level flags (--no-warnings and the rest), as a script run
    // gets them: the REPL used to start with none. --env-file too, and a
    // missing required file stops the REPL before it starts (exit 9, as a
    // script run and node do), so the banner waits until the files loaded.
    flags.install(&mut rt);
    if let Err(code) = flags.apply_env_files(&mut rt) {
        return ExitCode::from(code);
    }
    flags.install_exec_argv(&mut rt);
    println!(
        "oam v{} — typed REPL (TypeScript welcome; .exit or Ctrl+C to quit)",
        env!("CARGO_PKG_VERSION")
    );
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "oam".to_string());
    rt.set_process_argv(vec![exe]);

    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) => {
                    if tx.send(Some(line)).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(None); // EOF
    });

    let prompt = |continuation: bool| {
        print!("{}", if continuation { "... " } else { "> " });
        let _ = std::io::stdout().flush();
    };

    let mut buffer = String::new();
    prompt(false);
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(40)) {
            Ok(None) => break,
            Ok(Some(line)) => {
                // `.exit` and `.break` are read in continuation mode too, as
                // node's REPL reads them: they are the way out of a
                // multi-line input that will never balance.
                match line.trim() {
                    ".exit" => break,
                    ".break" => {
                        buffer.clear();
                        prompt(false);
                        continue;
                    }
                    _ => {}
                }
                if buffer.is_empty() {
                    let trimmed = line.trim();
                    match trimmed {
                        ".help" => {
                            println!(
                                ".exit  quit | .break  drop a multi-line input | .help  this | `_` holds the last value | top-level await works"
                            );
                            prompt(false);
                            continue;
                        }
                        "" => {
                            prompt(false);
                            continue;
                        }
                        _ => {}
                    }
                }
                buffer.push_str(&line);
                buffer.push('\n');
                if !input_balanced(&buffer) {
                    prompt(true);
                    continue;
                }
                let source = std::mem::take(&mut buffer);
                // Typed input: strip annotations first; oxc handles plain
                // JS identically, and its parse errors are the user's.
                let prepared =
                    match oam_loader::transpile_typescript_rich(Path::new("repl.ts"), &source) {
                        Ok(output) => output,
                        Err(e) => {
                            for d in &e.diagnostics {
                                eprintln!("{}", d.message);
                            }
                            prompt(false);
                            continue;
                        }
                    };
                match rt.repl_eval(
                    &prepared.code,
                    prepared.top_level_await,
                    &prepared.top_level_bindings,
                ) {
                    Ok(rendered) => println!("{rendered}"),
                    Err(message) => eprintln!("{message}"),
                }
                // Loader warnings queued by this line's resolution surface at
                // the prompt they belong to, not silently at REPL exit.
                report_loader_warnings(false);
                prompt(false);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Idle: keep timers/ops alive at the prompt.
                let _ = rt.tick(std::time::Duration::from_millis(25));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    report_loader_warnings(false);
    ExitCode::SUCCESS
}

/// Is this file named like a test? (*.test.* / *.spec.* / *_test.*)
fn is_test_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if !matches!(ext, "ts" | "mts" | "cts" | "js" | "mjs" | "cjs") {
        return false;
    }
    let stem = &name[..name.len() - ext.len() - 1];
    stem.ends_with(".test") || stem.ends_with(".spec") || stem.ends_with("_test")
}

/// Discover test files under `paths` (explicit files pass regardless of
/// naming; directories recurse, skipping dependency/build trees).
fn discover_test_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    const SKIP_DIRS: [&str; 6] = ["node_modules", ".git", "target", "dist", "coverage", ".oam"];
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if SKIP_DIRS.iter().any(|s| name == *s) || name.starts_with(".oam") {
                    continue;
                }
                walk(&path, out);
            } else if is_test_file(&path) {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    let roots: Vec<PathBuf> = if paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        paths.to_vec()
    };
    for root in roots {
        if root.is_file() {
            out.push(root);
        } else {
            walk(&root, &mut out);
        }
    }
    out
}

/// `oam test`: every file in a FRESH isolate (registered state cannot leak
/// across files), results rendered pretty or as ODIF JSONL from the same
/// data. Exit 0 only when every discovered test passed.
fn test_command(paths: &[PathBuf], filter: Option<&str>, json: bool) -> ExitCode {
    drain_loader_warnings_on_hard_exit(json);
    // A path the user NAMED must exist. Discovery reads a root that is not a
    // file as a directory and a directory it cannot read as empty, so a
    // mistyped path beside a real one used to be dropped and the run could
    // exit 0 having tested less than was asked for.
    let missing: Vec<&PathBuf> = paths.iter().filter(|p| !p.exists()).collect();
    if !missing.is_empty() {
        for path in &missing {
            eprintln!("oam test: no such file or directory: {}", path.display());
        }
        return ExitCode::FAILURE;
    }
    let files = discover_test_files(paths);
    if files.is_empty() {
        eprintln!(
            "oam test: no test files found (looked for *.test.* / *.spec.* / *_test.* with js/mjs/cjs/ts/mts/cts extensions)"
        );
        return ExitCode::FAILURE;
    }

    let started = std::time::Instant::now();
    let (mut pass, mut fail, mut skip, mut todo) = (0u64, 0u64, 0u64, 0u64);
    let mut file_failures = 0u64;

    for file in &files {
        if !json {
            eprintln!("{}", file.display());
        }
        // Permissions are a CONSTRUCTION-time property -- `flags.install()`
        // below cannot retrofit them, because the ops read the Arc<Permissions>
        // out of an isolate slot populated by `new_inner`. This used to call the
        // all-granted constructor with the install() call after it, so
        // `oam --permission test suspect.test.js` ran the file completely
        // unsandboxed while looking sandboxed -- worse than not offering the
        // flag, because it invites you to run untrusted tests behind it.
        let flags = NODE_FLAGS.get().cloned().unwrap_or_default();
        let mut rt = oam_engine::JsRuntime::new_with_permissions(flags.permissions());
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "oam".to_string());
        let script = std::path::absolute(file)
            .unwrap_or_else(|_| file.clone())
            .to_string_lossy()
            .into_owned();
        rt.set_process_argv(vec![exe, script]);
        // The test runner emits no 'beforeExit' at the module-eval drain --
        // Node --test emits only after the tests have run.
        rt.suppress_before_exit();
        // The rest of the node flags are install-time; each file gets a fresh
        // isolate, so install per runtime.
        flags.install(&mut rt);
        if flags.apply_env_files(&mut rt).is_err() {
            return ExitCode::from(9);
        }
        // As a script run has it: a test that forks or spawns from
        // process.execArgv hands the child the flags this run was given.
        flags.install_exec_argv(&mut rt);

        let evaluated = if rt.entry_module_kind(file) == oam_loader::ModuleKind::Cjs {
            rt.execute_cjs(file, &CliHost)
        } else {
            rt.execute_module(file, &CliHost)
        };
        if let Err(diagnostics) = evaluated {
            file_failures += 1;
            for d in &diagnostics {
                render(d, json);
            }
            continue;
        }

        let results = match rt.run_registered_tests(filter) {
            Ok(json_text) => json_text,
            Err(diagnostics) => {
                file_failures += 1;
                for d in &diagnostics {
                    render(d, json);
                }
                continue;
            }
        };
        let parsed: serde_json::Value = match serde_json::from_str(&results) {
            Ok(value) => value,
            Err(e) => {
                file_failures += 1;
                eprintln!("oam test: unreadable results from {}: {e}", file.display());
                continue;
            }
        };

        let tests = parsed["tests"].as_array().cloned().unwrap_or_default();
        if tests.is_empty() && parsed["noTestModule"].as_bool() == Some(true) && !json {
            eprintln!("  (no tests registered — does the file import 'oam:test'?)");
        }
        for t in &tests {
            let name = t["name"].as_str().unwrap_or("(unnamed)");
            let status = t["status"].as_str().unwrap_or("fail");
            let duration = t["durationMs"].as_u64().unwrap_or(0);
            match status {
                "pass" => {
                    pass += 1;
                    if !json {
                        eprintln!("  ok   {name} ({duration}ms)");
                    }
                }
                "skip" => {
                    skip += 1;
                    if !json {
                        eprintln!("  skip {name}");
                    }
                }
                "todo" => {
                    todo += 1;
                    if !json {
                        eprintln!("  todo {name}");
                    }
                }
                _ => {
                    fail += 1;
                    let message = t["error"]["message"].as_str().unwrap_or("failed");
                    if json {
                        let d = Diagnostic::new(
                            "OAM-TEST0001",
                            Severity::Error,
                            Origin::Test,
                            format!("FAIL {name}: {message}"),
                        )
                        .with_span(oam_diagnostics::Span {
                            file: file.to_string_lossy().into_owned(),
                            start: oam_diagnostics::Position { line: 1, col: 1 },
                            end: oam_diagnostics::Position { line: 1, col: 1 },
                        });
                        render(&d, true);
                    } else {
                        eprintln!("  FAIL {name} ({duration}ms)");
                        eprintln!("       {message}");
                        if let Some(stack) = t["error"]["stack"].as_str() {
                            for line in stack.lines().take(4) {
                                eprintln!("       {}", line.trim());
                            }
                        }
                    }
                }
            }
        }
    }

    // Warnings the loader queued while any file resolved or transpiled
    // (OAM-MOD0008/0009) surface before the summary, like run/check drain.
    report_loader_warnings(json);

    let elapsed = started.elapsed().as_millis();
    let failed_total = fail + file_failures;
    if json {
        // Machine summary as an ODIF info/error diagnostic, same stream.
        let d = Diagnostic::new(
            "OAM-TEST0000",
            if failed_total == 0 {
                Severity::Info
            } else {
                Severity::Error
            },
            Origin::Test,
            format!(
                "{} file(s): {pass} passed, {fail} failed, {skip} skipped, {todo} todo, {file_failures} file error(s) in {elapsed}ms",
                files.len()
            ),
        );
        render(&d, true);
    } else {
        eprintln!();
        eprintln!(
            "{} file(s): {pass} passed, {fail} failed, {skip} skipped, {todo} todo{} ({elapsed}ms)",
            files.len(),
            if file_failures > 0 {
                format!(", {file_failures} file error(s)")
            } else {
                String::new()
            }
        );
    }
    if failed_total == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Render one diagnostic. JSON mode is the machine-facing source of truth;
/// the pretty form is a projection of the same Diagnostic, never a fork.
fn render(d: &Diagnostic, json: bool) {
    if json {
        eprintln!("{}", d.to_jsonl());
    } else if d.code == "OAM-RT0005" {
        // An uncaught user exception is reported in Node's format (source
        // frame + stack + own properties). Wrapping it in `error[CODE]:`
        // would bury the stack and break the `^Error:` line tools grep for.
        eprint!("{}", d.message);
    } else {
        let label = match d.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        };
        let loc = d
            .spans
            .first()
            .map(|s| format!(" ({}:{}:{})", s.file, s.start.line, s.start.col))
            .unwrap_or_default();
        eprintln!("{label}[{}]: {}{}", d.code, d.message, loc);
    }
}

/// Drain the loader's deferred warnings (a tsconfig that does not parse, a
/// package `extends` it cannot resolve yet) through `render`, so they reach
/// stderr as ODIF like every other diagnostic -- never as prose that breaks
/// the --json JSONL contract. Called once per command, after the work that
/// could have queued them.
fn report_loader_warnings(json: bool) {
    for d in oam_loader::take_warnings() {
        render(&d, json);
    }
}

/// [`report_loader_warnings`], also reporting whether any drained warning was
/// queued as an ERROR -- which the loader does only for a malformed trust
/// file under `--strict-scripts` / `OAM_STRICT_SCRIPTS=1`. The caller folds
/// that into its exit code.
///
/// A hard exit (`process.exit()` inside a lifecycle script's child does not
/// affect the parent, and install runs no in-process JS) cannot skip this
/// drain: install reaches it before the outcome is classified.
fn report_loader_warnings_with_errors(json: bool) -> bool {
    let mut saw_error = false;
    for d in oam_loader::take_warnings() {
        saw_error |= d.severity == Severity::Error;
        render(&d, json);
    }
    saw_error
}

/// Ensure queued loader warnings survive a HARD exit. `process.exit()` tears
/// the process down from inside the op -- the normal end-of-command drain
/// never runs -- so every command that constructs a JsRuntime registers the
/// drain with the same exit-cleanup mechanism `run_eval` uses for its temp
/// file. The sink drain is take-based, so the normal epilogue and this hook
/// can never double-print.
fn drain_loader_warnings_on_hard_exit(json: bool) {
    oam_engine::register_exit_hook(move || report_loader_warnings(json));
}

/// Which command the user invoked: `oam install` (may resolve and rewrite the
/// lockfile unless `--frozen-lockfile` was given) or `oam ci` (always frozen).
/// Diagnostics and the summary line name the command the user actually typed
/// rather than a flag they never passed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InstallCmd {
    Install,
    Ci,
}

impl InstallCmd {
    fn name(self) -> &'static str {
        match self {
            InstallCmd::Install => "install",
            InstallCmd::Ci => "ci",
        }
    }
}

/// `oam install`: frozen-lockfile package install from package-lock.json v3.
/// Brings `package-lock.json` up to date with `package.json`, or reports why it
/// cannot be.
///
/// Returns `Some(exit code)` when the install must not proceed: a frozen run
/// with a stale lockfile, a manifest or lockfile that cannot be read, a refused
/// project shape, or a resolution failure. `None` means the lockfile now
/// describes the project and the caller can reify from it.
///
/// The check itself is [`oam_pkg::plan::lockfile_is_current`] -- npm's rule,
/// comparing the four root dependency maps. Resolving only happens when that
/// says the lockfile is stale, so a warm `oam install` does no network work at
/// all.
///
/// When it does resolve, the pins from the existing lockfile are passed in, so
/// a version that still satisfies its range keeps its version. That is what
/// makes an install after a one-line `package.json` edit rewrite one edge
/// rather than the whole tree.
fn make_lockfile_current(
    project_dir: &Path,
    cmd: InstallCmd,
    frozen: bool,
    registry_url: Option<&str>,
    json: bool,
) -> Option<ExitCode> {
    let manifest_path = project_dir.join("package.json");
    let lock_path = project_dir.join("package-lock.json");

    // A frozen run must not touch the lockfile, so a missing one is a failure
    // rather than something to create. Checked before the manifest existence
    // return below so a frozen run in an empty directory reports this
    // command-correct refusal instead of falling through to the installer's
    // wording.
    if frozen && !lock_path.is_file() {
        let message = if cmd == InstallCmd::Ci {
            format!(
                "oam ci needs a committed lockfile, but {} does not exist; run `oam install` \
                 once to create it, or commit package-lock.json",
                lock_path.display()
            )
        } else {
            format!(
                "--frozen-lockfile was given but {} does not exist; run `oam install` \
                 without it once, or commit a lockfile",
                lock_path.display()
            )
        };
        render(
            &Diagnostic::new("OAM-PKG0019", Severity::Error, Origin::Install, message),
            json,
        );
        return Some(ExitCode::FAILURE);
    }

    // No package.json: there is nothing to be out of date with, so the
    // lockfile is taken as-is and the reify path below handles it. A project
    // directory holding only a lockfile is a real shape (a lockfile-only
    // checkout, and several tests), and refusing it here would be a
    // regression rather than a safety check. Checked by existence rather than
    // by matching the read error, so a *corrupt* package.json still fails
    // loudly below.
    if !manifest_path.is_file() {
        return None;
    }
    let manifest = match oam_pkg::manifest::Manifest::read(&manifest_path) {
        Ok(manifest) => manifest,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0010",
                    Severity::Error,
                    Origin::Install,
                    format!("cannot read {}: {e}", manifest_path.display()),
                ),
                json,
            );
            return Some(ExitCode::FAILURE);
        }
    };

    let mut lock = if lock_path.is_file() {
        match oam_pkg::lockdoc::LockDoc::read(&lock_path) {
            Ok(lock) => lock,
            Err(e) => {
                render(
                    &Diagnostic::new(
                        "OAM-PKG0011",
                        Severity::Error,
                        Origin::Install,
                        format!("cannot read {}: {e}", lock_path.display()),
                    ),
                    json,
                );
                return Some(ExitCode::FAILURE);
            }
        }
    } else {
        oam_pkg::lockdoc::LockDoc::new(oam_pkg::json::Style::npm_default())
    };

    // The whole decision: is the lockfile's root still what the manifest asks
    // for? A current lockfile means no network, no resolve, no write -- for
    // both frozen and non-frozen runs.
    let stale = match oam_pkg::plan::lockfile_is_current(&manifest, &lock) {
        Ok(()) => return None,
        Err(stale) => stale,
    };

    if frozen {
        let message = if cmd == InstallCmd::Ci {
            format!(
                "oam ci needs the lockfile to match package.json, but it is out of date: \
                 {}. Run `oam install` to update it, then commit it.",
                stale.message()
            )
        } else {
            format!(
                "--frozen-lockfile was given but the lockfile is out of date: {}. Run \
                 `oam install` without it to update the lockfile, then commit it.",
                stale.message()
            )
        };
        render(
            &Diagnostic::new("OAM-PKG0020", Severity::Error, Origin::Install, message),
            json,
        );
        return Some(ExitCode::FAILURE);
    }

    if !json {
        eprintln!("oam install: updating the lockfile ({})", stale.message());
    }

    // Resolve from the manifest, reusing the lockfile's pins.
    let root = match oam_pkg::plan::root_request(&manifest) {
        Ok(root) => root,
        Err(e) => {
            let code = match &e {
                oam_pkg::resolve::ResolveError::Unsupported { .. } => "OAM-PKG0012",
                oam_pkg::resolve::ResolveError::UnsupportedSpec { .. } => "OAM-PKG0015",
                _ => "OAM-PKG0018",
            };
            render(
                &Diagnostic::new(
                    code,
                    Severity::Error,
                    Origin::Install,
                    format!("{e}. Nothing was changed."),
                ),
                json,
            );
            return Some(ExitCode::FAILURE);
        }
    };

    // Nothing to resolve: an empty project has an empty tree, and asking the
    // registry about nothing would be a pointless round trip.
    if root.dependencies.is_empty()
        && root.dev_dependencies.is_empty()
        && root.optional_dependencies.is_empty()
        && root.peer_dependencies.is_empty()
    {
        if let Err(e) = write_lockfile_from_tree(&mut lock, &manifest, &empty_tree(&root)) {
            render(
                &Diagnostic::new(
                    "OAM-PKG0011",
                    Severity::Error,
                    Origin::Install,
                    format!("cannot write the lockfile: {e}"),
                ),
                json,
            );
            return Some(ExitCode::FAILURE);
        }
        if let Err(e) = lock.write_atomic(&lock_path) {
            render(
                &Diagnostic::new(
                    "OAM-PKG0011",
                    Severity::Error,
                    Origin::Install,
                    format!("cannot write {}: {e}", lock_path.display()),
                ),
                json,
            );
            return Some(ExitCode::FAILURE);
        }
        return None;
    }

    let client = match oam_loader::install::http_client_builder().build() {
        Ok(client) => client,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0016",
                    Severity::Error,
                    Origin::Install,
                    format!("could not build the HTTP client: {e}"),
                ),
                json,
            );
            return Some(ExitCode::FAILURE);
        }
    };
    let npmrc = match load_npmrc(project_dir, json) {
        Ok(npmrc) => npmrc,
        Err(code) => return Some(code),
    };
    let registry = match build_registry(&npmrc, registry_url, None, client) {
        Ok(registry) => registry,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0016",
                    Severity::Error,
                    Origin::Install,
                    format!("{e}"),
                ),
                json,
            );
            return Some(ExitCode::FAILURE);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0016",
                    Severity::Error,
                    Origin::Install,
                    format!("could not start the async runtime: {e}"),
                ),
                json,
            );
            return Some(ExitCode::FAILURE);
        }
    };

    let pins = oam_pkg::plan::lockfile_pins(&lock);
    let mut source = oam_pkg::registry::ClientSource::new(&registry, &runtime, 2);
    // Nothing here is explicit: this is a reconcile, not a user naming a
    // version, so a satisfying pin wins over a fresh pick.
    let tree = match oam_pkg::resolve::resolve(
        &root,
        &mut source,
        &oam_pkg::pick::EngineEnv::node(oam_engine::NODE_VERSION),
        &pins,
        &[],
    ) {
        Ok(tree) => {
            report_skipped_resolve(&tree, json);
            tree
        }
        Err(e) => {
            let code = match &e {
                oam_pkg::resolve::ResolveError::Unsupported { .. } => "OAM-PKG0012",
                oam_pkg::resolve::ResolveError::UnsupportedSpec { .. } => "OAM-PKG0015",
                oam_pkg::resolve::ResolveError::NoMatch { .. } => "OAM-PKG0017",
                _ => "OAM-PKG0018",
            };
            render(
                &Diagnostic::new(
                    code,
                    Severity::Error,
                    Origin::Install,
                    format!("{e}. Nothing was changed."),
                ),
                json,
            );
            return Some(ExitCode::FAILURE);
        }
    };

    if let Err(e) = write_lockfile_from_tree(&mut lock, &manifest, &tree) {
        render(
            &Diagnostic::new(
                "OAM-PKG0011",
                Severity::Error,
                Origin::Install,
                format!("cannot rewrite the lockfile: {e}. Nothing was changed."),
            ),
            json,
        );
        return Some(ExitCode::FAILURE);
    }
    if let Err(e) = lock.write_atomic(&lock_path) {
        render(
            &Diagnostic::new(
                "OAM-PKG0011",
                Severity::Error,
                Origin::Install,
                format!("cannot write {}: {e}", lock_path.display()),
            ),
            json,
        );
        return Some(ExitCode::FAILURE);
    }
    if !json {
        eprintln!(
            "oam install: wrote {} package(s) to {}",
            tree.live().len(),
            lock_path.display()
        );
    }
    None
}

/// A tree with only a root, for a project that asks for nothing.
///
/// `resolve` is not called: with no dependencies there are no edges to satisfy,
/// and asking a registry about an empty set would be a round trip that cannot
/// change the answer.
fn empty_tree(root: &oam_pkg::resolve::RootManifest) -> oam_pkg::resolve::Tree {
    use oam_pkg::resolve::{Node, Tree};
    use std::collections::BTreeMap;
    Tree {
        nodes: vec![Node {
            name: root.name.clone().unwrap_or_else(|| "root".to_owned()),
            version: oam_pkg::semver::Version::parse_loose(
                root.version.as_deref().unwrap_or("0.0.0"),
            )
            .unwrap_or_else(|_| oam_pkg::semver::Version::parse("0.0.0").expect("a valid version")),
            manifest: serde_json::Value::Object(serde_json::Map::new()),
            resolved: None,
            integrity: None,
            parent: None,
            children: BTreeMap::new(),
            edges_out: BTreeMap::new(),
            is_root: true,
            dev: false,
            optional: false,
        }],
        skipped: Vec::new(),
    }
}

/// Reads the layered `.npmrc` once per command (a project file over the user
/// one). A strict failure from the project file (a `registry=` value that is
/// not a usable URL, or a credential key with no host) is rendered as
/// OAM-PKG0025 and fails the command: falling back to the public registry on
/// a typo would send the request, and no credential, to the wrong host.
fn load_npmrc(project_dir: &Path, json: bool) -> Result<oam_pkg::npmrc::Npmrc, ExitCode> {
    oam_pkg::npmrc::Npmrc::layered(project_dir, &|key| std::env::var(key).ok()).map_err(|e| {
        render(
            &Diagnostic::new(
                "OAM-PKG0025",
                Severity::Error,
                Origin::Install,
                format!("{e}. Nothing was changed."),
            ),
            json,
        );
        ExitCode::FAILURE
    })
}

/// Builds the registry a package command talks to: `explicit` when the user
/// passed `--registry`, else the `.npmrc`'s registry for the package being
/// fetched (a scope's own registry over the default), else npm's public one.
///
/// `npmrc` is the already-parsed [`load_npmrc`] result; its ignored keys are
/// reported separately by [`report_ignored_npmrc_keys`], because `oam install`
/// with a current lockfile never builds a registry yet still fetches tarballs
/// without the proxy/TLS settings the `.npmrc` asked for.
///
/// The credential is resolved for the chosen base URL specifically, so a
/// private host's token is never attached to a request to a different host.
fn build_registry(
    npmrc: &oam_pkg::npmrc::Npmrc,
    explicit: Option<&str>,
    package: Option<&str>,
    client: reqwest::Client,
) -> Result<oam_pkg::registry::Registry, oam_pkg::registry::RegistryClientError> {
    // `--registry` wins outright; otherwise a scope's registry, then the
    // default from `.npmrc`. `package` is the name being fetched when the
    // caller knows it (a scoped registry applies to that scope alone).
    let base = explicit.or_else(|| {
        package
            .and_then(|name| npmrc.registry_for(name))
            .or(npmrc.registry())
    });
    let registry = oam_pkg::registry::Registry::new(base, client)?;
    // Resolve the credential against the registry's OWN base, which is the
    // whole point: a token scoped to another host must not be sent here.
    let credential = npmrc.credential_for(registry.base());
    // The ETag packument cache sits beside the tarball cache. It is a pure
    // accelerator: a registry with a credential never uses it, and every
    // filesystem failure is a silent miss (see oam_pkg::packument_cache).
    let packument_dir = oam_pkg::packument_cache::active_dir(packument_cache_dir());
    Ok(registry
        .with_credential(credential)
        .with_cache_dir(packument_dir))
}

/// The packument cache directory: `<cache dir>/packuments` beside the
/// tarball cache, derived the same way (`oam_loader::tarball_cache::dir`'s
/// parent rule: the transpile subdir's parent is the cache root). `None` when
/// no safe cache root could be established.
fn packument_cache_dir() -> Option<std::path::PathBuf> {
    let transpile = oam_loader::transpile_cache::dir()?;
    Some(transpile.parent()?.join("packuments"))
}

/// Drains the layered `.npmrc`'s ignored keys to stderr as OAM-PKG0023: a
/// `proxy=` line oam is not honouring is the kind of thing a user must be
/// told, not silently unproxied. Called once per package command, before any
/// request goes out.
fn report_ignored_npmrc_keys(npmrc: &oam_pkg::npmrc::Npmrc, json: bool) {
    for ignored in npmrc.ignored_keys() {
        render(
            &Diagnostic::new(
                "OAM-PKG0023",
                Severity::Warning,
                Origin::Install,
                format!(
                    ".npmrc sets {ignored}, which oam does not honour; the request goes out \
                     without it"
                ),
            ),
            json,
        );
    }
    for invalid in npmrc.invalid_keys() {
        render(
            &Diagnostic::new(
                "OAM-PKG0023",
                Severity::Warning,
                Origin::Install,
                format!(
                    ".npmrc sets {invalid} to a value that is not a usable registry URL; \
                     that entry was skipped"
                ),
            ),
            json,
        );
    }
}

/// Reports each transitive dependency spec the resolver could not model
/// (git, tarball, file, alias): the lockfile leaves it out, so the user is
/// told by name rather than silently given a tree missing a dependency.
fn report_skipped_resolve(tree: &oam_pkg::resolve::Tree, json: bool) {
    for skipped in &tree.skipped {
        render(
            &Diagnostic::new(
                "OAM-PKG0024",
                Severity::Warning,
                Origin::Install,
                format!(
                    "{} depends on {}@{}, which oam cannot resolve ({}); it was left out of \
                     the lockfile",
                    skipped.requester, skipped.name, skipped.spec, skipped.reason
                ),
            ),
            json,
        );
    }
}

/// `oam install`: reify the lockfile, resolving it first when it is stale.
fn install_command(
    cmd: InstallCmd,
    frozen_lockfile: bool,
    precompile: bool,
    allow_scripts: &[String],
    strict_scripts_flag: bool,
    registry: Option<&str>,
    json: bool,
) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dir = project_root(&cwd);

    // Up front, not inside the registry build: a current lockfile skips the
    // resolve entirely, but the tarball fetch below still ignores these keys.
    // A strict project `.npmrc` error fails the command here rather than
    // silently falling back to the public registry.
    let npmrc = match load_npmrc(&project_dir, json) {
        Ok(npmrc) => npmrc,
        Err(code) => return code,
    };
    report_ignored_npmrc_keys(&npmrc, json);

    // Non-frozen: make the lockfile current first, then reify from it. Frozen:
    // refuse unless it is already current, which is the CI contract -- a lock
    // that does not describe package.json must fail the build, not be quietly
    // rewritten.
    if let Some(code) = make_lockfile_current(&project_dir, cmd, frozen_lockfile, registry, json) {
        return code;
    }

    let options = oam_loader::install::InstallOptions {
        allow_scripts: allow_scripts.to_vec(),
        strict_scripts: strict_scripts_flag,
        strict_scripts_from_env: true,
    };
    let result = oam_loader::install::install_with_options(
        &project_dir,
        frozen_lockfile,
        precompile,
        &options,
    );
    // Deferred loader warnings queued during the install (a package tsconfig
    // the --precompile pass consulted, a malformed trust file) drain before
    // the summary, like run/check drain theirs. A malformed trust file under
    // --strict-scripts is queued as an Error and fails the install below.
    let loader_error = report_loader_warnings_with_errors(json);
    match result {
        Ok(outcome) => {
            let (installed, elapsed, errors) = match outcome {
                oam_loader::install::InstallOutcome::Complete(summary) => {
                    (summary.packages_installed, summary.elapsed, Vec::new())
                }
                oam_loader::install::InstallOutcome::Partial {
                    installed,
                    elapsed,
                    errors,
                } => (installed, elapsed, errors),
            };
            // Render any diagnostics FIRST so the user sees per-package
            // failures / bin-shim warnings before the success summary line --
            // otherwise the summary at the bottom is the last thing on
            // screen and a reader skimming the tail can miss errors that
            // scrolled off above the "installed N package(s)" line.
            for d in &errors {
                render(d, json);
            }
            if json {
                let d = Diagnostic::new(
                    "OAM-PKG0000",
                    Severity::Info,
                    Origin::Install,
                    format!(
                        "installed {} package(s) in {:.1}s",
                        installed,
                        elapsed.as_secs_f64()
                    ),
                );
                render(&d, true);
            } else {
                eprintln!(
                    "oam {}: {} package(s) in {:.1}s",
                    cmd.name(),
                    installed,
                    elapsed.as_secs_f64()
                );
            }
            // Only Severity::Error diagnostics fail the install -- a
            // bin-shim PKG0005 (Severity::Warning) is informational and
            // matches npm behavior of warning + exit 0. install.rs emits
            // PKG0005 with Severity::Warning explicitly, and PKG0007 with
            // Severity::Error only under --strict-scripts / OAM_STRICT_SCRIPTS=1.
            let has_fatal = loader_error || errors.iter().any(|d| d.severity == Severity::Error);
            if has_fatal {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(diagnostics) => {
            for d in &diagnostics {
                render(d, json);
            }
            ExitCode::FAILURE
        }
    }
}

/// `oam remove`: drop packages from `package.json` and the lockfile, then
/// reconcile `node_modules`.
///
/// Order matters and is deliberate. Both documents are edited in memory and
/// written before anything touches `node_modules`, so a project whose
/// lockfile and manifest disagree with the disk is recoverable with one
/// `oam install`; the reverse (a pruned tree with the old lockfile) is not.
/// A refusal from the transform happens before either write.
fn remove_command(packages: &[String], no_install: bool, dry_run: bool, json: bool) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dir = project_root(&cwd);
    let manifest_path = project_dir.join("package.json");
    let lock_path = project_dir.join("package-lock.json");

    let mut manifest = match oam_pkg::manifest::Manifest::read(&manifest_path) {
        Ok(manifest) => manifest,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0010",
                    Severity::Error,
                    Origin::Install,
                    format!("cannot read {}: {e}", manifest_path.display()),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };
    let mut lock = match oam_pkg::lockdoc::LockDoc::read(&lock_path) {
        Ok(lock) => lock,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0011",
                    Severity::Error,
                    Origin::Install,
                    format!(
                        "cannot read {}: {e} (run `oam install` to generate one)",
                        lock_path.display()
                    ),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };

    // Dry run: do the transform in memory and report, writing nothing.
    if dry_run {
        let removal = match oam_pkg::remove::remove(&mut manifest, &mut lock, packages) {
            Ok(removal) => removal,
            Err(e) => return remove_failure(&e, json),
        };
        report_removal(&removal, json, true);
        return ExitCode::SUCCESS;
    }

    let removal = match oam_pkg::remove::remove_and_write(
        &mut manifest,
        &mut lock,
        packages,
        &manifest_path,
        &lock_path,
    ) {
        Ok(removal) => removal,
        Err(e) => return remove_failure(&e, json),
    };
    report_removal(&removal, json, false);

    // An absent name is a no-op, not a failure: nothing changed, so there is
    // nothing to reconcile and npm exits 0 here too.
    if removal.removed.is_empty() {
        return ExitCode::SUCCESS;
    }

    if no_install {
        return ExitCode::SUCCESS;
    }

    // Reify: `oam install` prunes any package directory the lockfile no
    // longer names, so this both removes the dropped packages and leaves the
    // survivors alone. It is the same engine every other command uses, which
    // is what keeps the tree and the lockfile from drifting.
    //
    // `strict_scripts_from_env: false`: the removal is already written above,
    // so `OAM_STRICT_SCRIPTS=1` must not fail here on an untrusted package
    // that survives in the tree. The variable gates `install`/`add`/`update`.
    let result = oam_loader::install::install_with_options(
        &project_dir,
        true,
        false,
        &oam_loader::install::InstallOptions {
            strict_scripts_from_env: false,
            ..Default::default()
        },
    );
    let loader_error = report_loader_warnings_with_errors(json);
    match result {
        Ok(outcome) => {
            let (installed, errors) = match outcome {
                oam_loader::install::InstallOutcome::Complete(summary) => {
                    (summary.packages_installed, Vec::new())
                }
                oam_loader::install::InstallOutcome::Partial {
                    installed, errors, ..
                } => (installed, errors),
            };
            for d in &errors {
                render(d, json);
            }
            if json {
                render(
                    &Diagnostic::new(
                        "OAM-PKG0000",
                        Severity::Info,
                        Origin::Install,
                        format!("reconciled node_modules: {installed} package(s) present"),
                    ),
                    true,
                );
            } else {
                eprintln!("oam remove: reconciled node_modules ({installed} package(s))");
            }

            // The `.bin` shims of the packages that just went are dangling
            // links to deleted files -- the shell finds them and then fails.
            // `link_bins` only ever creates shims, so they are swept here,
            // on the explicit-removal path where the lockfile is the whole
            // truth about what should exist.
            let swept = oam_loader::install::prune_stale_bins(&project_dir);
            if !swept.is_empty() && !json {
                eprintln!(
                    "oam remove: removed {} stale .bin shim(s): {}",
                    swept.len(),
                    swept.join(", ")
                );
            }

            if loader_error || errors.iter().any(|d| d.severity == Severity::Error) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(diagnostics) => {
            for d in &diagnostics {
                render(d, json);
            }
            ExitCode::FAILURE
        }
    }
}

/// Renders a refused removal. The transform's refusals name a shape the
/// command cannot model; they are errors, not warnings, because nothing was
/// changed and the user has to do something else.
fn remove_failure(e: &oam_pkg::remove::RemoveError, json: bool) -> ExitCode {
    let message = match e {
        oam_pkg::remove::RemoveError::Unsupported { what } => {
            format!("{what}. Nothing was changed.")
        }
        other => format!("{other}. Nothing was changed."),
    };
    render(
        &Diagnostic::new("OAM-PKG0012", Severity::Error, Origin::Install, message),
        json,
    );
    ExitCode::FAILURE
}

/// Reports what a removal did. `dry_run` changes only the wording, so a
/// reader is never told a file changed when it did not.
fn report_removal(removal: &oam_pkg::remove::Removal, json: bool, dry_run: bool) {
    let prefix = if dry_run { "would remove" } else { "removed" };
    for name in &removal.absent {
        // Not an error: npm reports this and exits 0.
        render(
            &Diagnostic::new(
                "OAM-PKG0013",
                Severity::Warning,
                Origin::Install,
                format!("{name} is not a dependency of this project; nothing to do"),
            ),
            json,
        );
    }
    if json {
        render(
            &Diagnostic::new(
                "OAM-PKG0000",
                Severity::Info,
                Origin::Install,
                format!(
                    "{prefix} {} package(s), pruned {} entr(ies) from the lockfile",
                    removal.removed.len(),
                    removal.pruned.len()
                ),
            ),
            true,
        );
    } else {
        for name in &removal.removed {
            eprintln!("oam remove: {prefix} {name}");
        }
        if !removal.pruned.is_empty() {
            eprintln!(
                "oam remove: {} entr(ies) no longer reachable: {}",
                removal.pruned.len(),
                removal.pruned.join(", ")
            );
        }
    }
}

/// `oam add`: resolve packages, write both documents, then install.
///
/// The order mirrors `oam remove` and is deliberate: the manifest and the
/// lockfile are written before `node_modules` is touched, so an interrupted
/// run is recoverable with one `oam install`; the reverse (a tree built from a
/// lockfile that was never written) is not. A refusal from the resolver
/// happens before either write.
fn add_command(packages: &[String], options: AddSaveOptions<'_>, json: bool) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dir = project_root(&cwd);
    let manifest_path = project_dir.join("package.json");
    let lock_path = project_dir.join("package-lock.json");

    let mut manifest = match oam_pkg::manifest::Manifest::read(&manifest_path) {
        Ok(manifest) => manifest,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0010",
                    Severity::Error,
                    Origin::Install,
                    format!("cannot read {}: {e}", manifest_path.display()),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };

    // The root's dependency request, as `resolve` wants it. Read through
    // `oam_pkg`'s own parser so a shape it refuses is refused here too.
    let root_manifest = match oam_pkg::plan::root_request(&manifest) {
        Ok(root) => root,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0012",
                    Severity::Error,
                    Origin::Install,
                    format!("{e}. Nothing was changed."),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };

    // The specs the user typed, parsed once. A spec this crate cannot model is
    // refused before any request is made.
    let mut requested: Vec<(String, String)> = Vec::new();
    for arg in packages {
        match oam_pkg::spec::Spec::parse(arg, oam_pkg::spec::Platform::HOST) {
            Ok(spec) => {
                let Some(name) = spec.name() else {
                    render(
                        &Diagnostic::new(
                            "OAM-PKG0014",
                            Severity::Error,
                            Origin::Install,
                            format!("{arg:?} names no package"),
                        ),
                        json,
                    );
                    return ExitCode::FAILURE;
                };
                if !spec.kind().is_registry() {
                    render(
                        &Diagnostic::new(
                            "OAM-PKG0015",
                            Severity::Error,
                            Origin::Install,
                            format!(
                                "{arg}: {} dependencies are not supported yet (registry \
                                 versions, ranges and tags only). Nothing was changed.",
                                spec.kind().name()
                            ),
                        ),
                        json,
                    );
                    return ExitCode::FAILURE;
                }
                if matches!(spec.kind(), oam_pkg::spec::SpecKind::Alias(_)) {
                    render(
                        &Diagnostic::new(
                            "OAM-PKG0015",
                            Severity::Error,
                            Origin::Install,
                            format!(
                                "{arg}: alias dependencies are not supported yet (registry \
                                 versions, ranges and tags only). Nothing was changed."
                            ),
                        ),
                        json,
                    );
                    return ExitCode::FAILURE;
                }
                requested.push((name.to_owned(), spec.raw_spec().to_owned()));
            }
            Err(e) => {
                render(
                    &Diagnostic::new(
                        "OAM-PKG0015",
                        Severity::Error,
                        Origin::Install,
                        format!("{arg}: {e}. Nothing was changed."),
                    ),
                    json,
                );
                return ExitCode::FAILURE;
            }
        }
    }

    // The lockfile: an existing one supplies the pins that keep this from
    // churning versions the user did not ask about. A missing one is fine --
    // `oam add` creates it, which is the difference from `oam install`.
    let mut lock = if lock_path.is_file() {
        match oam_pkg::lockdoc::LockDoc::read(&lock_path) {
            Ok(lock) => lock,
            Err(e) => {
                render(
                    &Diagnostic::new(
                        "OAM-PKG0011",
                        Severity::Error,
                        Origin::Install,
                        format!("cannot read {}: {e}", lock_path.display()),
                    ),
                    json,
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        oam_pkg::lockdoc::LockDoc::new(oam_pkg::json::Style::npm_default())
    };

    // The pins from the lockfile, so a satisfying version is reused.
    let pins = oam_pkg::plan::lockfile_pins(&lock);

    // The root request plus what the user asked for: an `oam add foo` adds the
    // edge even when the manifest does not list it yet.
    let mut root = root_manifest;
    for (name, spec) in &requested {
        let effective = if spec == "*" || spec.is_empty() {
            "latest".to_owned()
        } else {
            spec.clone()
        };
        root.dependencies.retain(|(n, _)| n != name);
        root.dev_dependencies.retain(|(n, _)| n != name);
        root.optional_dependencies.retain(|(n, _)| n != name);
        root.peer_dependencies.retain(|(n, _)| n != name);
        root.dependencies.push((name.clone(), effective));
    }

    // Resolve against the registry. The client is the installer's, so there is
    // one TLS setup and one user agent for every network call oam makes.
    let client = match oam_loader::install::http_client_builder().build() {
        Ok(client) => client,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0016",
                    Severity::Error,
                    Origin::Install,
                    format!("could not build the HTTP client: {e}"),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };
    // `.npmrc` decides the base when `--registry` is absent, and a spec for a
    // scoped package picks up that scope's registry.
    let scoped_name = packages.first().map(String::as_str);
    let npmrc = match load_npmrc(&project_dir, json) {
        Ok(npmrc) => npmrc,
        Err(code) => return code,
    };
    report_ignored_npmrc_keys(&npmrc, json);
    let registry = match build_registry(&npmrc, options.registry, scoped_name, client) {
        Ok(registry) => registry,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0016",
                    Severity::Error,
                    Origin::Install,
                    format!("{e}"),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0016",
                    Severity::Error,
                    Origin::Install,
                    format!("could not start the async runtime: {e}"),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };

    let explicit: Vec<String> = requested.iter().map(|(name, _)| name.clone()).collect();
    let mut source = oam_pkg::registry::ClientSource::new(&registry, &runtime, 2);
    let tree = match oam_pkg::resolve::resolve(&root, &mut source, &engine_env(), &pins, &explicit)
    {
        Ok(tree) => {
            report_skipped_resolve(&tree, json);
            tree
        }
        Err(e) => {
            let (code, message) = match &e {
                oam_pkg::resolve::ResolveError::Unsupported { .. } => {
                    ("OAM-PKG0012", e.to_string())
                }
                oam_pkg::resolve::ResolveError::UnsupportedSpec { .. } => {
                    ("OAM-PKG0015", e.to_string())
                }
                oam_pkg::resolve::ResolveError::NoMatch { .. } => ("OAM-PKG0017", e.to_string()),
                _ => ("OAM-PKG0018", e.to_string()),
            };
            render(
                &Diagnostic::new(
                    code,
                    Severity::Error,
                    Origin::Install,
                    format!("{message}. Nothing was changed."),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };

    // Write the manifest: the range npm would record for each requested name.
    let prefix = if options.save_exact {
        oam_pkg::save::SavePrefix::exact()
    } else {
        oam_pkg::save::SavePrefix::caret()
    };
    let mut saved: Vec<(String, oam_pkg::save::SaveType, String)> = Vec::new();
    for (name, spec) in &requested {
        let Some(index) = tree.at_key(&format!("node_modules/{name}")) else {
            render(
                &Diagnostic::new(
                    "OAM-PKG0018",
                    Severity::Error,
                    Origin::Install,
                    format!("{name} was resolved but not placed; this is a bug in oam"),
                ),
                json,
            );
            return ExitCode::FAILURE;
        };
        let version = tree.nodes[index].version.clone();
        let range = match oam_pkg::save::save_spec(name, spec, &version, &prefix) {
            Ok(range) => range,
            Err(e) => {
                render(
                    &Diagnostic::new(
                        "OAM-PKG0015",
                        Severity::Error,
                        Origin::Install,
                        format!("{e}. Nothing was changed."),
                    ),
                    json,
                );
                return ExitCode::FAILURE;
            }
        };
        let save_type = options.save_type(&manifest, name);
        if let Err(e) = manifest.set_dep(save_type.kind(), name, &range) {
            render(
                &Diagnostic::new(
                    "OAM-PKG0010",
                    Severity::Error,
                    Origin::Install,
                    format!("cannot write {name} into package.json: {e}"),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
        saved.push((name.clone(), save_type, range));
    }

    // Rewrite the lockfile from the resolved tree: every entry the tree holds,
    // with the root entry mirroring the manifest.
    if let Err(e) = write_lockfile_from_tree(&mut lock, &manifest, &tree) {
        render(
            &Diagnostic::new(
                "OAM-PKG0011",
                Severity::Error,
                Origin::Install,
                format!("cannot rewrite the lockfile: {e}. Nothing was changed."),
            ),
            json,
        );
        return ExitCode::FAILURE;
    }

    if !json {
        for (name, save_type, range) in &saved {
            eprintln!("oam add: {name}@{range} -> {}", save_type.as_str());
        }
    } else {
        render(
            &Diagnostic::new(
                "OAM-PKG0000",
                Severity::Info,
                Origin::Install,
                format!("resolved {} package(s) into the tree", tree.live().len()),
            ),
            true,
        );
    }

    if options.dry_run {
        if !json {
            eprintln!("oam add: --dry-run, nothing written");
        }
        return ExitCode::SUCCESS;
    }

    // Both documents first, then the tree -- so an interrupted run is
    // recoverable with `oam install`.
    if let Err(e) = lock.write_atomic(&lock_path) {
        render(
            &Diagnostic::new(
                "OAM-PKG0011",
                Severity::Error,
                Origin::Install,
                format!("cannot write {}: {e}", lock_path.display()),
            ),
            json,
        );
        return ExitCode::FAILURE;
    }
    if let Err(e) = manifest.write_atomic(&manifest_path) {
        render(
            &Diagnostic::new(
                "OAM-PKG0010",
                Severity::Error,
                Origin::Install,
                format!("cannot write {}: {e}", manifest_path.display()),
            ),
            json,
        );
        return ExitCode::FAILURE;
    }

    if options.no_install {
        return ExitCode::SUCCESS;
    }

    // Reify through the installer, which is the same engine every other
    // package command uses. Frozen: the lockfile was just written, so nothing
    // should be re-resolved.
    let result =
        oam_loader::install::install_with_options(&project_dir, true, false, &options.lifecycle);
    let loader_error = report_loader_warnings_with_errors(json);
    match result {
        Ok(outcome) => {
            let (installed, errors) = match outcome {
                oam_loader::install::InstallOutcome::Complete(summary) => {
                    (summary.packages_installed, Vec::new())
                }
                oam_loader::install::InstallOutcome::Partial {
                    installed, errors, ..
                } => (installed, errors),
            };
            for d in &errors {
                render(d, json);
            }
            if !json {
                eprintln!("oam add: installed {installed} package(s)");
            }
            if loader_error || errors.iter().any(|d| d.severity == Severity::Error) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(diagnostics) => {
            for d in &diagnostics {
                render(d, json);
            }
            ExitCode::FAILURE
        }
    }
}

/// `oam update`: re-resolve to the newest version the declared ranges allow,
/// rewrite the lockfile, and reconcile `node_modules`.
///
/// The distinction from `oam install` is one line of the resolver's input:
/// install keeps every lockfile pin, so only the edges that must change do;
/// update drops the pin for each package it was asked to move (all of them
/// when no name is given), so those edges fall through to
/// `npm-pick-manifest`'s choice -- the newest version satisfying the range.
/// `package.json` is never written, so a range cannot be crossed.
///
/// Ordering matches `remove` and `add`: the lockfile is written before
/// anything touches `node_modules`, so an interrupted run is recoverable with
/// `oam install`. A refusal from the resolver happens before the write.
fn update_command(
    names: &[String],
    registry_url: Option<&str>,
    no_install: bool,
    dry_run: bool,
    lifecycle: &oam_loader::install::InstallOptions,
    json: bool,
) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dir = project_root(&cwd);
    let manifest_path = project_dir.join("package.json");
    let lock_path = project_dir.join("package-lock.json");

    let manifest = match oam_pkg::manifest::Manifest::read(&manifest_path) {
        Ok(manifest) => manifest,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0010",
                    Severity::Error,
                    Origin::Install,
                    format!("cannot read {}: {e}", manifest_path.display()),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };

    // An update starts from a lockfile: it is what pins the packages that are
    // NOT being updated, and an update with no lockfile has nothing to keep.
    // `oam install` is the command that creates one.
    let mut lock = match oam_pkg::lockdoc::LockDoc::read(&lock_path) {
        Ok(lock) => lock,
        Err(e) => {
            render(
                &Diagnostic::new(
                    "OAM-PKG0021",
                    Severity::Error,
                    Origin::Install,
                    format!(
                        "cannot read {}: {e}. Run `oam install` first to create one, then \
                         `oam update`.",
                        lock_path.display()
                    ),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };

    // The names the user asked for that no dependency map lists. Reported, not
    // fatal: npm does the same, and a name that is only transitive cannot be
    // moved by name here (moving it means re-resolving its dependents' edges,
    // which the resolver does only through an explicit root request).
    let absent = oam_pkg::update::absent(&manifest, names);
    if !absent.is_empty() {
        for name in &absent {
            render(
                &Diagnostic::new(
                    "OAM-PKG0013",
                    Severity::Warning,
                    Origin::Install,
                    format!("{name} is not a dependency of this project; it was not updated"),
                ),
                json,
            );
        }
        // Every requested name was absent, so no pin would be dropped and no
        // edge could move: the resolve below would fetch packuments to
        // reproduce exactly the tree the lockfile already describes. Report
        // and stop instead -- and leave the files untouched, which is what
        // makes the byte-identical assertion in the test hold. `all`, not a
        // length compare: `absent` is de-duplicated, and `names` may not be.
        // (With no names at all this cannot fire -- an empty request means
        // "update everything".)
        if !names.is_empty() && names.iter().all(|name| absent.contains(name)) {
            if !json {
                eprintln!("oam update: nothing to update");
            }
            return ExitCode::SUCCESS;
        }
    }

    // The root request: the ranges as declared. `resolve` can never exceed one.
    let root = match oam_pkg::plan::root_request(&manifest) {
        Ok(root) => root,
        Err(e) => {
            let code = match &e {
                oam_pkg::resolve::ResolveError::Unsupported { .. } => "OAM-PKG0012",
                oam_pkg::resolve::ResolveError::UnsupportedSpec { .. } => "OAM-PKG0015",
                _ => "OAM-PKG0018",
            };
            render(
                &Diagnostic::new(
                    code,
                    Severity::Error,
                    Origin::Install,
                    format!("{e}. Nothing was changed."),
                ),
                json,
            );
            return ExitCode::FAILURE;
        }
    };

    // Nothing to resolve with no dependencies: an empty project has an empty
    // tree, and asking the registry about nothing would be a pointless round
    // trip. The report below is then necessarily empty, so the run writes
    // nothing -- which is `oam update`'s promise when no version moved.
    let empty = root.dependencies.is_empty()
        && root.dev_dependencies.is_empty()
        && root.optional_dependencies.is_empty()
        && root.peer_dependencies.is_empty();

    let before = lock.clone();
    let tree = if empty {
        empty_tree(&root)
    } else {
        let client = match oam_loader::install::http_client_builder().build() {
            Ok(client) => client,
            Err(e) => {
                render(
                    &Diagnostic::new(
                        "OAM-PKG0016",
                        Severity::Error,
                        Origin::Install,
                        format!("could not build the HTTP client: {e}"),
                    ),
                    json,
                );
                return ExitCode::FAILURE;
            }
        };
        let npmrc = match load_npmrc(&project_dir, json) {
            Ok(npmrc) => npmrc,
            Err(code) => return code,
        };
        report_ignored_npmrc_keys(&npmrc, json);
        let registry = match build_registry(&npmrc, registry_url, None, client) {
            Ok(registry) => registry,
            Err(e) => {
                render(
                    &Diagnostic::new(
                        "OAM-PKG0016",
                        Severity::Error,
                        Origin::Install,
                        format!("{e}"),
                    ),
                    json,
                );
                return ExitCode::FAILURE;
            }
        };
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(e) => {
                render(
                    &Diagnostic::new(
                        "OAM-PKG0016",
                        Severity::Error,
                        Origin::Install,
                        format!("could not start the async runtime: {e}"),
                    ),
                    json,
                );
                return ExitCode::FAILURE;
            }
        };

        let pins = oam_pkg::update::pins(&lock, names);
        let mut source = oam_pkg::registry::ClientSource::new(&registry, &runtime, 2);
        // NOTHING is explicit here: an update must not force a version, only
        // re-pick within the ranges. (The pins it drops are what move it.)
        match oam_pkg::resolve::resolve(&root, &mut source, &engine_env(), &pins, &[]) {
            Ok(tree) => {
                report_skipped_resolve(&tree, json);
                tree
            }
            Err(e) => {
                let (code, message) = match &e {
                    oam_pkg::resolve::ResolveError::Unsupported { .. } => {
                        ("OAM-PKG0012", e.to_string())
                    }
                    oam_pkg::resolve::ResolveError::UnsupportedSpec { .. } => {
                        ("OAM-PKG0015", e.to_string())
                    }
                    oam_pkg::resolve::ResolveError::NoMatch { .. } => {
                        ("OAM-PKG0017", e.to_string())
                    }
                    _ => ("OAM-PKG0018", e.to_string()),
                };
                render(
                    &Diagnostic::new(
                        code,
                        Severity::Error,
                        Origin::Install,
                        format!("{message}. Nothing was changed."),
                    ),
                    json,
                );
                return ExitCode::FAILURE;
            }
        }
    };

    let report = oam_pkg::update::report(&before, &tree, &manifest, names);
    report_update(&report, json, dry_run);

    // Nothing moved and nothing is new: leave the file byte-identical, which
    // is the one thing `oam update` promises a range that is already at its
    // newest. The write would reorder or re-emit entries for no reason.
    if report.is_empty() {
        if !json && !dry_run {
            eprintln!("oam update: everything already satisfies its range");
        }
        return ExitCode::SUCCESS;
    }

    if let Err(e) = write_lockfile_from_tree(&mut lock, &manifest, &tree) {
        render(
            &Diagnostic::new(
                "OAM-PKG0011",
                Severity::Error,
                Origin::Install,
                format!("cannot rewrite the lockfile: {e}. Nothing was changed."),
            ),
            json,
        );
        return ExitCode::FAILURE;
    }

    if dry_run {
        return ExitCode::SUCCESS;
    }

    if let Err(e) = lock.write_atomic(&lock_path) {
        render(
            &Diagnostic::new(
                "OAM-PKG0011",
                Severity::Error,
                Origin::Install,
                format!("cannot write {}: {e}", lock_path.display()),
            ),
            json,
        );
        return ExitCode::FAILURE;
    }

    if no_install {
        return ExitCode::SUCCESS;
    }

    // The trust list is keyed by package NAME alone, so a trusted package that
    // just moved to a new version will run ITS new install scripts on the
    // reify below without anyone having seen the version change. Naming those
    // packages here is the whole of the mitigation: the design deliberately
    // keeps trust by name (pinning it to a version or an integrity would mean
    // re-trusting on every update), so the honest thing is to say what is
    // about to run.
    warn_trusted_changes(&project_dir, &report, json);

    // Reify through the installer every other package command uses, frozen:
    // the lockfile was just written, so nothing should re-resolve.
    let result = oam_loader::install::install_with_options(&project_dir, true, false, lifecycle);
    let loader_error = report_loader_warnings_with_errors(json);
    match result {
        Ok(outcome) => {
            let (installed, errors) = match outcome {
                oam_loader::install::InstallOutcome::Complete(summary) => {
                    (summary.packages_installed, Vec::new())
                }
                oam_loader::install::InstallOutcome::Partial {
                    installed, errors, ..
                } => (installed, errors),
            };
            for d in &errors {
                render(d, json);
            }
            if !json {
                eprintln!("oam update: reinstalled {installed} package(s)");
            }
            if loader_error || errors.iter().any(|d| d.severity == Severity::Error) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(diagnostics) => {
            for d in &diagnostics {
                render(d, json);
            }
            ExitCode::FAILURE
        }
    }
}

/// Reports what an update would change (dry run) or did.
///
/// What moved is named by version. The trust consequence of a move is a
/// separate line ([`warn_trusted_changes`]), because it is only observable
/// against the trust list.
fn report_update(report: &oam_pkg::update::Update, json: bool, dry_run: bool) {
    let verb = if dry_run { "would update" } else { "updated" };
    if json {
        if !report.is_empty() {
            render(
                &Diagnostic::new(
                    "OAM-PKG0000",
                    Severity::Info,
                    Origin::Install,
                    format!(
                        "{verb} {} package(s): {}",
                        report.changes.len(),
                        report
                            .changes
                            .iter()
                            .map(oam_pkg::update::Changed::describe)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ),
                true,
            );
        }
        return;
    }
    if report.is_empty() {
        return;
    }
    for change in &report.changes {
        eprintln!("oam update: {verb} {}", change.describe());
    }
}

/// Names every package that both moved and is trusted, because the reify
/// after an update will RUN its new version's lifecycle scripts.
///
/// Informational, never fatal: trusting a package is an explicit act, and
/// blocking the update on it would make the trust list a version pin, which
/// the design rejected (see the note in `docs/cli-reference.md`). A warning
/// is what lets a reader decide before the scripts run, which is all the
/// signature the by-name trust model can honestly offer.
fn warn_trusted_changes(project_dir: &Path, report: &oam_pkg::update::Update, json: bool) {
    use oam_loader::trust::TrustConfig;
    let trusted = TrustConfig::load(project_dir);
    for change in &report.changes {
        if !trusted.is_trusted(&change.name) {
            continue;
        }
        render(
            &Diagnostic::new(
                "OAM-PKG0007",
                Severity::Warning,
                Origin::Install,
                format!(
                    "{} is trusted and just moved versions, so its new install scripts will \
                     run. Review them with `oam trust remove {}` first if you did not expect \
                     the change.",
                    change.describe(),
                    change.name
                ),
            ),
            json,
        );
    }
}

/// The options `oam add` was given, bundled so the command takes one argument.
struct AddSaveOptions<'a> {
    save_dev: bool,
    save_optional: bool,
    save_peer: bool,
    save_exact: bool,
    registry: Option<&'a str>,
    no_install: bool,
    dry_run: bool,
    /// `--allow-scripts` / `--strict-scripts` for the reify that follows.
    lifecycle: oam_loader::install::InstallOptions,
}

impl AddSaveOptions<'_> {
    /// Which map a name goes into: the flag if one was given, else wherever
    /// the name already is, else `dependencies`.
    fn save_type(
        &self,
        manifest: &oam_pkg::manifest::Manifest,
        name: &str,
    ) -> oam_pkg::save::SaveType {
        use oam_pkg::save::SaveType;
        // A flag wins; two flags is a usage error npm also refuses, so the
        // first one wins here rather than guessing.
        if self.save_dev {
            SaveType::Dev
        } else if self.save_optional {
            SaveType::Optional
        } else if self.save_peer {
            SaveType::Peer
        } else {
            SaveType::infer(manifest, name)
        }
    }
}

/// Rewrites `lock` from a resolved tree, in place.
///
/// The root entry mirrors the manifest's four maps (which is what npm writes
/// for the project itself), and every placed node becomes one entry written by
/// [`oam_pkg::entry::entry`], so the field set is the one the corpus pins.
///
/// # The flags are computed, not read off the tree
///
/// `entry` writes the `dev`/`optional`/`devOptional`/`peer`/`extraneous`
/// fields into each entry it is handed, and it is handed
/// [`EntryFlags::default`] here on purpose: the real values are computed
/// afterwards by [`oam_pkg::remove::entry_dep_flags`], npm's reachability pass
/// over the WHOLE graph. That is not indirection for its own sake -- `peer`
/// and `extraneous` are properties of which edges reach a node, so they cannot
/// be read off one node in isolation. The tree records `dev`/`optional` as
/// booleans, which happened to be right for the two simplest cases and wrong
/// for the rest: `peer` was hardcoded false, so every peer-only node oam wrote
/// lost its flag, and `devOptional` was `dev && optional` rather than npm's
/// "dev or optional, but neither alone".
fn write_lockfile_from_tree(
    lock: &mut oam_pkg::lockdoc::LockDoc,
    manifest: &oam_pkg::manifest::Manifest,
    tree: &oam_pkg::resolve::Tree,
) -> Result<(), oam_pkg::lockdoc::LockError> {
    use oam_pkg::entry::{EntryFlags, EntryInput, entry};
    use serde_json::Value;

    // Drop every entry the tree no longer holds, so a version that was
    // replaced does not leave a stale key behind. One `live_keys` pass feeds
    // both this set and the entry loop below.
    let live = tree.live_keys();
    let keep: std::collections::BTreeSet<String> = live.iter().map(|(k, _)| k.clone()).collect();
    let stale: Vec<String> = lock
        .keys()
        .filter(|key| !keep.contains(*key))
        .map(str::to_owned)
        .collect();
    for key in stale {
        lock.remove(&key);
    }

    // The root: the project's own manifest fields plus its dependencies.
    let root_manifest = manifest.to_value();
    let root_entry = entry(&EntryInput {
        key: "",
        manifest: &root_manifest,
        name: manifest.name(),
        integrity: None,
        resolved: None,
        in_bundle: false,
        is_top: true,
        flags: EntryFlags::default(),
    });
    lock.set_value("", &Value::Object(root_entry))?;

    for (key, index) in &live {
        if key.is_empty() {
            continue;
        }
        let node = &tree.nodes[*index];
        let written = entry(&EntryInput {
            key,
            manifest: &node.manifest,
            name: Some(&node.name),
            integrity: node.integrity.as_deref(),
            resolved: node.resolved.as_deref(),
            in_bundle: false,
            is_top: false,
            // Every flag is filled in by the reachability pass below.
            flags: EntryFlags::default(),
        });
        lock.set_value(key, &Value::Object(written))?;
    }

    // Now that every entry exists, compute the flags over the finished graph.
    // A lockfile this function just wrote cannot hold a shape the pass
    // refuses (its keys are all `node_modules` paths and it has a root entry),
    // so a refusal here is a bug rather than something a user did.
    let flags = oam_pkg::remove::entry_dep_flags(lock).map_err(|e| {
        oam_pkg::lockdoc::LockError::Unsupported {
            what: format!("the lockfile oam just wrote is not one oam can read back: {e}"),
        }
    })?;
    // `entry_dep_flags` returns one per key in `lock.keys()` order, so the two
    // walk together; the keys are collected first because `get_mut` borrows the
    // lock mutably while the iterator would still hold it.
    let keys: Vec<String> = lock.keys().map(str::to_owned).collect();
    for (key, flags) in keys.iter().zip(&flags) {
        if key.is_empty() {
            continue;
        }
        let Some(mut entry) = lock.get_mut(key) else {
            continue;
        };
        entry.set_flag(oam_pkg::lockdoc::Flag::Extraneous, flags.extraneous)?;
        entry.set_flag(oam_pkg::lockdoc::Flag::Dev, flags.dev)?;
        entry.set_flag(oam_pkg::lockdoc::Flag::Optional, flags.optional)?;
        entry.set_flag(oam_pkg::lockdoc::Flag::DevOptional, flags.dev_optional)?;
        entry.set_flag(oam_pkg::lockdoc::Flag::Peer, flags.peer)?;
    }
    Ok(())
}

/// The engine environment the resolver checks `engines` against: the node
/// version oam claims, from the build.
fn engine_env() -> oam_pkg::pick::EngineEnv {
    oam_pkg::pick::EngineEnv::node(oam_engine::NODE_VERSION)
}

/// `oam trust`: manage the per-project and global lifecycle-script trust list.
fn trust_command(action: &TrustAction) -> ExitCode {
    use oam_loader::trust::TrustConfig;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dir = project_root(&cwd);

    match action {
        TrustAction::Add { package, global } => {
            let mut config = if *global {
                TrustConfig::load_global()
            } else {
                TrustConfig::load_local(&project_dir)
            };
            if config.add(package) {
                let result = if *global {
                    config.save_global()
                } else {
                    config.save_local(&project_dir)
                };
                match result {
                    Ok(()) => {
                        if *global {
                            eprintln!("oam trust: added '{package}' to global trust list");
                        } else {
                            eprintln!("oam trust: added '{package}' to .oam/trust.json");
                        }
                    }
                    Err(e) => {
                        eprintln!("oam trust: failed to save: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                eprintln!("oam trust: '{package}' is already trusted");
            }
            ExitCode::SUCCESS
        }
        TrustAction::Remove { package, global } => {
            let mut config = if *global {
                TrustConfig::load_global()
            } else {
                TrustConfig::load_local(&project_dir)
            };
            if config.remove(package) {
                let result = if *global {
                    config.save_global()
                } else {
                    config.save_local(&project_dir)
                };
                match result {
                    Ok(()) => eprintln!("oam trust: removed '{package}'"),
                    Err(e) => {
                        eprintln!("oam trust: failed to save: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                eprintln!("oam trust: '{package}' was not in the trust list");
            }
            ExitCode::SUCCESS
        }
        TrustAction::List { global, local: _ } => {
            if *global {
                let config = TrustConfig::load_global();
                let path = TrustConfig::global_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "~/.config/oam/trust.json".to_string());
                eprintln!("Global trust list ({path}):");
                for pkg in config.entries() {
                    println!("  {pkg}");
                }
                if config.entries().is_empty() {
                    eprintln!("  (empty)");
                }
            } else {
                // Default: show local (also used when --local is explicit).
                let config = TrustConfig::load_local(&project_dir);
                eprintln!(
                    "Project trust list ({}):",
                    project_dir.join(".oam").join("trust.json").display()
                );
                for pkg in config.entries() {
                    println!("  {pkg}");
                }
                if config.entries().is_empty() {
                    eprintln!("  (empty)");
                }
            }
            ExitCode::SUCCESS
        }
    }
}

/// Split NODE_OPTIONS the way Node does: on whitespace, honoring single and
/// double quotes (no escape processing inside quotes).
fn split_node_options(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                has = true;
            }
            None if ch.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            None => cur.push(ch),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Fold the allowlisted NODE_OPTIONS tokens into `flags`. See the call site
/// for why the allowlist is strict.
fn apply_node_options_env(flags: &mut NodeFlags) -> bool {
    let Ok(raw) = std::env::var("NODE_OPTIONS") else {
        return false;
    };
    apply_node_options(flags, &raw)
}

/// [`apply_node_options_env`] on a given NODE_OPTIONS value.
fn apply_node_options(flags: &mut NodeFlags, raw: &str) -> bool {
    apply_node_option_tokens(flags, &split_node_options(raw))
}

/// Fold the allowlisted option tokens into `flags` -- NODE_OPTIONS's, once
/// split, or a worker's `execArgv`. Anything else is ignored.
fn apply_node_option_tokens(flags: &mut NodeFlags, tokens: &[String]) -> bool {
    let before = flags.clone();
    let mut it = tokens.iter().peekable();
    while let Some(tok) = it.next() {
        let tok = tok.as_str();
        if tok == "--pending-deprecation" {
            flags.pending_deprecation = true;
        } else if tok == "--enable-source-maps"
            || tok.starts_with("--enable-source-maps=")
            || tok == "--no-enable-source-maps"
            || tok.starts_with("--no-enable-source-maps=")
        {
            // node allows both spellings in NODE_OPTIONS (measured on
            // v26.15.1; the `=value` is ignored there too). oam's remap is
            // always on, so recording it changes nothing the run does.
            flags.source_maps.push(tok.to_string());
        } else if let Some(v) = tok.strip_prefix("--max-http-header-size=") {
            // node exits 9 on an empty value; this allowlist ignores a bad
            // token instead (see the call site), and an empty value must not
            // read as 0, which would refuse every request.
            if !v.is_empty() {
                flags.max_http_header_size = Some(v.to_string());
            }
        } else if tok == "--max-http-header-size"
            && let Some(v) = it.next()
        {
            flags.max_http_header_size = Some(v.clone());
        } else if let Some(v) = tok.strip_prefix("--v8-pool-size=") {
            // Empty is node's exit 9; here a bad token is ignored instead.
            if !v.is_empty() {
                flags.v8_pool_size = Some(v.to_string());
            }
        } else if tok == "--v8-pool-size"
            && let Some(v) = it.next()
        {
            flags.v8_pool_size = Some(v.clone());
        } else if tok == "--insecure-http-parser" {
            flags.insecure_http_parser = true;
        } else if let Some(spelling) = webstorage_flag(tok) {
            // node allows all four spellings in NODE_OPTIONS (kAllowedInEnvvar)
            // and in a Worker's execArgv (a per-environment option).
            flags.webstorage.push(spelling);
        } else if let Some(v) = tok.strip_prefix("--trace-require-module=") {
            // A value node refuses (exit 9) is ignored here instead.
            if is_trace_require_module_value(v) {
                flags.trace_require_module = Some(v.to_string());
            }
        } else if tok == "--trace-require-module"
            && let Some(v) = it.next()
        {
            if is_trace_require_module_value(v) {
                flags.trace_require_module = Some(v.clone());
            }
        } else if let Some(v) = tok.strip_prefix("--dns-result-order=") {
            if v.is_empty() {
                flags.dns_result_order_missing = Some("--dns-result-order=");
            } else {
                flags.dns_result_order = Some(v.to_string());
            }
        } else if tok == "--dns-result-order" {
            // node's parser takes the next token unless it is a flag, and
            // refuses the option without one (exit 9), NODE_OPTIONS included.
            match it.next_if(|v| !v.starts_with('-')) {
                Some(v) => flags.dns_result_order = Some(v.clone()),
                None => flags.dns_result_order_missing = Some("--dns-result-order"),
            }
        } else if let Some(v) = tok.strip_prefix("--max-old-space-size=") {
            // A value node cannot read is its exit 9 from NODE_OPTIONS too;
            // kept as a refusal, reported before anything runs. An empty one
            // is node's "use the default" and is kept as such.
            if classify_max_old_space_size(v) == MaxOldSpace::Illegal {
                flags.max_old_space_refused = Some(MaxOldSpaceRefusal::Illegal(tok.to_string()));
            } else {
                flags.max_old_space_mb = Some(v.to_string());
                flags.max_old_space_mb_spaced = false;
            }
        } else if tok == "--max-old-space-size" {
            // The spaced form, which node itself never reads from
            // NODE_OPTIONS: a following whole number is taken as the size
            // (oam's own extension, docs/node-divergences.md 5a), and the
            // rest is refused as node refuses it. node reads a dash-led token
            // behind it as its next option: one it allows in NODE_OPTIONS
            // leaves the size without a value (illegal value), any other
            // (`-5`, `-abc`, `--bogus`, `-e`) is not allowed there.
            match it.next_if(|v| !v.starts_with('-')) {
                Some(v) if classify_max_old_space_size(v) != MaxOldSpace::Illegal => {
                    flags.max_old_space_mb = Some(v.clone());
                    flags.max_old_space_mb_spaced = true;
                }
                next => {
                    flags.max_old_space_refused = Some(match (next, it.peek()) {
                        (None, Some(v)) if v.len() > 1 && !is_folded_node_option(v) => {
                            MaxOldSpaceRefusal::NotAllowed(v.to_string())
                        }
                        _ => MaxOldSpaceRefusal::Illegal("--max-old-space-size".into()),
                    });
                }
            }
        } else if tok == "--no-warnings" {
            flags.no_warnings = true;
        } else if tok == "--no-deprecation" {
            flags.no_deprecation = true;
        } else if tok == "--trace-warnings" {
            flags.trace_warnings = true;
        } else if tok == "--trace-deprecation" {
            flags.trace_deprecation = true;
        } else if tok == "--throw-deprecation" {
            flags.throw_deprecation = true;
        } else if tok == "--trace-uncaught" {
            flags.trace_uncaught = true;
        } else if tok == "--expose-gc" {
            flags.expose_gc = true;
        } else if tok == "--zero-fill-buffers" {
            // Three toggles node allows in NODE_OPTIONS too
            // (process.allowedNodeEnvironmentFlags). --title and
            // --zero-fill-buffers are per process: a worker's own execArgv
            // never applies them (`process_js` reads the process's).
            flags.zero_fill_buffers = true;
        } else if tok == "--experimental-vm-modules" {
            flags.experimental_vm_modules = true;
        } else if let Some(v) = tok.strip_prefix("--title=") {
            flags.title = Some(v.to_string());
        } else if tok == "--title"
            && let Some(v) = it.next_if(|v| !v.starts_with('-'))
        {
            flags.title = Some(v.clone());
        } else if tok == "--tls-min-v1.0" {
            flags.tls_min_v1_0 = true;
        } else if tok == "--tls-min-v1.1" {
            flags.tls_min_v1_1 = true;
        } else if tok == "--tls-min-v1.2" {
            flags.tls_min_v1_2 = true;
        } else if tok == "--tls-min-v1.3" {
            flags.tls_min_v1_3 = true;
        } else if tok == "--tls-max-v1.2" {
            flags.tls_max_v1_2 = true;
        } else if tok == "--tls-max-v1.3" {
            flags.tls_max_v1_3 = true;
        } else if let Some(v) = tok.strip_prefix("--disable-warning=") {
            flags.disabled_warnings.push(v.to_string());
        } else if tok == "--disable-warning"
            && let Some(v) = it.next()
        {
            flags.disabled_warnings.push(v.clone());
        } else if tok == "--permission" {
            // The permission model's flags, which node accepts here and
            // copies here for a child process (child_process.js,
            // copyPermissionModelFlagsToEnv), so a child started under
            // `--permission` runs under it too. Spelled as process.execArgv
            // spells them; a repeated list flag adds to the earlier values, as
            // on the command line.
            flags.permission = true;
        } else if let Some(list) = tok.strip_prefix("--allow-fs-read=") {
            flags.allow_fs_read.push(list.to_string());
        } else if let Some(list) = tok.strip_prefix("--allow-fs-write=") {
            flags.allow_fs_write.push(list.to_string());
        } else if tok == "--allow-fs-read"
            && let Some(list) = it.next_if(|v| !v.starts_with('-'))
        {
            flags.allow_fs_read.push(list.clone());
        } else if tok == "--allow-fs-write"
            && let Some(list) = it.next_if(|v| !v.starts_with('-'))
        {
            flags.allow_fs_write.push(list.clone());
        } else if let Some(list) = tok.strip_prefix("--allow-net=") {
            flags.allow_net.push(list.to_string());
        } else if tok == "--allow-net" {
            flags.allow_net.push("*".to_string());
        } else if let Some(list) = tok.strip_prefix("--allow-env=") {
            flags.allow_env.push(list.to_string());
        } else if tok == "--allow-env" {
            flags.allow_env.push("*".to_string());
        } else if tok == "--allow-child-process" {
            flags.allow_child_process = true;
        } else if tok == "--allow-worker" {
            flags.allow_worker = true;
        } else if tok == "--allow-addons" {
            // A build without the `napi` feature loads no addon at all, so
            // there is nothing to grant (argv refuses the flag outright).
            flags.allow_addons = cfg!(feature = "napi");
        } else if let Some(v) = tok.strip_prefix("--redirect-warnings=") {
            flags.redirect_warnings = Some(v.to_string());
        } else if tok == "--redirect-warnings"
            && let Some(v) = it.next()
        {
            flags.redirect_warnings = Some(v.clone());
        }
        // Anything else: ignored on purpose (see the call site).
    }
    before != *flags
}

/// The options [`apply_node_option_tokens`] reads that node v22.22.2 also
/// allows in NODE_OPTIONS (`process.allowedNodeEnvironmentFlags`; oam's
/// `--allow-net` and `--allow-env` are not among them). Keep in step with that
/// fold when it learns an option.
const FOLDED_NODE_OPTIONS: &[&str] = &[
    "--pending-deprecation",
    "--enable-source-maps",
    "--no-enable-source-maps",
    "--max-http-header-size",
    "--v8-pool-size",
    "--insecure-http-parser",
    "--experimental-webstorage",
    "--no-experimental-webstorage",
    "--webstorage",
    "--no-webstorage",
    "--trace-require-module",
    "--dns-result-order",
    "--max-old-space-size",
    "--no-warnings",
    "--no-deprecation",
    "--trace-warnings",
    "--trace-deprecation",
    "--throw-deprecation",
    "--trace-uncaught",
    "--expose-gc",
    "--zero-fill-buffers",
    "--experimental-vm-modules",
    "--title",
    "--tls-min-v1.0",
    "--tls-min-v1.1",
    "--tls-min-v1.2",
    "--tls-min-v1.3",
    "--tls-max-v1.2",
    "--tls-max-v1.3",
    "--disable-warning",
    "--permission",
    "--allow-fs-read",
    "--allow-fs-write",
    "--allow-child-process",
    "--allow-worker",
    "--allow-addons",
    "--redirect-warnings",
];

/// Whether a NODE_OPTIONS token is one of [`FOLDED_NODE_OPTIONS`], in either
/// spelling (`--name` or `--name=value`). node allows many more options in
/// NODE_OPTIONS than oam reads; one of those after a valueless spaced
/// `--max-old-space-size` gets node's "not allowed" wording from oam where
/// node prints "illegal value" (both exit 9; docs/node-divergences.md 5a).
fn is_folded_node_option(tok: &str) -> bool {
    let name = tok.split_once('=').map_or(tok, |(name, _)| name);
    FOLDED_NODE_OPTIONS.contains(&name)
}

/// One of node 26's Web Storage toggles, as the static spelling given:
/// `--experimental-webstorage`, its alias `--webstorage`, or either one's
/// `--no-` negation. Node takes the last one given (NODE_OPTIONS first,
/// then argv); see [`NodeFlags::webstorage_enabled`].
fn webstorage_flag(arg: &str) -> Option<&'static str> {
    [
        "--experimental-webstorage",
        "--no-experimental-webstorage",
        "--webstorage",
        "--no-webstorage",
    ]
    .into_iter()
    .find(|f| *f == arg)
}

/// What a `--max-old-space-size` value asks for. It is read here, where the
/// flag can still be named, and the cap handed to the engine with its source
/// (`oam_engine::set_max_old_space_size`), never through `OAM_MAX_HEAP_MB`.
#[derive(Debug, PartialEq, Eq)]
enum MaxOldSpace {
    /// A positive whole number of megabytes.
    Cap(usize),
    /// `0` or an empty value: node's "use the default" (v22.22.2 runs both
    /// with its default heap limit, exit 0). No cap is requested.
    UseDefault,
    /// A whole number V8 will not take as a `size_t` (negative, or `2^63` and
    /// up): V8 reports it out of bounds and node goes on without it (exit 0).
    OutOfBounds,
    /// Anything else (`abc`, `512m`, `1.5`, `0x10`): node's exit 9.
    Illegal,
}

/// Classify a `--max-old-space-size` value (see [`MaxOldSpace`]).
fn classify_max_old_space_size(value: &str) -> MaxOldSpace {
    let value = value.trim();
    if value.is_empty() {
        return MaxOldSpace::UseDefault;
    }
    let all_digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
    match value.parse::<usize>() {
        Ok(0) => MaxOldSpace::UseDefault,
        // node v22.22.2 runs 9223372036854775807 (i64::MAX) and reports
        // 9223372036854775808 (2^63) and every value above it out of bounds,
        // although the message names size_t's range.
        Ok(mb) if mb > i64::MAX as usize => MaxOldSpace::OutOfBounds,
        Ok(mb) => MaxOldSpace::Cap(mb),
        Err(_) => {
            let unsigned = value.strip_prefix('+').unwrap_or(value);
            let negative = value.strip_prefix('-').is_some_and(all_digits);
            if negative || all_digits(unsigned) {
                MaxOldSpace::OutOfBounds
            } else {
                MaxOldSpace::Illegal
            }
        }
    }
}

/// A `--process-timeout` value as node v26.13.1 reads it: a positive integer
/// and a unit (`ms`, `s`, `m` or `h`), nothing else -- no sign, no
/// fraction, no space, no zero -- in milliseconds. None when it is not one,
/// or does not fit (node refuses `99999999999999999999h` the same way).
fn parse_process_timeout(value: &str) -> Option<u64> {
    let digits_end = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, unit) = value.split_at(digits_end);
    if digits.is_empty() {
        return None;
    }
    let count: u64 = digits.parse().ok()?;
    if count == 0 {
        return None;
    }
    let scale: u64 = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => return None,
    };
    count.checked_mul(scale)
}

/// The first process-timeout option among NODE_OPTIONS's tokens, as node
/// names it when it refuses one there: the `=` form by its name and `=`.
/// Their `--no-` spellings are refused there too (v26.13.1, measured).
fn process_timeout_in_node_options(tokens: &[String]) -> Option<String> {
    const REFUSED: &[&str] = &[
        "--process-timeout",
        "--report-on-process-timeout",
        "--no-process-timeout",
        "--no-report-on-process-timeout",
    ];
    tokens.iter().find_map(|token| {
        let (name, eq) = token
            .split_once('=')
            .map_or((token.as_str(), ""), |(name, _)| (name, "="));
        REFUSED.contains(&name).then(|| format!("{name}{eq}"))
    })
}

/// Arm `--process-timeout`: `ms` after `start` (the start of the process),
/// a watchdog thread reports node's line and ends the process with exit code
/// 124, whatever the main thread is doing and without running 'beforeExit'
/// or 'exit' -- as node does (v26.13.1). node also lists what was keeping
/// the event loop alive and where the main thread was; oam does not
/// (docs/node-divergences.md).
fn start_process_timeout(start: std::time::Instant, ms: u64) {
    let deadline = start.checked_add(std::time::Duration::from_millis(ms));
    let spawned = std::thread::Builder::new()
        .name("oam-process-timeout".into())
        .spawn(move || {
            let Some(deadline) = deadline else {
                // Past what an Instant holds: it never expires.
                return;
            };
            loop {
                let now = std::time::Instant::now();
                if now >= deadline {
                    break;
                }
                std::thread::sleep(deadline - now);
            }
            eprintln!(
                "(node:{}) Process timed out after {ms}ms (--process-timeout). Exiting with \
                 code 124.",
                std::process::id()
            );
            oam_engine::exit_process(124);
        });
    if spawned.is_err() {
        eprintln!("oam: --process-timeout: could not start its watchdog thread");
        oam_engine::exit_process(1);
    }
}

/// node v26.13.1's refusal of a command-line flag that v22 had and v26 does
/// not (measured): the text after `<argv[0]>: `, which node prints before
/// exiting 9. The `--no-` forms of three boolean v22 flags that are gone
/// are refused as negations of a non-boolean option, which is how node's
/// parser reads them now; every other removed spelling, with or without a
/// value, is a bad option. None for anything else.
fn removed_node_flag(arg: &str) -> Option<String> {
    const INVALID_NEGATIONS: &[&str] = &[
        "--no-experimental-fetch",
        "--no-experimental-global-customevent",
        "--no-experimental-global-webcrypto",
    ];
    const BAD_OPTIONS: &[&str] = &[
        "--js-float16array",
        "--experimental-default-type",
        "--experimental-permission",
        "--experimental-transform-types",
        "--no-experimental-transform-types",
        "--huge-max-old-generation-size",
        "--trace-atomics-wait",
        "--no-trace-atomics-wait",
        "--experimental-async-context-frame",
        "--no-experimental-async-context-frame",
    ];
    let name = arg.split_once('=').map_or(arg, |(name, _)| name);
    if INVALID_NEGATIONS.contains(&name) {
        return Some(format!(
            "{name} is an invalid negation because it is not a boolean option"
        ));
    }
    BAD_OPTIONS
        .contains(&name)
        .then(|| format!("bad option: {arg}"))
}

/// node's refusal of a `--max-old-space-size` value it cannot read, exit 9:
/// V8's two lines, then node's own (v22.22.2; node goes on to list five
/// internal V8 flags of its own as bad options too, which is not repeated).
/// `flag` is the token as node names it: `--max-old-space-size=abc`, or the
/// bare `--max-old-space-size` of the spaced form.
fn max_old_space_illegal(exe: &str, flag: &str) -> String {
    format!(
        "Error: illegal value for flag {flag} of type size_t\n\
         Try --help for options\n\
         {exe}: bad option: {flag}"
    )
}

/// V8's report of an out-of-bounds `--max-old-space-size`, after which node
/// runs on without the value (exit 0).
fn max_old_space_out_of_bounds(flag: &str) -> String {
    format!(
        "Error: Value for flag {flag} of type size_t is out of bounds [0-{}]\n\
         Try --help for options",
        usize::MAX
    )
}

/// A `--max-old-space-size` in NODE_OPTIONS that node refuses at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MaxOldSpaceRefusal {
    /// A value it cannot read, or none: [`max_old_space_illegal`] for the
    /// token as node names it.
    Illegal(String),
    /// The spaced form given a dash-led value (`--max-old-space-size -5`):
    /// node reads the value as an option of its own, not allowed there.
    NotAllowed(String),
}

impl MaxOldSpaceRefusal {
    fn message(&self, exe: &str) -> String {
        match self {
            Self::Illegal(flag) => max_old_space_illegal(exe, flag),
            Self::NotAllowed(value) => format!("{exe}: {value} is not allowed in NODE_OPTIONS"),
        }
    }
}

/// The heap cap `--max-old-space-size` asks for, NODE_OPTIONS's then argv's
/// in node's order: a usable value replaces the one before it, `0` or empty
/// puts the default back, and an out-of-bounds one is reported (returned as
/// the lines to print) and leaves what was there. `None` is no request:
/// `OAM_MAX_HEAP_MB` and the defaults decide.
fn resolve_max_old_space(
    env: &NodeFlags,
    argv: &NodeFlags,
) -> (Option<(usize, oam_engine::MaxOldSpaceSource)>, Vec<String>) {
    let mut cap = None;
    let mut warnings = Vec::new();
    for (flags, source) in [
        (env, oam_engine::MaxOldSpaceSource::NodeOptions),
        (argv, oam_engine::MaxOldSpaceSource::Argv),
    ] {
        let Some(value) = flags.max_old_space_mb.as_deref() else {
            continue;
        };
        match classify_max_old_space_size(value) {
            MaxOldSpace::Cap(mb) => cap = Some((mb, source)),
            MaxOldSpace::UseDefault => cap = None,
            MaxOldSpace::OutOfBounds => {
                let flag = if flags.max_old_space_mb_spaced {
                    "--max-old-space-size".to_string()
                } else {
                    format!("--max-old-space-size={value}")
                };
                warnings.push(max_old_space_out_of_bounds(&flag));
            }
            // Refused where it was parsed (argv exits 9, NODE_OPTIONS keeps
            // a refusal), so it never arrives.
            MaxOldSpace::Illegal => {}
        }
    }
    (cap, warnings)
}

/// The values node's `--trace-require-module` takes.
fn is_trace_require_module_value(value: &str) -> bool {
    matches!(value, "all" | "no-node-modules")
}

/// Walk upward from `start` looking for a directory that contains the FILE
/// `target`.
/// The project `oam install` and `oam trust` act on: the nearest directory
/// at or above `cwd` holding a package.json -- npm's project root -- and only
/// when no package.json exists anywhere above, the nearest one holding a
/// package-lock.json (a lockfile-only checkout); else `cwd` itself.
///
/// The package.json comes first so the walk stops at the project. Searching
/// for the lockfile alone climbed past a project that has none: `oam install`
/// there installed whatever lockfile an ancestor held (a stray one in the
/// temp dir, a home directory's) and wrote its node_modules up there, where
/// `npm ci` fails in the project for want of a lockfile.
fn project_root(cwd: &Path) -> PathBuf {
    find_project_dir(cwd, "package.json")
        .or_else(|| find_project_dir(cwd, "package-lock.json"))
        .unwrap_or_else(|| cwd.to_path_buf())
}

fn find_project_dir(start: &Path, target: &str) -> Option<PathBuf> {
    let mut dir = Some(start.to_path_buf());
    while let Some(current) = dir {
        if current.join(target).is_file() {
            return Some(current);
        }
        dir = current.parent().map(Path::to_path_buf);
    }
    None
}

/// The CLI's module host: filesystem loading + oxc transpilation, with the
/// resolution rules from oam_loader. Everything `oam run` executes goes
/// through this — entry file included — as an ES module (ESM-first per plan).
struct CliHost;

/// Workers are spawned inside the engine, which cannot name this type -- so
/// hand it a constructor (see oam_engine::set_worker_host_factory).
fn register_worker_host() {
    oam_engine::set_worker_host_factory(|| Box::new(CliHost));
    oam_engine::set_worker_flags_builder(worker_flags_js);
}

impl oam_engine::ModuleHost for CliHost {
    fn resolve(&self, specifier: &str, referrer: &Path) -> Result<PathBuf, Vec<Diagnostic>> {
        oam_loader::resolve_import(specifier, referrer).map_err(|d| vec![d])
    }

    fn load(&self, path: &Path) -> Result<String, Vec<Diagnostic>> {
        let kind = oam_loader::classify(path);

        // Anything we'd silently mis-execute gets a clear diagnostic instead:
        // .json would parse as JS and die on 'Unexpected token'. CJS files
        // never reach this host — the engine routes them through interop
        // before load — so a .cjs/.cts here is an engine routing bug.
        // The accepted set is DERIVED from the loader's own classifier —
        // `is_transpiled_source` (.ts/.mts/.cts/.tsx/.jsx, minus the
        // CJS-routed .cts caught first) plus the plain-JS ESM extensions —
        // so this host cannot drift from what the loader transpiles.
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        match ext {
            "cjs" | "cts" => {
                return Err(vec![Diagnostic::new(
                    "OAM-MOD0003",
                    Severity::Error,
                    Origin::Resolve,
                    format!(
                        "internal: CommonJS file reached the ESM loader (oam bug — please report): {}",
                        path.display()
                    ),
                )]);
            }
            "json" => {
                // Unreachable for imports (the engine routes .json through
                // the JSON-module branch before host.load); only a .json
                // ENTRY file lands here, which is not a program.
                return Err(vec![Diagnostic::new(
                    "OAM-MOD0003",
                    Severity::Error,
                    Origin::Resolve,
                    format!(
                        "a .json file is not a program — import it from a script instead: {}",
                        path.display()
                    ),
                )]);
            }
            _ if matches!(ext, "js" | "mjs") || oam_loader::is_transpiled_source(path) => {}
            other => {
                return Err(vec![Diagnostic::new(
                    "OAM-MOD0003",
                    Severity::Error,
                    Origin::Resolve,
                    format!(
                        "unsupported module type '.{other}' (expected .js/.mjs/.ts/.mts/.tsx/.jsx): {}",
                        path.display()
                    ),
                )]);
            }
        }

        // Read the namespaced path node reads (`oam_loader::fs_os_path`), so
        // an entry named `app.mjs.` fails rather than reading `app.mjs`.
        let source = std::fs::read_to_string(oam_loader::fs_os_path(path)).map_err(|e| {
            vec![Diagnostic::new(
                "OAM-RT0002",
                Severity::Error,
                Origin::Runtime,
                format!("could not read {}: {e}", path.display()),
            )]
        })?;

        match kind {
            // .tsx/.jsx take the same oxc pipeline as .ts -- the JSX
            // transform emits the automatic runtime
            // (`import { jsx as _jsx } from "react/jsx-runtime"`), which
            // resolves through normal npm resolution + CJS interop.
            SourceKind::TypeScript | SourceKind::Jsx => {
                // Cache order: install-time precompile cache (node_modules
                // only, `oam install --precompile`, keyed by source hash) ->
                // content-addressed transpile cache (ALL transpiled sources,
                // project files included) -> oxc, storing the fresh output
                // so the next run skips the pipeline entirely.
                let (js, source_map) = if let Some(hit) =
                    oam_loader::precompile::try_precompile_cache(path, &source)
                {
                    hit
                } else if let Some(hit) = oam_loader::transpile_cache::try_get(path, &source) {
                    hit
                } else {
                    let out = oam_loader::transpile_typescript_mapped(path, &source)
                        .map_err(|e| e.diagnostics)?;
                    oam_loader::transpile_cache::store(
                        path,
                        &source,
                        &out.code,
                        out.source_map.as_deref(),
                    );
                    (out.code, out.source_map)
                };
                // Register the map (cache hits included -- warm runs must
                // keep stack-trace fidelity) under the SAME string the
                // engine hands V8 as this module's ScriptOrigin
                // (path.to_string_lossy in load_module_graph), so runtime
                // position remap finds it.
                if let Some(map) = source_map {
                    oam_loader::sourcemap::record(&path.to_string_lossy(), map);
                }
                Ok(js)
            }
            _ => Ok(source),
        }
    }
}

/// Worker-pool mode: write a dispatcher + worker shim to temp, run the
/// dispatcher. The dispatcher creates the http server in the main isolate,
/// spawns N worker isolates, and round-robins requests via postMessage.
/// Bodies cross the channel as base64 (M3; approach C fd-transfer is the
/// perf endgame).
fn serve_with_workers(
    handler: &Path,
    workers: u16,
    json: bool,
    inspect: Option<(std::net::SocketAddr, bool)>,
) -> ExitCode {
    // `\` is a path separator only on Windows; elsewhere it is an ordinary
    // file-name character and rewriting it would name a different file.
    let forward_slashes = |path: String| {
        if cfg!(windows) {
            path.replace('\\', "/")
        } else {
            path
        }
    };
    let handler_abs = forward_slashes(
        std::path::absolute(handler)
            .unwrap_or_else(|_| handler.to_path_buf())
            .to_string_lossy()
            .into_owned(),
    );

    // A directory this call creates, never one found already there: the
    // dispatcher and worker shim written into it are what run.
    let dir = own_files::create_scratch_dir(&std::env::temp_dir(), "oam-serve-").expect("temp dir");
    // The removal below only runs if the dispatcher RETURNS; a server ended
    // by process.exit() leaves from inside the op. Registered so the
    // hard-exit path removes the directory too.
    oam_engine::register_exit_cleanup(dir.clone());

    let worker_path = dir.join("_pool_worker.cjs");
    own_files::write(&worker_path, POOL_WORKER_CJS, Audience::Scratch).expect("write worker shim");

    let worker_path_str = forward_slashes(worker_path.to_string_lossy().into_owned());

    // The two paths go in as JSON string literals, quotes included: a path
    // is data, and one holding a `"`, a `\` or a newline must still be the
    // same string on the JS side. `__OAM_HANDLER__` is substituted LAST so a
    // handler path that happens to contain another placeholder's name is
    // not rewritten by a later pass.
    let js_string = |s: &str| serde_json::to_string(s).expect("a string serializes");
    let dispatcher_src = POOL_DISPATCHER_CJS
        .replace("__OAM_WORKERS__", &workers.to_string())
        .replace("__OAM_WORKER_SCRIPT__", &js_string(&worker_path_str))
        .replace("__OAM_HANDLER__", &js_string(&handler_abs));

    let dispatcher_path = dir.join("_pool_dispatcher.cjs");
    own_files::write(&dispatcher_path, &dispatcher_src, Audience::Scratch)
        .expect("write dispatcher");

    let result = run_file(&dispatcher_path, &[], inspect, oam_engine::ReplayMode::Off);
    let _ = std::fs::remove_dir_all(&dir);
    match result {
        Ok(code) => ExitCode::from(code),
        Err((diagnostics, code)) => {
            for d in &diagnostics {
                render(d, json);
            }
            ExitCode::from(code)
        }
    }
}

const POOL_DISPATCHER_CJS: &str = r#"
const http = require("http");
const { Worker } = require("worker_threads");

const WORKER_COUNT = __OAM_WORKERS__;
const HANDLER = __OAM_HANDLER__;
const WORKER_SCRIPT = __OAM_WORKER_SCRIPT__;

// The workers still able to take a request, and the requests each one has
// not answered yet: id -> { res, worker }.
const workers = [];
const pending = new Map();
let nextId = 1;
let nextWorker = 0;

function refuse(res, status, text) {
  if (res.headersSent) {
    res.end();
    return;
  }
  res.writeHead(status, { "content-type": "text/plain" });
  res.end(text);
}

// A worker that has stopped takes no more requests, and the ones it was
// holding are answered rather than left open. Called from both "error" and
// "exit"; the second call finds nothing to do.
function retire(w) {
  const at = workers.indexOf(w);
  if (at === -1) return;
  workers.splice(at, 1);
  for (const [id, entry] of pending) {
    if (entry.worker !== w) continue;
    pending.delete(id);
    refuse(entry.res, 502, "oam serve: the worker handling this request stopped\n");
  }
  if (workers.length === 0) {
    console.error("oam serve: every worker has stopped");
    process.exit(1);
  }
}

for (let i = 0; i < WORKER_COUNT; i++) {
  const w = new Worker(WORKER_SCRIPT, {
    workerData: { handler: HANDLER, workerId: i },
  });
  w.on("error", (err) => {
    console.error("worker " + i + " error:", err && err.message);
    retire(w);
  });
  w.on("exit", () => retire(w));
  w.on("message", (msg) => {
    const entry = pending.get(msg.id);
    if (!entry) return;
    pending.delete(msg.id);
    entry.res.writeHead(msg.status, msg.headers || {});
    entry.res.end(msg.body ? Buffer.from(msg.body, "base64") : undefined);
  });
  workers.push(w);
}

const server = http.createServer((req, res) => {
  const id = nextId++;
  const chunks = [];
  req.on("data", (chunk) => chunks.push(chunk));
  req.on("end", () => {
    const body = Buffer.concat(chunks);
    if (workers.length === 0) {
      refuse(res, 503, "oam serve: no worker is running\n");
      return;
    }
    const worker = workers[nextWorker % workers.length];
    nextWorker++;
    pending.set(id, { res: res, worker: worker });
    worker.postMessage({
      id: id,
      method: req.method,
      url: req.url,
      headers: req.headers,
      remoteAddress: req.socket.remoteAddress,
      remotePort: req.socket.remotePort,
      remoteFamily: req.socket.remoteFamily,
      body: body.length > 0 ? body.toString("base64") : null,
    });
  });
});

// 0 is a real answer (`--port 0`: any free port), so only a PORT that is not
// a number falls back to the default.
const envPort = parseInt(process.env.PORT, 10);
const port = Number.isNaN(envPort) ? 3000 : envPort;
const host = process.env.HOST || "0.0.0.0";
server.listen(port, host, () => {
  const addr = server.address();
  console.log(
    "oam serve: " + addr.address + ":" + addr.port + " (" + WORKER_COUNT + " workers)"
  );
});
"#;

const POOL_WORKER_CJS: &str = r#"
const { parentPort, workerData } = require("worker_threads");
const { Readable } = require("stream");

const mod = require(workerData.handler);
const handler = typeof mod === "function" ? mod : mod.default;
if (typeof handler !== "function") {
  throw new Error(
    "oam serve --workers: handler file must export a (req, res) => ... function, " +
    "got " + typeof handler
  );
}

parentPort.on("message", (msg) => {
  const req = new Readable({ read() {} });
  req.method = msg.method;
  req.url = msg.url;
  req.headers = msg.headers;
  req.httpVersion = "1.1";
  // The peer as the dispatcher's socket saw it, not a stand-in address.
  req.socket = {
    remoteAddress: msg.remoteAddress,
    remotePort: msg.remotePort,
    remoteFamily: msg.remoteFamily,
    encrypted: false,
  };
  if (msg.body) req.push(Buffer.from(msg.body, "base64"));
  req.push(null);

  const resHeaders = {};
  const bodyChunks = [];
  let ended = false;

  // An array value (several set-cookie lines, say) stays a list of separate
  // header lines, as node's own setHeader keeps it; anything else is a string.
  const headerValue = (value) =>
    Array.isArray(value) ? value.map((v) => String(v)) : String(value);

  // `res.statusCode = 404; res.end()` is as common as writeHead(404), so the
  // status posted back is whatever res.statusCode holds at end().
  const res = {
    statusCode: 200,
    headersSent: false,
    setHeader(name, value) {
      resHeaders[String(name).toLowerCase()] = headerValue(value);
      return res;
    },
    getHeader(name) {
      return resHeaders[String(name).toLowerCase()];
    },
    removeHeader(name) {
      delete resHeaders[String(name).toLowerCase()];
    },
    writeHead(status, headers) {
      res.statusCode = status;
      res.headersSent = true;
      if (headers) {
        if (typeof headers === "object") {
          for (const k of Object.keys(headers)) {
            resHeaders[k.toLowerCase()] = headerValue(headers[k]);
          }
        }
      }
      return res;
    },
    write(chunk, encoding) {
      if (typeof chunk === "string") chunk = Buffer.from(chunk, encoding);
      else if (!(chunk instanceof Uint8Array)) chunk = Buffer.from(String(chunk));
      bodyChunks.push(chunk);
      return true;
    },
    end(chunk, encoding) {
      if (ended) return res;
      ended = true;
      if (chunk !== undefined && chunk !== null) {
        if (typeof chunk === "string") chunk = Buffer.from(chunk, encoding);
        else if (!(chunk instanceof Uint8Array)) chunk = Buffer.from(String(chunk));
        bodyChunks.push(chunk);
      }
      const body = Buffer.concat(bodyChunks);
      parentPort.postMessage({
        id: msg.id,
        status: res.statusCode,
        headers: resHeaders,
        body: body.length > 0 ? body.toString("base64") : null,
      });
      return res;
    },
  };

  try {
    const result = handler(req, res);
    if (result && typeof result.catch === "function") {
      result.catch((err) => {
        if (!ended) {
          ended = true;
          parentPort.postMessage({
            id: msg.id,
            status: 500,
            headers: { "content-type": "text/plain" },
            body: Buffer.from(err.message || "Internal Server Error").toString("base64"),
          });
        }
      });
    }
  } catch (err) {
    if (!ended) {
      ended = true;
      parentPort.postMessage({
        id: msg.id,
        status: 500,
        headers: { "content-type": "text/plain" },
        body: Buffer.from(err.message || "Internal Server Error").toString("base64"),
      });
    }
  }
});
"#;

/// Run the entry; Ok carries the process exit code (0, or a natural-exit
/// process.exitCode the script declared — Node honors it, so does oam).
fn run_file(
    file: &Path,
    script_args: &[String],
    inspect: Option<(std::net::SocketAddr, bool)>,
    replay_mode: oam_engine::ReplayMode,
) -> Result<u8, (Vec<Diagnostic>, u8)> {
    // Flags parsed before the subcommand (fork's [...execArgv, "run", file]
    // shape) were stashed by main; a direct `oam run` has none.
    let flags = NODE_FLAGS.get().cloned().unwrap_or_default();
    run_file_with_flags(file, script_args, inspect, replay_mode, &flags)
}

/// Whether `arg` names an existing script file as node's main-entry lookup
/// sees it: on Windows through the namespaced path, so `app.js.` is not
/// `app.js` and `NUL` is not the device.
fn script_is_file(arg: &str) -> bool {
    oam_engine::module_key(Path::new(arg)).is_ok_and(|key| oam_loader::fs_os_path(&key).is_file())
}

fn run_file_with_flags(
    file: &Path,
    script_args: &[String],
    inspect: Option<(std::net::SocketAddr, bool)>,
    replay_mode: oam_engine::ReplayMode,
    flags: &NodeFlags,
) -> Result<u8, (Vec<Diagnostic>, u8)> {
    if let Some("json") = file.extension().and_then(|e| e.to_str()) {
        return Err(err_exit(vec![Diagnostic::new(
            "OAM-MOD0003",
            Severity::Error,
            Origin::Resolve,
            format!(
                "a .json file is not a program — import it from a script instead: {}",
                file.display()
            ),
        )]));
    }
    let mut rt = oam_engine::JsRuntime::new_with_permissions(flags.permissions());
    // process.argv: [exe, absolute script path, ...script args] — Node's
    // shape. Script args arrive after `--` (cargo-run convention).
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "oam".to_string());
    let script = std::path::absolute(file)
        .unwrap_or_else(|_| file.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let mut argv = vec![exe, script];
    argv.extend(script_args.iter().cloned());
    rt.set_process_argv(argv);

    if !matches!(replay_mode, oam_engine::ReplayMode::Off) {
        // A trace that cannot be read or parsed ends the run here: carrying
        // on would run the program live, with the real I/O and randomness
        // --replay was asked to stand in for.
        if let Err(message) = rt.set_replay_mode(replay_mode) {
            return Err(err_exit(vec![Diagnostic::new(
                "OAM-RT0002",
                Severity::Error,
                Origin::Runtime,
                message,
            )]));
        }
        // Likewise a patch script that fails: the run would record or replay
        // with some sources unpatched.
        if let Err(message) = rt.apply_replay_patches() {
            return Err(err_exit(vec![Diagnostic::new(
                "OAM-RT0002",
                Severity::Error,
                Origin::Runtime,
                message,
            )]));
        }
    }

    if let Some((addr, brk)) = inspect {
        match rt.attach_inspector(addr, brk) {
            Ok(url) => {
                // Node prints these two lines to stderr; tooling scrapes the
                // first for the WebSocket URL.
                eprintln!("Debugger listening on {url}");
                eprintln!("For help, see: https://oamjs.org/docs/inspector");
            }
            Err(e) => {
                return Err(err_exit(vec![Diagnostic::new(
                    "OAM-RT0004",
                    Severity::Error,
                    Origin::Runtime,
                    format!("could not start inspector on {addr}: {e}"),
                )]));
            }
        }
    }

    flags.install(&mut rt);
    if let Err(code) = flags.apply_env_files(&mut rt) {
        return Err((Vec::new(), code));
    }
    flags.install_exec_argv(&mut rt);

    // Entry routing follows module kind: .cjs, a "type": "commonjs" .js, or
    // a typeless .js without module syntax runs as a CJS program through
    // interop; everything else is the ESM graph, as in node.
    let result = if rt.entry_module_kind(file) == oam_loader::ModuleKind::Cjs {
        rt.execute_cjs(file, &CliHost)
    } else {
        rt.execute_module(file, &CliHost)
    };
    settle_run(&mut rt, result)
}

/// How a run that has returned to the CLI ends, shared by `oam run`, `-e`
/// and the embedded entry: the 'exit' emit and the final status, or the
/// diagnostics with the status to exit with. The diagnostics are not
/// rendered here; the caller renders them after this returns, so a regular
/// fatal's report follows the 'exit' listeners, as node prints it.
fn settle_run(
    rt: &mut oam_engine::JsRuntime,
    result: Result<(), Vec<Diagnostic>>,
) -> Result<u8, (Vec<Diagnostic>, u8)> {
    match result {
        Ok(()) => {
            rt.emit_process_exit();
            // Node's EmitExit RE-READS process.exitCode after the 'exit'
            // handlers ran: a handler mutation decides the final code.
            Ok(exit_status(rt.process_exit_code().unwrap_or(0)))
        }
        Err(diagnostics) => {
            // Fatal sub-codes (6 = _fatalException monkeypatched away,
            // 7 = throwing uncaughtException handler): Node exits WITHOUT
            // emitting 'exit', and the code is not handler-overridable.
            let sub_code = rt
                .execute_script_draining(
                    "<fatal-sub-code>",
                    "String((globalThis.process && globalThis.process.__oamFatalCode) || '')",
                    oam_engine::AfterScript::Nothing,
                )
                .ok()
                .and_then(|s| s.parse::<u8>().ok());
            if let Some(code) = sub_code {
                // This return skips `emit_process_exit`, so the JS 'exit'
                // listeners never run -- including the one that puts the
                // terminal back into cooked mode. Drain the hooks by hand.
                // Hooks only: the caller still renders `diagnostics`, and the
                // artifact sweep can wait for the normal exit path.
                oam_engine::run_exit_hooks();
                return Err((diagnostics, code));
            }
            // Regular fatal: Node forces process.exitCode = 1 at
            // TriggerUncaughtException (an earlier script assignment loses,
            // unless process.exit() was already exiting -- fatal_exit_shape),
            // emits 'exit', then re-reads: a handler mutating exitCode (98,
            // or back to 0) decides the final code.
            let (exit_code_script, after_exit) = fatal_exit_shape(&diagnostics);
            let _ = rt.execute_script_draining(
                "<fatal-exit-code>",
                exit_code_script,
                oam_engine::AfterScript::Nothing,
            );
            rt.emit_process_exit_after(after_exit);
            let final_code = exit_status(rt.process_exit_code().unwrap_or(1));
            Err((diagnostics, final_code))
        }
    }
}

/// The process status for a `process.exitCode` read at natural exit, the
/// same status `process.exit(code)` gives (that path hands the full i32 to
/// `std::process::exit`). POSIX keeps the low byte, so -1 exits 255 and 256
/// exits 0, as node does there. Windows keeps the whole 32-bit code, which
/// an `ExitCode` cannot carry, so a nonzero code whose low byte is 0 exits 1
/// there: a failure is never reported as success.
fn exit_status(code: i32) -> u8 {
    let low = code as u8;
    if cfg!(unix) || code == 0 || low != 0 {
        low
    } else {
        1
    }
}

/// How a run that failed exits: the script that sets `process.exitCode`
/// before the 'exit' emit, and what runs after the emit.
///
/// A fatal exception: node forces exitCode 1 (TriggerUncaughtException,
/// unconditionally -- an earlier assignment loses), emits 'exit', and runs
/// nothing after it, no promise job, no tick. Unless the process is already
/// exiting -- the throw came out of `process.exit()`'s own 'exit' emit --
/// when `_fatalException` leaves exitCode alone: `process.exit(3)` with a
/// throwing listener exits 3 (#399 item 7). A top-level await that never
/// settled is no exception to node: it exits naturally, with the exitCode
/// the script set or else 13 (kUnsettledTopLevelAwait), and drains the
/// promise jobs the 'exit' listeners queue. Either way a listener that
/// changes exitCode decides the final code.
fn fatal_exit_shape(
    diagnostics: &[oam_diagnostics::Diagnostic],
) -> (&'static str, oam_engine::AfterScript) {
    let unsettled = !diagnostics.is_empty() && diagnostics.iter().all(|d| d.code == "OAM-RT0003");
    if unsettled {
        (
            "(function () { var p = globalThis.process; if (p && p.exitCode === undefined) { p.exitCode = 13; } })();",
            oam_engine::AfterScript::Microtasks,
        )
    } else {
        (
            "(function () { var p = globalThis.process; if (p && !p._exiting) { p.exitCode = 1; } })();",
            oam_engine::AfterScript::Nothing,
        )
    }
}

/// Pre-engine failure: diagnostics with Node's generic fatal exit code 1.
fn err_exit(diagnostics: Vec<Diagnostic>) -> (Vec<Diagnostic>, u8) {
    (diagnostics, 1)
}

// -- oam compile: embed a pre-bundled JS file into a standalone binary --

/// Magic trailers marking an embedded payload, checked at startup.
/// - v1 (JS only):     `[JS][u64 LE js_len][b"OAMEXEC\0"]` (16-byte trailer)
/// - v2 (JS+bytecode): `[JS][bytecode][u64 LE js_len][u64 LE bc_len][b"OAMEXC2\0"]`
///   (24-byte trailer). v2 embeds V8 bytecode so the compiled binary's first
///   run skips parse+compile even with no writable cache dir.
///
/// Both are read by `extract_embedded`. `oam compile` writes v2 when bytecode
/// production succeeds, else falls back to v1.
const COMPILE_MAGIC: &[u8; 8] = b"OAMEXEC\0";
const COMPILE_MAGIC_V2: &[u8; 8] = b"OAMEXC2\0";

/// True when `bytes` already ends with either compile trailer magic, i.e. it
/// is itself a compile output rather than a plain oam binary. Used to reject
/// such a file as a `--carrier`: appending onto it would nest payloads, and
/// since the loader reads the LAST trailer it would silently keep running the
/// older embedded program.
fn ends_with_compile_magic(bytes: &[u8]) -> bool {
    let Some(tail) = bytes.get(bytes.len().wrapping_sub(8)..) else {
        return false;
    };
    tail == COMPILE_MAGIC.as_slice() || tail == COMPILE_MAGIC_V2.as_slice()
}

/// clap subcommand names. Lifted to module scope because TWO places need the
/// same list and they must not drift: the bare-script dispatch (a real
/// subcommand wins over a same-named file in the cwd) and `space_form_hint`
/// (a subcommand after a bare grant is a legitimate shape, not a mis-typed
/// list). Duplicating it once already produced a regression that broke
/// `oam --permission --allow-env help`.
const SUBCOMMANDS: &[&str] = &[
    "run",
    "test",
    "repl",
    "check",
    "daemon",
    "mcp",
    "serve",
    "install",
    "ci",
    "remove",
    "add",
    "trust",
    "compile",
    "cache",
    "self-update",
    // `update` is a real subcommand of its own (the dependency-upgrade
    // command), not clap's alias of `self-update`: a cwd FILE named `update`
    // must lose the bare-script dispatch to it, and `oam --allow-env update`
    // must dispatch instead of firing the space-form hint. v0.21.1 through
    // v0.23.1 spelled it as `self-update`'s visible alias; `oam self-update`
    // is now the only spelling for updating the binary.
    "update",
    "help",
    // The hidden daemon-server subcommand is still a subcommand: a stray cwd
    // file named like it must not win the bare-script dispatch over clap.
    "__oamd-ts",
];

/// Catch the space-separated grant form (`--allow-net 127.0.0.1:5432`) that
/// Deno accepts and oam does not.
///
/// A bare `--allow-net` consumes only itself, so the next token falls through
/// as the script path -- and the run dies with "cannot find module
/// 127.0.0.1:5432", which points at the wrong thing entirely. The test is
/// "the next token is not a flag AND does not exist on disk": the script must
/// exist for the run to succeed at all, so a non-existent non-flag there is
/// always a mistake, whether a space-form grant or a typo'd path. Returns the
/// message to print, or None when the argument is fine.
///
/// `--allow-fs-read` has no bare form, so this ambiguity is unique to the two
/// grants that do.
fn space_form_hint(flag: &str, next: Option<&String>) -> Option<String> {
    let next = next?;
    // A subcommand after node-style flags is a legitimate shape -- the
    // dispatch below lets a real subcommand win -- and subcommand names are
    // neither flags nor files, so without this they read as mis-typed grant
    // lists and `oam --permission --allow-env help` dies instead of running.
    if next.starts_with('-') || SUBCOMMANDS.contains(&next.as_str()) || Path::new(next).exists() {
        return None;
    }
    Some(format!(
        "oam: `{flag} {next}` -- {flag} takes its list with '=' (e.g. {flag}={next}), not a space.\n\
         A bare {flag} grants everything; as written, '{next}' was taken as the script path and does not exist."
    ))
}

/// Same check against a file, reading only its final 8 bytes. A carrier is a
/// whole oam binary (tens of MB), so this must not slurp the file.
fn file_ends_with_compile_magic(path: &Path) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    if f.metadata()?.len() < 8 {
        return Ok(false);
    }
    let mut magic = [0u8; 8];
    f.seek(SeekFrom::End(-8))?;
    f.read_exact(&mut magic)?;
    Ok(ends_with_compile_magic(&magic))
}

/// Inspect the tail of the current executable for an embedded payload.
/// Returns `Some((source, bytecode))` where `bytecode` is `Some` only for a
/// v2 binary that carries embedded V8 bytecode; `None` for a normal CLI
/// binary. Both the v1 and v2 trailer formats are recognized.
fn extract_embedded() -> Option<(String, Option<Vec<u8>>)> {
    let exe = std::env::current_exe().ok()?;
    let mut f = std::fs::File::open(&exe).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 8 {
        return None;
    }
    // The magic is always the final 8 bytes.
    let mut magic = [0u8; 8];
    f.seek(SeekFrom::End(-8)).ok()?;
    f.read_exact(&mut magic).ok()?;

    if &magic == COMPILE_MAGIC_V2 {
        // v2 trailer (24 bytes): [js_len u64][bc_len u64][magic].
        if file_len < 24 {
            return None;
        }
        let mut lens = [0u8; 16];
        f.seek(SeekFrom::End(-24)).ok()?;
        f.read_exact(&mut lens).ok()?;
        let js_len = u64::from_le_bytes(lens[0..8].try_into().unwrap());
        let bc_len = u64::from_le_bytes(lens[8..16].try_into().unwrap());
        // The two payloads + 24-byte trailer must fit in the file.
        let payload = js_len.checked_add(bc_len)?;
        if payload > file_len - 24 {
            return None;
        }
        let js_off = file_len - 24 - payload;
        f.seek(SeekFrom::Start(js_off)).ok()?;
        let mut js_buf = vec![0u8; js_len as usize];
        f.read_exact(&mut js_buf).ok()?;
        // The cursor is now at the start of the bytecode (js_off + js_len).
        let mut bc_buf = vec![0u8; bc_len as usize];
        f.read_exact(&mut bc_buf).ok()?;
        let source = String::from_utf8(js_buf).ok()?;
        let bytecode = (!bc_buf.is_empty()).then_some(bc_buf);
        return Some((source, bytecode));
    }

    if &magic == COMPILE_MAGIC {
        // v1 trailer (16 bytes): [js_len u64][magic]. JS only.
        if file_len < 16 {
            return None;
        }
        let mut len_bytes = [0u8; 8];
        f.seek(SeekFrom::End(-16)).ok()?;
        f.read_exact(&mut len_bytes).ok()?;
        let js_len = u64::from_le_bytes(len_bytes);
        if js_len > file_len - 16 {
            return None;
        }
        let offset = file_len - 16 - js_len;
        f.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0u8; js_len as usize];
        f.read_exact(&mut buf).ok()?;
        return Some((String::from_utf8(buf).ok()?, None));
    }

    None
}

/// Node process-level flags accepted before any oam subcommand (also read
/// from NODE_OPTIONS). They reach JS as non-enumerable globals -- node's own
/// test/common leaked-globals check walks enumerable globals.
#[derive(Default, Clone, PartialEq)]
struct NodeFlags {
    pending_deprecation: bool,
    /// `--enable-source-maps` / `--no-enable-source-maps`, each occurrence as
    /// argv spelled it (an `=value` included), for `process.execArgv` only.
    /// oam's own source-position remap of transpiled files (js/bootstrap.js's
    /// Error.prepareStackTrace) is always on, so the flag switches nothing
    /// here -- it is accepted and reflected so launchers that pass it run
    /// (docs/node-divergences.md entry 25).
    source_maps: Vec<String>,
    /// `--process-timeout=<v>` and `--report-on-process-timeout` /
    /// `--no-report-on-process-timeout` as argv gave them, in order, for
    /// `process.execArgv` only (node lists every occurrence, spelled as
    /// given; a spaced value as "flag", "value"). Never set from
    /// NODE_OPTIONS -- node refuses the options there (exit 9).
    process_timeout_argv: Vec<String>,
    expose_gc: bool,
    permission: bool,
    /// Node's granular grants. Only meaningful under `--permission`, which
    /// denies everything first. One value per occurrence of the flag, in
    /// order: a repeated flag adds to the earlier ones, as node's does.
    allow_fs_read: Vec<String>,
    allow_fs_write: Vec<String>,
    /// `--allow-net[=list]` and `--allow-env[=list]`, one value per
    /// occurrence. Bare form grants everything (stored as `"*"`); `=a,b`
    /// grants a list.
    ///
    /// Without these, `permissions()` hardcoded net and env closed, so
    /// `--permission` denied all network access with no way to open it. That
    /// made the whole permission model unusable for any server: a process
    /// that cannot open a socket has nothing left to do.
    ///
    /// Both are enforced end to end. `Permissions::check_env` already existed
    /// (oam_engine/src/permissions.rs:142) but nothing called it -- `op_env`
    /// copied the whole environment unconditionally, so env reads succeeded
    /// under `--permission` regardless of any grant. `op_env` now filters
    /// through it, so a denied variable is absent from `process.env` rather
    /// than throwing: it is a snapshot object with no per-property hook, and
    /// an exception would leak the names of variables the script may not see.
    allow_net: Vec<String>,
    allow_env: Vec<String>,
    allow_child_process: bool,
    allow_worker: bool,
    allow_addons: bool,
    /// `--env-file=P` (required) and `--env-file-if-exists=P` (optional), in
    /// command-line order -- Node applies them left to right, later files
    /// winning.
    env_files: Vec<(String, bool)>,
    /// `--input-type=commonjs|module`: how `--eval` source is interpreted.
    /// oam runs eval from a real file, so this picks the extension.
    input_type: Option<String>,
    no_warnings: bool,
    no_deprecation: bool,
    /// `--trace-warnings` / `--trace-deprecation`: the default warning
    /// printer writes the warning's stack (every warning / deprecations),
    /// read from `process.traceProcessWarnings` / `process.traceDeprecation`.
    trace_warnings: bool,
    trace_deprecation: bool,
    /// `--throw-deprecation`: `process.throwDeprecation`, which makes
    /// process.emitWarning throw a deprecation on the next tick instead of
    /// printing it (`--no-deprecation` still wins, as in node).
    throw_deprecation: bool,
    /// `--trace-uncaught`: a fatal report ends with the stack V8 captured
    /// at the throw (`Thrown at:`) instead of the hint naming this flag.
    trace_uncaught: bool,
    disabled_warnings: Vec<String>,
    redirect_warnings: Option<String>,
    /// Node flags that are really V8 flags: forwarded verbatim before
    /// V8::initialize rather than reimplemented.
    allow_natives_syntax: bool,
    /// `--zero-fill-buffers`: Buffer.allocUnsafe behaves like Buffer.alloc.
    zero_fill_buffers: bool,
    /// The Web Storage toggles given (`--[no-]experimental-webstorage`,
    /// `--[no-]webstorage`), in order, as spelled: the last one decides
    /// (`webstorage_enabled`), and execArgv hands them all back. None given
    /// is OFF: node defaults the option to HAVE_SQLITE and oam has no
    /// SQLite, so it is a no-SQLite node; turning it on is oam's extension
    /// (an in-memory sessionStorage such a node cannot provide).
    webstorage: Vec<&'static str>,
    /// `--title=x`: the initial process.title.
    title: Option<String>,
    /// `--expose-internals`: make `require('internal/...')` resolve. A
    /// test/debug surface in Node too -- never listed in builtinModules.
    expose_internals: bool,
    experimental_vm_modules: bool,
    /// `--max-http-header-size=N`, as given (node parses it like strtoull:
    /// `12abc` is 12). Kept raw so execArgv hands it back unchanged.
    max_http_header_size: Option<String>,
    /// It was given as two tokens (`--max-http-header-size N`), which is how
    /// execArgv hands it back.
    max_http_header_size_spaced: bool,
    /// `--v8-pool-size=N`: the V8 platform's worker-thread count (see
    /// oam_engine::set_v8_pool_size). Kept raw, like the header size, so
    /// execArgv hands it back unchanged and a fork child sizes its pool the
    /// same way.
    v8_pool_size: Option<String>,
    v8_pool_size_spaced: bool,
    /// `--insecure-http-parser`.
    insecure_http_parser: bool,
    /// `--trace-require-module=all|no-node-modules`: the once-per-process
    /// ExperimentalWarning when a CommonJS module require()s an ES module
    /// (node 22 prints none without it). `no-node-modules` leaves out a
    /// require made from inside node_modules. Spaced as for the header size.
    trace_require_module: Option<String>,
    trace_require_module_spaced: bool,
    /// `--dns-result-order=verbatim|ipv4first|ipv6first`: the initial
    /// `dns.getDefaultResultOrder()`, per thread. Spaced as for the header
    /// size.
    dns_result_order: Option<String>,
    dns_result_order_spaced: bool,
    /// `--max-old-space-size=N`: the V8 heap cap, in megabytes, ahead of
    /// `OAM_MAX_HEAP_MB` (`resolve_max_old_space`). Kept raw so execArgv
    /// hands it back unchanged and a fork child sizes its heap the same way.
    /// Spaced as for the header size.
    max_old_space_mb: Option<String>,
    max_old_space_mb_spaced: bool,
    /// A `--max-old-space-size` in NODE_OPTIONS that node refuses with exit 9
    /// before anything runs (argv's is refused where it is parsed).
    max_old_space_refused: Option<MaxOldSpaceRefusal>,
    /// The spelling of a `--dns-result-order` given no value in
    /// NODE_OPTIONS, which node refuses at startup with exit 9.
    dns_result_order_missing: Option<&'static str>,
    /// `--tls-min-v1.0` / `--tls-min-v1.1` / `--tls-min-v1.2` /
    /// `--tls-min-v1.3` and `--tls-max-v1.2` / `--tls-max-v1.3`: the initial
    /// `tls.DEFAULT_MIN_VERSION` / `DEFAULT_MAX_VERSION`, so the default
    /// version range of every TLS connection and server. Each is kept as
    /// given -- execArgv hands every one back -- and node's precedence when
    /// several are set is applied by `tls_default_versions`.
    tls_min_v1_0: bool,
    tls_min_v1_1: bool,
    tls_min_v1_2: bool,
    tls_min_v1_3: bool,
    tls_max_v1_2: bool,
    tls_max_v1_3: bool,
    /// argv's node flags as spelled, in the order given, for `process.execArgv`
    /// (node reflects argv's flags in argv order). Filled by the argv scan;
    /// empty for a set built without parsing argv (unit tests, NODE_OPTIONS),
    /// where `exec_argv` falls back to the field-bucket order. argv only,
    /// never NODE_OPTIONS.
    argv_order: Vec<String>,
    /// The flags argv gave, kept apart from NODE_OPTIONS's once the two are
    /// merged (`merged`): what `process.execArgv` reflects, node listing
    /// only argv there. None on a set that was never merged.
    argv: Option<Box<NodeFlags>>,
}

impl NodeFlags {
    /// NODE_OPTIONS's flags (`self`) under argv's: a value argv gave wins,
    /// a toggle either gave is on, a list holds the environment's entries
    /// then argv's (node applies NODE_OPTIONS first, so a later `--env-file`
    /// on the command line still wins, and a permission grant in either
    /// holds), and `argv` is kept for execArgv.
    fn merged(self, argv: NodeFlags) -> NodeFlags {
        let env = self;
        let (max_http_header_size, max_http_header_size_spaced) =
            if argv.max_http_header_size.is_some() {
                (
                    argv.max_http_header_size.clone(),
                    argv.max_http_header_size_spaced,
                )
            } else {
                (env.max_http_header_size, env.max_http_header_size_spaced)
            };
        let (trace_require_module, trace_require_module_spaced) =
            if argv.trace_require_module.is_some() {
                (
                    argv.trace_require_module.clone(),
                    argv.trace_require_module_spaced,
                )
            } else {
                (env.trace_require_module, env.trace_require_module_spaced)
            };
        let (dns_result_order, dns_result_order_spaced) = if argv.dns_result_order.is_some() {
            (argv.dns_result_order.clone(), argv.dns_result_order_spaced)
        } else {
            (env.dns_result_order, env.dns_result_order_spaced)
        };
        let (v8_pool_size, v8_pool_size_spaced) = if argv.v8_pool_size.is_some() {
            (argv.v8_pool_size.clone(), argv.v8_pool_size_spaced)
        } else {
            (env.v8_pool_size, env.v8_pool_size_spaced)
        };
        let (max_old_space_mb, max_old_space_mb_spaced) = if argv.max_old_space_mb.is_some() {
            (argv.max_old_space_mb.clone(), argv.max_old_space_mb_spaced)
        } else {
            (env.max_old_space_mb, env.max_old_space_mb_spaced)
        };
        NodeFlags {
            pending_deprecation: env.pending_deprecation || argv.pending_deprecation,
            // Both sources (NODE_OPTIONS allows the flag too), argv's under
            // the environment's; execArgv still reflects argv's alone,
            // because `argv` is kept aside for it.
            source_maps: [env.source_maps, argv.source_maps.clone()].concat(),
            // argv's alone: node refuses --process-timeout in NODE_OPTIONS,
            // so the environment half is always empty.
            process_timeout_argv: argv.process_timeout_argv.clone(),
            expose_gc: env.expose_gc || argv.expose_gc,
            permission: env.permission || argv.permission,
            allow_fs_read: [env.allow_fs_read, argv.allow_fs_read.clone()].concat(),
            allow_fs_write: [env.allow_fs_write, argv.allow_fs_write.clone()].concat(),
            allow_net: [env.allow_net, argv.allow_net.clone()].concat(),
            allow_env: [env.allow_env, argv.allow_env.clone()].concat(),
            allow_child_process: env.allow_child_process || argv.allow_child_process,
            allow_worker: env.allow_worker || argv.allow_worker,
            allow_addons: env.allow_addons || argv.allow_addons,
            env_files: [env.env_files, argv.env_files.clone()].concat(),
            input_type: argv.input_type.clone().or(env.input_type),
            no_warnings: env.no_warnings || argv.no_warnings,
            no_deprecation: env.no_deprecation || argv.no_deprecation,
            trace_warnings: env.trace_warnings || argv.trace_warnings,
            trace_deprecation: env.trace_deprecation || argv.trace_deprecation,
            throw_deprecation: env.throw_deprecation || argv.throw_deprecation,
            trace_uncaught: env.trace_uncaught || argv.trace_uncaught,
            disabled_warnings: [env.disabled_warnings, argv.disabled_warnings.clone()].concat(),
            redirect_warnings: argv.redirect_warnings.clone().or(env.redirect_warnings),
            allow_natives_syntax: env.allow_natives_syntax || argv.allow_natives_syntax,
            zero_fill_buffers: env.zero_fill_buffers || argv.zero_fill_buffers,
            webstorage: [env.webstorage, argv.webstorage.clone()].concat(),
            title: argv.title.clone().or(env.title),
            expose_internals: env.expose_internals || argv.expose_internals,
            experimental_vm_modules: env.experimental_vm_modules || argv.experimental_vm_modules,
            max_http_header_size,
            max_http_header_size_spaced,
            v8_pool_size,
            v8_pool_size_spaced,
            trace_require_module,
            trace_require_module_spaced,
            dns_result_order,
            dns_result_order_spaced,
            dns_result_order_missing: env
                .dns_result_order_missing
                .or(argv.dns_result_order_missing),
            max_old_space_mb,
            max_old_space_mb_spaced,
            max_old_space_refused: env
                .max_old_space_refused
                .or(argv.max_old_space_refused.clone()),
            insecure_http_parser: env.insecure_http_parser || argv.insecure_http_parser,
            tls_min_v1_0: env.tls_min_v1_0 || argv.tls_min_v1_0,
            tls_min_v1_1: env.tls_min_v1_1 || argv.tls_min_v1_1,
            tls_min_v1_2: env.tls_min_v1_2 || argv.tls_min_v1_2,
            tls_min_v1_3: env.tls_min_v1_3 || argv.tls_min_v1_3,
            tls_max_v1_2: env.tls_max_v1_2 || argv.tls_max_v1_2,
            tls_max_v1_3: env.tls_max_v1_3 || argv.tls_max_v1_3,
            argv_order: argv.argv_order.clone(),
            argv: Some(Box::new(argv)),
        }
    }

    /// Whether Web Storage is on: the last toggle given turns it on unless it
    /// is a `--no-` negation (node v26.13.1: `--webstorage --no-webstorage`
    /// is off, `NODE_OPTIONS=--webstorage` under argv's `--no-webstorage` is
    /// off). Off with none, as a node built without SQLite.
    fn webstorage_enabled(&self) -> bool {
        self.webstorage
            .last()
            .is_some_and(|spelling| !spelling.starts_with("--no-"))
    }

    /// The initial `tls.DEFAULT_MIN_VERSION` / `DEFAULT_MAX_VERSION` the
    /// flags ask for, in node's precedence (lib/tls.js: the first of
    /// --tls-min-v1.0, v1.1, v1.2, v1.3 that is set names the minimum, and
    /// --tls-max-v1.3 beats --tls-max-v1.2, from argv and NODE_OPTIONS
    /// together), or None for node's own default.
    fn tls_default_versions(&self) -> (Option<&'static str>, Option<&'static str>) {
        let min = if self.tls_min_v1_0 {
            Some("TLSv1")
        } else if self.tls_min_v1_1 {
            Some("TLSv1.1")
        } else if self.tls_min_v1_2 {
            Some("TLSv1.2")
        } else if self.tls_min_v1_3 {
            Some("TLSv1.3")
        } else {
            None
        };
        let max = if self.tls_max_v1_3 {
            Some("TLSv1.3")
        } else if self.tls_max_v1_2 {
            Some("TLSv1.2")
        } else {
            None
        };
        (min, max)
    }

    /// Publish `--max-http-header-size` / `--insecure-http-parser` to the
    /// process-wide state oam_core reads (they are not per-runtime: workers
    /// share them, as in node).
    fn apply_http_parser_flags(&self) {
        use oam_engine::http_head;
        if let Some(raw) = &self.max_http_header_size {
            http_head::set_max_http_header_size(http_head::parse_max_header_size_flag(raw));
        }
        if self.insecure_http_parser {
            http_head::set_insecure_http_parser(true);
        }
    }

    fn install(&self, rt: &mut oam_engine::JsRuntime) {
        let env_is_1 = |name: &str| std::env::var(name).as_deref() == Ok("1");
        // NODE_PENDING_DEPRECATION is one of node's options, read once at
        // startup; a worker that inherits this process's options inherits it.
        let mut options = self.clone();
        options.pending_deprecation |= env_is_1("NODE_PENDING_DEPRECATION");
        let mut js = options.environment_js(env_is_1("NODE_NO_WARNINGS"));
        js.push_str(&self.process_js());
        if !js.is_empty() {
            let _ = rt.execute_script("<flags>", &js);
            rt.sync_trace_uncaught();
            // node's initializeDns at startup: a refused option ends the
            // process with the error's fatal report, exit 1, before any user
            // code runs (nothing is written or registered yet).
            if let Err(report) = rt.check_startup_options() {
                eprint!("{report}");
                oam_engine::run_exit_cleanup();
                std::process::exit(1);
            }
            // oam.fork()'s in-process pool gets its own isolate; publish the
            // same snippet so it inherits the flags instead of starting
            // clean. (A worker_threads Worker decides its own: see
            // worker_flags_js.)
            oam_engine::set_inherited_flags_js(js);
        }
        PARENT_OPTIONS.set(options).ok();
    }

    /// The flags node keeps per environment -- each worker_threads Worker has
    /// its own, decided by its `execArgv` and `env` -- as the JS snippet that
    /// installs them. `no_warnings_env` is NODE_NO_WARNINGS=1 in that
    /// environment's process.env.
    fn environment_js(&self, no_warnings_env: bool) -> String {
        let mut js = String::new();
        if self.pending_deprecation {
            js.push_str(&define_flag_global(
                "__oamPendingDeprecation",
                "true".into(),
            ));
            // node's initializeDeprecations wraps process.binding() with
            // deprecate(..., 'DEP0111') when --pending-deprecation is on.
            // Done here, after the flag global exists, so a Worker's own
            // flags wrap that environment's process the same way.
            js.push_str("globalThis.__oamNode.installDeprecations();");
        }
        // --no-warnings, and NODE_NO_WARNINGS=1 which is the same thing to
        // node: the default 'warning' listener is not there at all, so
        // `process.listenerCount("warning")` is 0 (the event is still
        // emitted to a program's own listeners).
        if self.no_warnings || no_warnings_env {
            let def = define_flag_global;
            js.push_str(&def("__oamNoWarnings", "true".into()));
            js.push_str(
                "for (const f of globalThis.process.listeners('warning')) \
                   if (f.name === 'onWarning') globalThis.process.removeListener('warning', f);",
            );
        }
        let def = define_flag_global;
        if self.no_deprecation {
            js.push_str(&def("__oamNoDeprecation", "true".into()));
        }
        // node defines these only when the flag is given (absent otherwise,
        // not false), read-only, enumerable and configurable (measured on
        // v22.22.2, noDeprecation and throwDeprecation included; a plain
        // assignment left noDeprecation writable); the printer reads them on
        // each warning, so a program without the flag can still set them.
        for (set, name) in [
            (self.no_deprecation, "noDeprecation"),
            (self.trace_warnings, "traceProcessWarnings"),
            (self.trace_deprecation, "traceDeprecation"),
            (self.throw_deprecation, "throwDeprecation"),
        ] {
            if set {
                js.push_str(&format!(
                    "Object.defineProperty(globalThis.process, '{name}', \
                       {{ value: true, writable: false, enumerable: true, configurable: true }});"
                ));
            }
        }
        // The engine reads it once the snippet has run
        // (JsRuntime::sync_trace_uncaught), to capture uncaught throws'
        // stacks before any user code runs.
        if self.trace_uncaught {
            js.push_str(&def("__oamTraceUncaught", "true".into()));
        }
        if !self.disabled_warnings.is_empty() {
            let list =
                serde_json::to_string(&self.disabled_warnings).unwrap_or_else(|_| "[]".into());
            js.push_str(&def("__oamDisabledWarnings", list));
        }
        if let Some(path) = &self.redirect_warnings {
            let p = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".into());
            js.push_str(&def("__oamRedirectWarnings", p));
        }
        // cjs.rs reads it on the first require() of an ES module. node keeps
        // it per environment, so a worker's own execArgv / NODE_OPTIONS
        // decide it. The value is one of node's two words, so quoting it is
        // all the escaping it needs.
        if let Some(mode) = &self.trace_require_module {
            js.push_str(&def("__oamTraceRequireModule", format!("\"{mode}\"")));
        }
        // node:dns reads it as the initial default result order. A value
        // other than node's three is refused by the environment's startup
        // check (`__oamCheckStartupOptions`, node's initializeDns), which
        // `install` and a worker run right after this snippet.
        if let Some(order) = &self.dns_result_order {
            let quoted = serde_json::to_string(order).unwrap_or_else(|_| "null".into());
            js.push_str(&def("__oamDnsResultOrder", quoted));
        }
        // node:tls reads these as the initial DEFAULT_MIN_VERSION /
        // DEFAULT_MAX_VERSION (the names are node's own four, so quoting
        // them is all the escaping they need).
        // Web Storage is per environment in node (setupWebStorage runs in
        // every thread's pre-execution), so a worker's own execArgv /
        // NODE_OPTIONS decide it. Off, nothing is defined at all.
        if self.webstorage_enabled() {
            js.push_str("globalThis.__oamNode.installWebStorage();");
        }
        let (tls_min, tls_max) = self.tls_default_versions();
        if let Some(v) = tls_min {
            js.push_str(&def("__oamTlsMinVersion", format!("\"{v}\"")));
        }
        if let Some(v) = tls_max {
            js.push_str(&def("__oamTlsMaxVersion", format!("\"{v}\"")));
        }
        js
    }

    /// The flags node keeps for the whole process (a Worker refuses them in
    /// its `execArgv` with ERR_WORKER_INVALID_EXEC_ARGV, and every thread
    /// has them), as the JS snippet that installs them.
    fn process_js(&self) -> String {
        let mut js = String::new();
        if self.zero_fill_buffers {
            js.push_str(&define_flag_global("__oamZeroFillBuffers", "true".into()));
        }
        if let Some(title) = &self.title {
            let t = serde_json::to_string(title).unwrap_or_else(|_| "\"\"".into());
            js.push_str(&format!("globalThis.process.title = {t};"));
        }
        js
    }

    /// Apply `--env-file` before the program runs. Node parses these in C++
    /// (node_dotenv.cc); oam reuses the same parser userland gets via
    /// `process.loadEnvFile` so the two can never drift. Err = exit code 9,
    /// matching Node's abort on a missing required file.
    fn apply_env_files(&self, rt: &mut oam_engine::JsRuntime) -> Result<(), u8> {
        for (path, required) in &self.env_files {
            let literal = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".into());
            // The failure is caught in the script and handed back as
            // [code, message], so a file that is there but cannot be loaded
            // (a directory, one this user cannot read) is not reported as
            // missing: node's `not found` wording is kept for ENOENT alone.
            let script = format!(
                "(function () {{ try {{ globalThis.process.loadEnvFile({literal}); return ''; }} \
                 catch (e) {{ return JSON.stringify([String((e && e.code) || ''), \
                 String((e && e.message) || e)]); }} }})()"
            );
            let failure = match rt.execute_script("<env-file>", &script) {
                Ok(out) if out.is_empty() => continue,
                Ok(out) => env_file_failure(&out),
                Err(_) => (String::new(), "could not be loaded".to_string()),
            };
            let reason = env_file_failure_reason(&failure.0, &failure.1);
            if *required {
                let exe = std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "oam".to_string());
                eprintln!("{exe}: {path}: {reason}");
                return Err(9);
            }
            if failure.0 == "ENOENT" {
                eprintln!("{path} not found. Continuing without it.");
            } else {
                eprintln!("{path}: {reason}. Continuing without it.");
            }
        }
        Ok(())
    }

    /// Node's `--permission` denies everything not explicitly allowed; oam's
    /// permission checks are already enforced in the native fs/net/env ops,
    /// so the flag just constructs the restrictive option set.
    fn permissions(&self) -> Option<oam_engine::PermissionsOptions> {
        if !self.permission {
            return None;
        }
        // Every occurrence of a flag grants its entries (`values`, in
        // order). A value `*` is "everything", beside any other value, as in
        // node; any other value is a comma-separated allow-list, oam's
        // spelling (node v22 takes a value as one path:
        // docs/node-divergences.md, section 4).
        fn grant(values: &[String]) -> oam_engine::BoolOrList {
            if values.is_empty() {
                return oam_engine::BoolOrList::Bool(false);
            }
            if values.iter().any(|value| value == "*") {
                return oam_engine::BoolOrList::Bool(true);
            }
            oam_engine::BoolOrList::List(
                values
                    .iter()
                    .flat_map(|value| value.split(','))
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(str::to_string)
                    .collect(),
            )
        }
        Some(oam_engine::PermissionsOptions {
            read: grant(&self.allow_fs_read),
            write: grant(&self.allow_fs_write),
            net: grant(&self.allow_net),
            env: grant(&self.allow_env),
            // --allow-addons is node's name for loading native addons, which
            // is what oam's `ffi` permission gates.
            ffi: oam_engine::BoolOrList::Bool(self.allow_addons),
            child: oam_engine::BoolOrList::Bool(self.allow_child_process),
            // Separate from `child` now that a worker INHERITS this permission
            // set. --allow-worker used to imply --allow-child-process because
            // an all-granted worker could spawn its way out; with inheritance
            // that is no longer true, and conflating them over-granted every
            // caller that only wanted a worker.
            worker: oam_engine::BoolOrList::Bool(self.allow_worker),
        })
    }

    /// The subset node reflects in process.execArgv: the flags argv gave,
    /// never NODE_OPTIONS's (a merged set answers for its `argv` half; one
    /// never merged answers for itself).
    ///
    /// Set as `process.execArgv` on a runtime that has just had the flags
    /// installed. Left as the runtime's own empty array when argv gave none.
    fn install_exec_argv(&self, rt: &mut oam_engine::JsRuntime) {
        let exec_argv = self.exec_argv();
        if !exec_argv.is_empty() {
            let json = serde_json::to_string(&exec_argv).unwrap_or_else(|_| "[]".into());
            let _ = rt.execute_script("<flags>", &format!("globalThis.process.execArgv = {json};"));
        }
    }

    /// The flags node reflects in process.execArgv (see `install_exec_argv`).
    fn exec_argv(&self) -> Vec<String> {
        if let Some(argv) = &self.argv {
            return argv.exec_argv();
        }
        // Parsed argv: node's reflection is argv's own tokens, in argv order
        // and as spelled (the argv scan records them as it consumes them).
        if !self.argv_order.is_empty() {
            return self.argv_order.clone();
        }
        let mut out = Vec::new();
        if self.pending_deprecation {
            out.push("--pending-deprecation".into());
        }
        // --enable-source-maps / --no-enable-source-maps, as spelled (the
        // `=value` form included): node reflects the flag as given.
        out.extend(self.source_maps.iter().cloned());
        if self.expose_gc {
            out.push("--expose-gc".into());
        }
        if self.experimental_vm_modules {
            out.push("--experimental-vm-modules".into());
        }
        // Every node option argv gave is listed, the process-wide ones and
        // the ones that name a file included: fork re-spawns with
        // [...execArgv, "run", file], and a child that is not handed
        // `--zero-fill-buffers` allocates unzeroed buffers under a parent
        // that asked for zeroed ones. The valued ones with a `*_spaced` bit
        // (--max-http-header-size, --v8-pool-size, --trace-require-module,
        // --dns-result-order, --max-old-space-size) are handed back in the
        // spelling they were given, a spaced one as two tokens; the rest
        // (--title, --input-type, --env-file, --disable-warning,
        // --redirect-warnings, the --allow-fs-* lists) in the `=` spelling.
        if self.expose_internals {
            out.push("--expose-internals".into());
        }
        if self.allow_natives_syntax {
            out.push("--allow-natives-syntax".into());
        }
        if self.zero_fill_buffers {
            out.push("--zero-fill-buffers".into());
        }
        out.extend(self.webstorage.iter().map(|spelling| spelling.to_string()));
        if let Some(title) = &self.title {
            out.push(format!("--title={title}"));
        }
        if let Some(kind) = &self.input_type {
            out.push(format!("--input-type={kind}"));
        }
        for (path, required) in &self.env_files {
            out.push(if *required {
                format!("--env-file={path}")
            } else {
                format!("--env-file-if-exists={path}")
            });
        }
        if self.permission {
            out.push("--permission".into());
        }
        for list in &self.allow_fs_read {
            out.push(format!("--allow-fs-read={list}"));
        }
        for list in &self.allow_fs_write {
            out.push(format!("--allow-fs-write={list}"));
        }
        // Round-trip the bare form as bare: a script reading process.execArgv
        // to re-spawn itself should get back the flags it was given, not a
        // `=*` spelling node never produces.
        for list in &self.allow_net {
            out.push(if list == "*" {
                "--allow-net".into()
            } else {
                format!("--allow-net={list}")
            });
        }
        for list in &self.allow_env {
            out.push(if list == "*" {
                "--allow-env".into()
            } else {
                format!("--allow-env={list}")
            });
        }
        if self.allow_child_process {
            out.push("--allow-child-process".into());
        }
        if self.allow_worker {
            out.push("--allow-worker".into());
        }
        if self.allow_addons {
            out.push("--allow-addons".into());
        }
        if self.no_warnings {
            out.push("--no-warnings".into());
        }
        if self.no_deprecation {
            out.push("--no-deprecation".into());
        }
        if self.trace_warnings {
            out.push("--trace-warnings".into());
        }
        if self.trace_deprecation {
            out.push("--trace-deprecation".into());
        }
        if self.throw_deprecation {
            out.push("--throw-deprecation".into());
        }
        if self.trace_uncaught {
            out.push("--trace-uncaught".into());
        }
        for w in &self.disabled_warnings {
            out.push(format!("--disable-warning={w}"));
        }
        if let Some(p) = &self.redirect_warnings {
            out.push(format!("--redirect-warnings={p}"));
        }
        if let Some(v) = &self.max_http_header_size {
            if self.max_http_header_size_spaced {
                out.push("--max-http-header-size".into());
                out.push(v.clone());
            } else {
                out.push(format!("--max-http-header-size={v}"));
            }
        }
        if let Some(v) = &self.v8_pool_size {
            if self.v8_pool_size_spaced {
                out.push("--v8-pool-size".into());
                out.push(v.clone());
            } else {
                out.push(format!("--v8-pool-size={v}"));
            }
        }
        if let Some(v) = &self.trace_require_module {
            if self.trace_require_module_spaced {
                out.push("--trace-require-module".into());
                out.push(v.clone());
            } else {
                out.push(format!("--trace-require-module={v}"));
            }
        }
        if let Some(v) = &self.dns_result_order {
            if self.dns_result_order_spaced {
                out.push("--dns-result-order".into());
                out.push(v.clone());
            } else {
                out.push(format!("--dns-result-order={v}"));
            }
        }
        if let Some(v) = &self.max_old_space_mb {
            if self.max_old_space_mb_spaced {
                out.push("--max-old-space-size".into());
                out.push(v.clone());
            } else {
                out.push(format!("--max-old-space-size={v}"));
            }
        }
        if self.insecure_http_parser {
            out.push("--insecure-http-parser".into());
        }
        for (set, flag) in [
            (self.tls_min_v1_0, "--tls-min-v1.0"),
            (self.tls_min_v1_1, "--tls-min-v1.1"),
            (self.tls_min_v1_2, "--tls-min-v1.2"),
            (self.tls_min_v1_3, "--tls-min-v1.3"),
            (self.tls_max_v1_2, "--tls-max-v1.2"),
            (self.tls_max_v1_3, "--tls-max-v1.3"),
        ] {
            if set {
                out.push(flag.into());
            }
        }
        // --process-timeout (and --[no-]report-on-process-timeout) as argv
        // gave them, in order, a spaced value as two tokens -- node reflects
        // every occurrence. argv's only: node refuses the options in
        // NODE_OPTIONS, so the environment half never carries any.
        out.extend(self.process_timeout_argv.iter().cloned());
        out
    }
}

/// The `[code, message]` pair `apply_env_files` gets back from a failed
/// `process.loadEnvFile`. Anything that is not that pair is kept whole as the
/// message, with no code.
fn env_file_failure(raw: &str) -> (String, String) {
    match serde_json::from_str::<(String, String)>(raw) {
        Ok(pair) => pair,
        Err(_) => (String::new(), raw.to_string()),
    }
}

/// What to say of an `--env-file` that did not load: node's `not found` for a
/// file that is not there, and the error's own message for every other
/// failure.
fn env_file_failure_reason(code: &str, message: &str) -> String {
    if code == "ENOENT" {
        "not found".to_string()
    } else if message.is_empty() {
        "could not be loaded".to_string()
    } else {
        message.to_string()
    }
}

/// Remove the eval source file (and its temp dir, when the CWD was not
/// writable). Best-effort: a `process.exit()` inside the eval terminates the
/// process before this runs, so the CWD file name carries the pid and a
/// stale-file sweep is not attempted.
fn cleanup_eval_artifacts(tmp_dir: Option<&Path>, tmp_file: &Path) {
    match tmp_dir {
        Some(dir) => {
            let _ = std::fs::remove_dir_all(dir);
        }
        None => {
            let _ = std::fs::remove_file(tmp_file);
        }
    }
}

/// `oam -e <code>` / `oam -p <code>`: evaluate a string as a CJS program,
/// Node-shaped. The source runs from a file named `[eval]` inside the CWD
/// so require() resolves relative paths and node_modules from the CWD the
/// way node's eval does; -p prints the completion value via console.log.
/// process.argv = [exe, ...extra] (node omits a script-path slot for eval).
/// Falls back to a temp dir when the CWD is not writable (read-only mount,
/// sandbox) -- require() resolution then roots at that temp dir.
fn run_eval(
    source: &str,
    print: bool,
    extra_args: &[String],
    flags: &NodeFlags,
    json: bool,
) -> ExitCode {
    // Node's eval module resolves from CWD; oam executes a real file, so
    // place it in the CWD (unique name, cleaned up below).
    // Node reads --input-type to decide how to parse --eval source; oam runs
    // it from a real file, so the extension carries the same decision.
    let ext = match flags.input_type.as_deref() {
        None | Some("commonjs") => "cjs",
        Some("module") => "mjs",
        Some(other) => {
            eprintln!("oam: --input-type must be \"commonjs\" or \"module\", got \"{other}\"");
            return ExitCode::from(9);
        }
    };
    let cwd_candidate = std::env::current_dir()
        .ok()
        .map(|d| d.join(format!(".oam-eval-{}.{ext}", std::process::id())));
    let (tmp_dir, tmp_file) = match cwd_candidate {
        // Scratch, the owner's alone whatever mask this started under: a
        // parent may have set one that takes the owner's own bits off, and
        // the source written here is read back by this process.
        Some(p) if own_files::write(&p, "", Audience::Scratch).is_ok() => (None, p),
        _ => {
            // A directory this call creates, never one found already there:
            // the source written into it is read back and run, so it has to
            // be this process's own, with nothing in it but what is written
            // below.
            let dir = match own_files::create_scratch_dir(&std::env::temp_dir(), "oam-eval-") {
                Ok(dir) => dir,
                Err(e) => {
                    eprintln!("oam: could not create a directory for the eval source: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let file = dir.join(format!("__oam_eval.{ext}"));
            (Some(dir), file)
        }
    };
    // The cleanup below only runs if the script RETURNS. `oam -e
    // "process.exit(0)"` never does -- V8 exits from inside the op -- so the
    // artifact was left in the user's working directory. Register it so the
    // hard-exit path removes it too.
    oam_engine::register_exit_cleanup(tmp_dir.clone().unwrap_or_else(|| tmp_file.clone()));
    // Queued loader warnings must survive a `process.exit()` inside the eval
    // the same way the temp file must be removed by one.
    drain_loader_warnings_on_hard_exit(json);
    // -p evaluates through a DIRECT eval, which yields the completion value
    // of a statement list the way node's script evaluation does
    // (`-p "a(); b"` prints b) AND inherits the enclosing module scope. It
    // used to be an indirect `(0, eval)`, whose scope is the GLOBAL one --
    // so `oam -pe "require('assert')"` died with "require is not defined"
    // while the identical `-e` worked, because require is a parameter of
    // the CJS module wrapper, not a global.
    //
    // The user source stays the FIRST thing in the file so a leading
    // 'use strict' keeps its directive-prologue position and line numbers
    // are not shifted; the builtin-globals prelude runs separately, before
    // this file (see EVAL_PRELUDE at the call site).
    let body = if print {
        format!(
            "console.log(eval({}));\n",
            serde_json::to_string(source).expect("encode eval source")
        )
    } else {
        source.to_string()
    };
    own_files::write(&tmp_file, body, Audience::Scratch).expect("write eval source to temp");

    let mut rt = oam_engine::JsRuntime::new_with_permissions(flags.permissions());
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "oam".to_string());
    let mut argv = vec![exe];
    argv.extend(extra_args.iter().cloned());
    rt.set_process_argv(argv);
    // Node's eval context exposes builtin modules as lazy globals
    // (addBuiltinLibsToObject): `oam -e "url.parse(...)"` works bare, and
    // assignment overrides the getter. Sub-path builtins (timers/promises),
    // '_'-prefixed legacy aliases, and existing globals are skipped. Runs
    // as its own script so the user source keeps prologue position.
    // Sourced from the builtin registry, NOT require(): this runs as a bare
    // script (no CJS scope), and it must run before the user source so the
    // globals exist without displacing the source's directive prologue.
    const EVAL_PRELUDE: &str = "(function () {\n  var reg = globalThis.__oamNode;\n  if (!reg || !reg.factories || typeof reg.get !== 'function') return;\n  var names = Object.keys(reg.factories);\n  for (var i = 0; i < names.length; i++) (function (n) {\n    if (n.indexOf('/') !== -1 || n.charAt(0) === '_' || n === 'module' || n in globalThis) return;\n    Object.defineProperty(globalThis, n, {\n      configurable: true, enumerable: false,\n      get: function () {\n        var v = reg.get(n);\n        Object.defineProperty(globalThis, n, { configurable: true, enumerable: false, writable: true, value: v });\n        return v;\n      },\n      set: function (v) {\n        Object.defineProperty(globalThis, n, { configurable: true, enumerable: false, writable: true, value: v });\n      },\n    });\n  })(names[i]);\n})();\n";
    let _ = rt.execute_script("<eval-prelude>", EVAL_PRELUDE);
    // execArgv carries argv's node flags in argv order, the eval flag and its
    // source token included, as node reflects them (`node --no-warnings -e
    // code` -> ["--no-warnings","-e","code"]).
    flags.install(&mut rt);
    if flags.apply_env_files(&mut rt).is_err() {
        return ExitCode::from(9);
    }
    flags.install_exec_argv(&mut rt);
    // node's process._eval (addReadOnlyProcessAlias in pre_execution): the eval
    // source, non-writable but configurable, defined only when non-empty (a
    // worker reading its own execArgv sets the same value). child_process.fork()
    // reads it to strip the inherited eval pair from the child's execArgv, so a
    // fork from an eval parent runs the child script instead of the eval again.
    if !source.is_empty() {
        let value = serde_json::to_string(source).unwrap_or_else(|_| "\"\"".into());
        let _ = rt.execute_script(
            "<eval>",
            &format!(
                "Object.defineProperty(globalThis.process, '_eval', {{ value: {value}, writable: false, enumerable: true, configurable: true }});"
            ),
        );
    }

    // --input-type=module makes the eval source an ES module.
    let result = if ext == "mjs" {
        rt.execute_module(&tmp_file, &CliHost)
    } else {
        // No main module for eval source, as in node: require.main stays
        // undefined, so the temp file never reads as the program's entry.
        rt.execute_cjs_eval(&tmp_file, &CliHost)
    };
    cleanup_eval_artifacts(tmp_dir.as_deref(), &tmp_file);
    report_loader_warnings(json);
    // Same exit shape as run_file (settle_run); the report is printed after
    // the 'exit' listeners ran, as run_file's caller does (#399 item 10).
    match settle_run(&mut rt, result) {
        Ok(code) => ExitCode::from(code),
        Err((diagnostics, code)) => {
            for d in &diagnostics {
                render(d, json);
            }
            ExitCode::from(code)
        }
    }
}

/// Execute embedded JS source as a CJS script (the typical output of
/// esbuild/rollup --format=cjs). Supports `--inspect` / `--inspect-brk`
/// flags for debugging the compiled binary.
fn run_embedded(source: &str, bytecode: Option<Vec<u8>>, args: Vec<String>) -> ExitCode {
    // Parse --inspect / --inspect-brk from raw args (we bypass clap for
    // embedded binaries so the user's positional args pass through).
    let mut inspect: Option<(std::net::SocketAddr, bool)> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut iter = args.iter().skip(1); // skip argv[0]
    #[allow(clippy::while_let_on_iterator)] // need iter.cloned() inside the loop body
    while let Some(arg) = iter.next() {
        if arg == "--inspect-brk" || arg.starts_with("--inspect-brk=") {
            let value = if let Some(v) = arg.strip_prefix("--inspect-brk=") {
                v.to_string()
            } else {
                "127.0.0.1:9229".to_string()
            };
            match resolve_inspect(None, Some(&value)) {
                Ok(v) => inspect = v,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            }
        } else if arg == "--inspect" || arg.starts_with("--inspect=") {
            let value = if let Some(v) = arg.strip_prefix("--inspect=") {
                v.to_string()
            } else {
                "127.0.0.1:9229".to_string()
            };
            match resolve_inspect(Some(&value), None) {
                Ok(v) => inspect = v,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            }
        } else if arg == "--" {
            script_args.extend(iter.cloned());
            break;
        } else {
            script_args.push(arg.clone());
        }
    }

    // ALL-GRANTED, deliberately -- audited as an exemption in
    // `runtime_construction_audit` below, not an oversight.
    //
    // Two reasons a CLI permission flag cannot be honoured here. `main` calls
    // this at the top, BEFORE the node-flag pre-parse runs, so `NODE_FLAGS` is
    // never populated on this path. And the loop above deliberately forwards
    // every unrecognised argument to the embedded script -- that pass-through
    // is the contract for a self-contained binary, so lifting `--permission`
    // out of argv would silently steal an argument from an app that defines its
    // own.
    //
    // The gap this leaves is real: an embedded binary always runs unsandboxed
    // and its user has no flag to change that. The right fix is to bake the
    // grant set into the binary at build time, where the app author declares it
    // and the user cannot weaken it -- an `oam build` feature, not an argv
    // parse. Until that exists, do not describe embedded binaries as
    // sandboxable.
    drain_loader_warnings_on_hard_exit(false);
    let mut rt = oam_engine::JsRuntime::new();
    // Seed embedded bytecode (v2 binaries) now that V8 is initialized, so the
    // CJS loader consumes it without needing a writable cache dir. Keyed by the
    // embedded source -- the same string the loader keys on after writing it to
    // the temp file below.
    if let Some(blob) = bytecode {
        oam_engine::seed_cjs_bytecode(source, blob);
    }
    // The app's argv is its own, so the one node option a compiled binary
    // honours, --trace-uncaught, comes from NODE_OPTIONS -- the form a
    // primitive's fatal report has a user reach for (its hint names the
    // flag). Nothing else in NODE_OPTIONS is applied here.
    let mut env_flags = NodeFlags::default();
    apply_node_options_env(&mut env_flags);
    if env_flags.trace_uncaught {
        let _ = rt.execute_script(
            "<flags>",
            &define_flag_global("__oamTraceUncaught", "true".into()),
        );
        rt.sync_trace_uncaught();
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "oam-compiled".to_string());

    if let Some((addr, brk)) = inspect {
        match rt.attach_inspector(addr, brk) {
            Ok(url) => {
                eprintln!("Debugger listening on {url}");
                eprintln!("For help, see: https://oamjs.org/docs/inspector");
            }
            Err(e) => {
                eprintln!("could not start inspector: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    // Write the embedded source to a temp file so the CJS loader has a
    // real path for __filename / __dirname / require() resolution.
    // A directory this call creates, never one found already there: the
    // source written into it is what runs.
    let tmp_dir = own_files::create_scratch_dir(&std::env::temp_dir(), "oam-embed-")
        .expect("create temp dir for embedded source");
    // The removal below only runs if the program RETURNS. One that calls
    // process.exit() leaves from inside the op, so every such run left its
    // whole source behind in temp; the hard-exit path removes it too.
    oam_engine::register_exit_cleanup(tmp_dir.clone());
    let tmp_file = tmp_dir.join("__oam_embedded.js");
    own_files::write(&tmp_file, source, Audience::Scratch).expect("write embedded source to temp");

    // Node convention: argv[0]=binary, argv[1]=script path. argv[1] is the
    // temp file spelled the way the loader spells __filename (module_key:
    // canonical, 8.3 short names and symlinks resolved), so the usual
    // main-module check -- `process.argv[1] === __filename`, or
    // import.meta.url against pathToFileURL(argv[1]) -- holds even on a
    // short-name TEMP (`C:\Users\RUNNER~1\...`) or a symlinked /tmp, where
    // the raw temp_dir() spelling and the canonical one differ.
    let script = oam_engine::module_key(&tmp_file).unwrap_or_else(|_| tmp_file.clone());
    let mut argv = vec![exe, script.to_string_lossy().into_owned()];
    argv.extend(script_args);
    rt.set_process_argv(argv);

    let result = rt.execute_cjs(&tmp_file, &CliHost);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    report_loader_warnings(false);
    // Same exit shape as run_file (settle_run); the report is printed after
    // the 'exit' listeners ran, as run_file's caller does (#399 item 10).
    match settle_run(&mut rt, result) {
        Ok(code) => ExitCode::from(code),
        Err((diagnostics, code)) => {
            for d in &diagnostics {
                render(d, false);
            }
            ExitCode::from(code)
        }
    }
}

/// One-line remedy appended to every "this entry cannot be embedded" error.
const COMPILE_ENTRY_HINT: &str = "oam compile embeds a pre-bundled CommonJS file as-is and does \
                                  not transpile or bundle; bundle to CJS first (e.g. esbuild \
                                  --bundle --format=cjs --platform=node) and compile the output.";

/// Whether `carrier` is the running binary, however it is spelled (a relative
/// `./oam`, a symlink, an 8.3 short name). Canonicalize both sides; if either
/// side cannot be resolved, answer false -- the conservative outcome is a
/// JS-only payload, which never yields a binary that rejects its own bytecode.
fn carrier_is_running_binary(carrier: &Path) -> bool {
    let Ok(me) = std::env::current_exe().and_then(std::fs::canonicalize) else {
        return false;
    };
    std::fs::canonicalize(carrier).is_ok_and(|c| c == me)
}

/// `oam compile <entry> --output <path>`: read the JS source, produce its V8
/// bytecode, copy the carrier binary, and append the payload with a magic
/// trailer.
fn compile_command(entry: &Path, output: &Path, carrier: Option<&Path>) -> ExitCode {
    // 0. Refuse an entry that is not plain JavaScript. The embedded program
    //    runs through the CJS loader as-is (no transpile, no bundling), so a
    //    .ts/.tsx/.jsx entry would read fine here and die with a SyntaxError
    //    on the binary's first run -- possibly on a machine the author never
    //    runs it on (--carrier).
    if oam_loader::classify(entry) != SourceKind::JavaScript {
        eprintln!(
            "oam compile: {} is not plain JavaScript. {COMPILE_ENTRY_HINT}",
            entry.display()
        );
        return ExitCode::FAILURE;
    }

    // 1. Read the entry JS file.
    let source = match std::fs::read(entry) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("oam compile: could not read {}: {e}", entry.display());
            return ExitCode::FAILURE;
        }
    };

    // Validate it's UTF-8 (JS source must be).
    if std::str::from_utf8(&source).is_err() {
        eprintln!(
            "oam compile: {} is not valid UTF-8 (expected a JS source file)",
            entry.display()
        );
        return ExitCode::FAILURE;
    }

    // 2. Resolve the carrier binary. Defaults to the running oam; `--carrier`
    //    points at a different one so a release binary for another OS/arch
    //    can be used, which is what makes cross-compiling possible. The JS
    //    half of the payload appended below is platform-independent -- only
    //    the carrier decides the output's platform. The bytecode half is NOT:
    //    it is bound to the V8 build that produced it, i.e. to this binary
    //    (step 3 embeds it only when the carrier is this binary).
    let exe = match carrier {
        Some(p) => {
            if !p.is_file() {
                eprintln!("oam compile: carrier {} is not a file", p.display());
                return ExitCode::FAILURE;
            }
            // Refuse a carrier that already carries a payload. Compiling onto
            // a previous compile output would nest payloads, and the loader
            // reads the LAST magic footer -- so it would silently run the
            // older embedded program instead of this one.
            //
            // Read only the trailing 8 bytes. A carrier is a whole oam binary
            // (~64 MB); slurping it to inspect a footer would allocate the
            // entire file for an 8-byte check. Mirrors extract_embedded above.
            match file_ends_with_compile_magic(p) {
                Ok(true) => {
                    eprintln!(
                        "oam compile: carrier {} is already a compiled output (it ends with the \
                         payload magic). Pass a plain oam binary.",
                        p.display()
                    );
                    return ExitCode::FAILURE;
                }
                Ok(false) => {}
                Err(e) => {
                    eprintln!("oam compile: could not read carrier {}: {e}", p.display());
                    return ExitCode::FAILURE;
                }
            }
            p.to_path_buf()
        }
        None => match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("oam compile: could not locate own executable: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    // Same file spelled two ways (`--carrier ./oam` from the install dir) is
    // still self. Anything else -- another version, another platform -- gets
    // a JS-only payload: V8 checks version, flag hash and read-only snapshot
    // on consume, so a blob from this V8 would be rejected on every run of
    // the output and cost a recompile plus a cache write each time.
    let carrier_is_self = carrier.is_none_or(carrier_is_running_binary);

    // 3. Produce V8 bytecode for the entry so the compiled binary's first run
    //    skips parse+compile (v2). Before the carrier copy, so a bad entry
    //    fails here without leaving a half-written output. Three outcomes: a
    //    blob (v2); V8 declining to produce a cache (JS-only v1 -- the lazy
    //    runtime cache still kicks in there); or a source that does not
    //    compile as CommonJS at all (a SyntaxError, an ESM import/export,
    //    TypeScript syntax) -- a hard failure carrying V8's message, since the
    //    binary would only die with that same error on its first run.
    let source_str = std::str::from_utf8(&source).expect("UTF-8 validated above");
    // The compile-check runs UNCONDITIONALLY: syntax validity is
    // carrier-independent, and a broken entry behind --carrier used to exit 0
    // and hand the author a binary that dies with that same SyntaxError on
    // its first run -- possibly on a machine the author never touches. Only
    // the BLOB is carrier-bound (V8 bytecode is tied to the producing build),
    // so a foreign carrier discards it and gets the JS-only (v1) payload.
    let blob = match oam_engine::JsRuntime::precompile_cjs_source(
        &entry.display().to_string(),
        source_str,
    ) {
        Ok(blob) => blob,
        Err(message) => {
            eprintln!("oam compile: {message}");
            eprintln!("oam compile: the entry must compile as CommonJS. {COMPILE_ENTRY_HINT}");
            return ExitCode::FAILURE;
        }
    };
    let bytecode = if carrier_is_self {
        blob
    } else {
        eprintln!(
            "oam compile: --carrier is not the running binary; embedding JS only (V8 bytecode \
             is bound to the compiling binary, so the output builds its own cache on first run)"
        );
        None
    };

    // 4. Copy the carrier to the output path.
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        eprintln!(
            "oam compile: could not create output directory {}: {e}",
            parent.display()
        );
        return ExitCode::FAILURE;
    }
    if let Err(e) = std::fs::copy(&exe, output) {
        eprintln!(
            "oam compile: could not copy binary to {}: {e}",
            output.display()
        );
        return ExitCode::FAILURE;
    }

    // 5. Append. v2: [JS][bytecode][u64 LE js len][u64 LE bc len][magic
    //    "OAMEXC2\0"]; v1: [JS][u64 LE js len][magic "OAMEXEC\0"].
    let mut out_file = match std::fs::OpenOptions::new().append(true).open(output) {
        Ok(f) => f,
        Err(e) => {
            eprintln!(
                "oam compile: could not open {} for append: {e}",
                output.display()
            );
            return ExitCode::FAILURE;
        }
    };
    use std::io::Write;

    let js_len = source.len() as u64;
    let write_result = match &bytecode {
        Some(bc) => out_file
            .write_all(&source)
            .and_then(|()| out_file.write_all(bc))
            .and_then(|()| out_file.write_all(&js_len.to_le_bytes()))
            .and_then(|()| out_file.write_all(&(bc.len() as u64).to_le_bytes()))
            .and_then(|()| out_file.write_all(COMPILE_MAGIC_V2)),
        None => out_file
            .write_all(&source)
            .and_then(|()| out_file.write_all(&js_len.to_le_bytes()))
            .and_then(|()| out_file.write_all(COMPILE_MAGIC)),
    };
    if let Err(e) = write_result {
        eprintln!("oam compile: write failed: {e}");
        let _ = std::fs::remove_file(output);
        return ExitCode::FAILURE;
    }

    let out_abs = std::path::absolute(output).unwrap_or_else(|_| output.to_path_buf());
    match &bytecode {
        Some(bc) => eprintln!(
            "oam compile: {} ({} bytes JS + {} bytes bytecode) -> {}",
            entry.display(),
            source.len(),
            bc.len(),
            out_abs.display()
        ),
        None => eprintln!(
            "oam compile: {} ({} bytes JS, no bytecode embedded) -> {}",
            entry.display(),
            source.len(),
            out_abs.display()
        ),
    }
    // The output embeds the whole oam runtime -- V8 (BSD-3), ICU (Unicode),
    // the Node streams port (MIT) and ~380 Rust crates. Whoever ships that
    // binary inherits their notice obligations, and would have no way to know
    // it from a success line that only reports byte counts.
    eprintln!(
        "oam compile: the output embeds oam's runtime (V8, ICU and others); if you \
         redistribute it, ship the notices from LICENSE, NOTICE and \
         THIRD_PARTY_LICENSES.md with it"
    );
    ExitCode::SUCCESS
}

/// `oam cache info|clean`: inspect or delete the V8 bytecode cache; `clean`
/// also deletes the transpile cache beside it. Both are pure optimizations,
/// so `clean` is safe at any time -- the next run
/// recompiles and repopulates them. `info` reports the directory this process
/// would use (`NODE_COMPILE_CACHE`'s per-build subdirectory wins, then
/// `OAM_CACHE_DIR`, then the platform cache dir), the number
/// of blobs and their total size; `--json` emits the same as one object.
fn cache_command(action: &CacheAction, json: bool) -> ExitCode {
    match action {
        CacheAction::Info => {
            let stats = oam_engine::code_cache_stats();
            // The tarball cache (`<cache dir>/tarballs`) is the other
            // install-time cache: the downloaded package tarballs, keyed by
            // integrity. Reported beside the bytecode one so `oam cache info`
            // answers "how much is oam keeping on disk" in one place.
            let tarballs = oam_loader::tarball_cache::stats();
            // The ETag packument cache (`<cache dir>/packuments`) beside it:
            // cached packuments revalidated with `If-None-Match`.
            let packuments_dir = packument_cache_dir();
            let packuments = packuments_dir
                .as_deref()
                .and_then(oam_pkg::packument_cache::stats);
            if json {
                let mut out = serde_json::json!({
                    "path": stats.path.to_string_lossy(),
                    "entries": stats.entries,
                    "bytes": stats.bytes,
                });
                if let Some((entries, bytes)) = tarballs {
                    out["tarballs"] = serde_json::json!({
                        "path": oam_loader::tarball_cache::dir()
                            .map(|d| d.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        "entries": entries,
                        "bytes": bytes,
                    });
                }
                if let Some((entries, bytes)) = packuments {
                    out["packuments"] = serde_json::json!({
                        "path": packuments_dir
                            .as_ref()
                            .map(|d| d.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        "entries": entries,
                        "bytes": bytes,
                    });
                }
                println!("{out}");
            } else {
                println!("path:    {}", stats.path.display());
                println!("entries: {}", stats.entries);
                println!("bytes:   {}", stats.bytes);
                if let Some((entries, bytes)) = tarballs {
                    println!(
                        "tarballs: {} entries, {} bytes ({})",
                        entries,
                        bytes,
                        oam_loader::tarball_cache::dir()
                            .map(|d| d.display().to_string())
                            .unwrap_or_default()
                    );
                }
                if let Some((entries, bytes)) = packuments {
                    println!(
                        "packuments: {} entries, {} bytes ({})",
                        entries,
                        bytes,
                        packuments_dir
                            .as_ref()
                            .map(|d| d.display().to_string())
                            .unwrap_or_default()
                    );
                }
            }
            ExitCode::SUCCESS
        }
        CacheAction::Clean => {
            let path = oam_engine::code_cache_dir();
            if let Err(e) = oam_engine::code_cache_clean() {
                eprintln!("oam cache: could not remove {}: {e}", path.display());
                return ExitCode::FAILURE;
            }
            // The transpile cache (`<cache dir>/transpile`) sits beside the
            // bytecode one and is as disposable: clean covers both, or
            // nothing but its own age sweep would ever empty it. `None`
            // when this environment has no transpile cache directory.
            let transpile = match oam_loader::transpile_cache::clean() {
                Ok(removed) => removed,
                Err(e) => {
                    let dir = oam_loader::transpile_cache::dir().unwrap_or_default();
                    eprintln!("oam cache: could not remove {}: {e}", dir.display());
                    return ExitCode::FAILURE;
                }
            };
            // And the tarball cache, for the same reason: a cached tarball is
            // a pure accelerator, so removing it only costs a future download
            // (the integrity re-check on read makes that safe at any time).
            let tarballs = match oam_loader::tarball_cache::clean() {
                Ok(removed) => removed,
                Err(e) => {
                    let dir = oam_loader::tarball_cache::dir().unwrap_or_default();
                    eprintln!("oam cache: could not remove {}: {e}", dir.display());
                    return ExitCode::FAILURE;
                }
            };
            // And the packument cache: a cached packument is only ever served
            // after a `304` revalidation, so removing it just costs a body
            // download on the next run.
            let packuments = match packument_cache_dir() {
                Some(dir) => match oam_pkg::packument_cache::clean(&dir) {
                    Ok(removed) => removed,
                    Err(e) => {
                        eprintln!("oam cache: could not remove {}: {e}", dir.display());
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            if json {
                let mut removed = serde_json::json!({ "removed": path.to_string_lossy() });
                if let Some(dir) = &transpile {
                    removed["removed_transpile"] = serde_json::json!(dir.to_string_lossy());
                }
                if let Some(dir) = &tarballs {
                    removed["removed_tarballs"] = serde_json::json!(dir.to_string_lossy());
                }
                if let Some(dir) = &packuments {
                    removed["removed_packuments"] = serde_json::json!(dir.to_string_lossy());
                }
                println!("{removed}");
            } else {
                eprintln!("oam cache: removed {}", path.display());
                if let Some(dir) = &transpile {
                    eprintln!("oam cache: removed {}", dir.display());
                }
                if let Some(dir) = &tarballs {
                    eprintln!("oam cache: removed {}", dir.display());
                }
                if let Some(dir) = &packuments {
                    eprintln!("oam cache: removed {}", dir.display());
                }
            }
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_inspect;

    #[test]
    fn inspect_bare_port_binds_127_0_0_1() {
        let (addr, brk) = resolve_inspect(Some("9229"), None).unwrap().unwrap();
        assert_eq!(addr.to_string(), "127.0.0.1:9229");
        assert!(!brk);
    }

    #[test]
    fn inspect_host_port_pair_is_honored() {
        let (addr, brk) = resolve_inspect(Some("0.0.0.0:7000"), None)
            .unwrap()
            .unwrap();
        assert_eq!(addr.to_string(), "0.0.0.0:7000");
        assert!(!brk);
    }

    #[test]
    fn inspect_brk_wins_over_inspect() {
        let (_, brk) = resolve_inspect(Some("9229"), Some("9230"))
            .unwrap()
            .unwrap();
        assert!(brk);
    }

    #[test]
    fn inspect_ipv6_bracketed_host_port_parses() {
        // [::1]:9229 must NOT trip the bare-port heuristic. The whole string
        // is a valid SocketAddr literal; pass-through must succeed.
        let (addr, _) = resolve_inspect(Some("[::1]:9229"), None).unwrap().unwrap();
        assert_eq!(addr.to_string(), "[::1]:9229");
    }

    #[test]
    fn inspect_bare_ipv6_host_fails_with_with_host_in_message() {
        // A bare IPv6 address (no port) is a user error. The error message
        // must surface what was actually parsed -- previously the message
        // echoed the raw input, hiding that ':' triggered the host branch.
        let err = resolve_inspect(Some("::1"), None).unwrap_err();
        assert!(err.contains("::1"), "err: {err}");
        assert!(err.contains("[host:]port"), "err: {err}");
    }

    #[test]
    fn inspect_neither_flag_returns_none() {
        assert!(resolve_inspect(None, None).unwrap().is_none());
    }

    fn serve_env_with(
        port: Option<&str>,
        host: Option<&str>,
        env: &[(&str, &str)],
    ) -> Vec<(&'static str, String)> {
        super::serve_env_settings(port, host, |name| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| std::ffi::OsString::from(v))
        })
    }

    fn setting<'a>(settings: &'a [(&'static str, String)], name: &str) -> Option<&'a str> {
        settings
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn serve_flags_win_over_inherited_env() {
        let s = serve_env_with(
            Some("8080"),
            Some("::1"),
            &[("PORT", "9000"), ("HOST", "127.0.0.1")],
        );
        assert_eq!(setting(&s, "PORT"), Some("8080"));
        assert_eq!(setting(&s, "HOST"), Some("::1"));
    }

    #[test]
    fn serve_defaults_when_env_absent_or_empty() {
        for env in [&[][..], &[("PORT", ""), ("HOST", "")][..]] {
            let s = serve_env_with(None, None, env);
            assert_eq!(setting(&s, "PORT"), Some("3000"));
            assert_eq!(setting(&s, "HOST"), Some("0.0.0.0"));
        }
    }

    #[test]
    fn serve_keeps_inherited_bind_address_host() {
        for host in [
            "127.0.0.1",
            "::1",
            "0.0.0.0",
            "localhost",
            "LocalHost",
            "fe80::1%eth0",
        ] {
            let s = serve_env_with(None, None, &[("PORT", "9000"), ("HOST", host)]);
            // Kept means left untouched in the environment, so not set.
            assert_eq!(setting(&s, "HOST"), None, "host {host}");
            assert_eq!(setting(&s, "PORT"), None);
        }
    }

    #[test]
    fn serve_ignores_inherited_hostname_host() {
        // csh/tcsh export HOST as the machine's hostname; that is not a bind
        // address and must not move the bind off 0.0.0.0.
        for host in [
            "build-box",
            "build-box.example.test",
            "[::1]",
            " 127.0.0.1",
            "127.0.0.1%eth0",
            "fe80::1%",
        ] {
            let s = serve_env_with(None, None, &[("HOST", host)]);
            assert_eq!(setting(&s, "HOST"), Some("0.0.0.0"), "host {host:?}");
        }
    }

    #[test]
    fn compile_magic_is_8_bytes() {
        assert_eq!(super::COMPILE_MAGIC.len(), 8);
        assert_eq!(super::COMPILE_MAGIC, b"OAMEXEC\0");
        assert_eq!(super::COMPILE_MAGIC_V2.len(), 8);
        assert_eq!(super::COMPILE_MAGIC_V2, b"OAMEXC2\0");
    }

    // --- `--carrier` guard ------------------------------------------------

    #[test]
    fn ends_with_compile_magic_detects_both_trailer_versions() {
        let mut v1 = b"a plain binary".to_vec();
        v1.extend_from_slice(super::COMPILE_MAGIC);
        assert!(super::ends_with_compile_magic(&v1));

        let mut v2 = b"a plain binary".to_vec();
        v2.extend_from_slice(super::COMPILE_MAGIC_V2);
        assert!(super::ends_with_compile_magic(&v2));
    }

    #[test]
    fn file_magic_check_reads_only_the_tail() {
        let dir = std::env::temp_dir().join(format!("oam-carrier-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let plain = dir.join("plain.bin");
        std::fs::write(&plain, vec![0u8; 4096]).unwrap();
        assert!(!super::file_ends_with_compile_magic(&plain).unwrap());

        let compiled = dir.join("compiled.bin");
        let mut bytes = vec![0u8; 4096];
        bytes.extend_from_slice(super::COMPILE_MAGIC_V2);
        std::fs::write(&compiled, bytes).unwrap();
        assert!(super::file_ends_with_compile_magic(&compiled).unwrap());

        // Shorter than the magic must not error or panic on the seek.
        let tiny = dir.join("tiny.bin");
        std::fs::write(&tiny, b"abc").unwrap();
        assert!(!super::file_ends_with_compile_magic(&tiny).unwrap());

        // A missing carrier surfaces as Err, not a false negative.
        assert!(super::file_ends_with_compile_magic(&dir.join("nope.bin")).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    // --- `lift_node_flags_after_subcommand` (issue #471) -------------------

    fn lift(args: &[&str]) -> Vec<String> {
        let mut argv = vec!["oam".to_string()];
        argv.extend(args.iter().map(|s| s.to_string()));
        super::lift_node_flags_after_subcommand(argv)
    }

    fn joined(args: &[&str]) -> String {
        lift(args).join(" ")
    }

    #[test]
    fn lift_treats_oams_own_json_global_as_transparent() {
        // --json is clap's global, accepted anywhere; it must not end the
        // option block the lift scans, wherever the user put it.
        assert_eq!(
            joined(&["--json", "run", "--throw-deprecation", "app.ts"]),
            "oam --json --throw-deprecation run app.ts"
        );
        // Given after the subcommand it is skipped (not lifted), so the
        // subcommand keeps its position and the lifted flag lands before it.
        assert_eq!(
            joined(&["run", "--json", "--throw-deprecation", "app.ts"]),
            "oam --throw-deprecation run --json app.ts"
        );
        // It is not lifted itself: when it sat inside the option block it
        // keeps its place between the lifted flags and the file (a position
        // clap still accepts for a global; the e2e pins that it reaches the
        // same run).
        assert_eq!(
            joined(&["run", "--throw-deprecation", "--json", "app.ts"]),
            "oam --throw-deprecation run --json app.ts"
        );
    }

    #[test]
    fn lift_moves_a_boolean_flag_from_after_run_to_the_front() {
        assert_eq!(
            joined(&["run", "--throw-deprecation", "app.ts"]),
            "oam --throw-deprecation run app.ts"
        );
    }

    #[test]
    fn lift_takes_a_spaced_value_with_its_flag() {
        assert_eq!(
            joined(&["run", "--dns-result-order", "ipv6first", "app.ts"]),
            "oam --dns-result-order ipv6first run app.ts"
        );
        assert_eq!(
            joined(&["run", "--env-file", ".env", "app.ts"]),
            "oam --env-file .env run app.ts"
        );
    }

    #[test]
    fn lift_keeps_lifted_flags_in_order_and_lands_them_before_the_subcommand() {
        assert_eq!(
            joined(&[
                "run",
                "--no-warnings",
                "--throw-deprecation",
                "app.ts",
                "--",
                "x"
            ]),
            "oam --no-warnings --throw-deprecation run app.ts -- x"
        );
    }

    #[test]
    fn lift_stops_at_the_file_and_never_touches_script_args() {
        // A flag after the FILE is a script arg (with `--`) or clap's
        // business; the lift must not grab it.
        assert_eq!(
            joined(&["run", "app.ts", "--", "--throw-deprecation"]),
            "oam run app.ts -- --throw-deprecation"
        );
        // No `--`: the file positional ends the option block either way.
        assert_eq!(
            joined(&["run", "app.ts", "--no-warnings"]),
            "oam run app.ts --no-warnings"
        );
    }

    #[test]
    fn lift_stops_at_the_script_args_separator() {
        assert_eq!(
            joined(&["run", "--", "--throw-deprecation", "app.ts"]),
            "oam run -- --throw-deprecation app.ts"
        );
    }

    #[test]
    fn lift_leaves_an_unknown_flag_in_run_position_alone() {
        // clap answers it, in place, as before; nothing lifts from beyond it.
        assert_eq!(
            joined(&["run", "--definitely-not-a-flag", "app.ts"]),
            "oam run --definitely-not-a-flag app.ts"
        );
    }

    #[test]
    fn lift_is_a_no_op_without_a_subcommand_or_without_flags() {
        // Flags only, no subcommand: nothing to lift.
        assert_eq!(joined(&["--throw-deprecation"]), "oam --throw-deprecation");
        // A plain run: unchanged.
        assert_eq!(joined(&["run", "app.ts"]), "oam run app.ts");
        // Empty argv (just the exe): unchanged.
        assert_eq!(lift(&[]), vec!["oam".to_string()]);
    }

    #[test]
    fn lift_respects_flags_already_before_the_subcommand() {
        // Mixed positions: both end up in front, in argv order.
        assert_eq!(
            joined(&["--no-warnings", "run", "--throw-deprecation", "app.ts"]),
            "oam --no-warnings --throw-deprecation run app.ts"
        );
        // A value flag before the subcommand consumes its value: the scan
        // does not mistake the value for the subcommand.
        assert_eq!(
            joined(&["--dns-result-order", "ipv4first", "run", "app.ts"]),
            "oam --dns-result-order ipv4first run app.ts"
        );
    }

    #[test]
    fn lift_does_not_swallow_a_flag_shaped_value() {
        // A spaced flag whose next token is a flag is NOT treated as its
        // value -- and since the P5 fix, a value-flag left without a value
        // does not lift at all: the block ends at it, clap answers the
        // unlifted `--env-file` in place (its unexpected-argument error,
        // exit 2; the pre-parse never sees a token behind the subcommand),
        // and nothing silently eats the flag that follows.
        assert_eq!(
            joined(&["run", "--env-file", "--throw-deprecation", "app.ts"]),
            "oam run --env-file --throw-deprecation app.ts"
        );
    }

    #[test]
    fn lift_takes_title_and_the_fs_lists_spaced() {
        // The pre-parse reads all three spaced, so the lift moves each with
        // its value; `--title` used to lift alone and leave its value to be
        // taken for the file.
        assert_eq!(
            joined(&["run", "--title", "T", "app.ts"]),
            "oam --title T run app.ts"
        );
        assert_eq!(
            joined(&[
                "run",
                "--allow-fs-read",
                "/data",
                "--allow-fs-write",
                "/out",
                "app.ts"
            ]),
            "oam --allow-fs-read /data --allow-fs-write /out run app.ts"
        );
        // A flag-shaped next token is not a value: the block ends there.
        assert_eq!(
            joined(&["run", "--title", "--no-warnings", "app.ts"]),
            "oam run --title --no-warnings app.ts"
        );
    }

    #[test]
    fn node_options_fold_the_process_toggles_node_allows_there() {
        let mut flags = super::NodeFlags::default();
        assert!(super::apply_node_options(
            &mut flags,
            "--zero-fill-buffers --experimental-vm-modules --title=t1 --allow-fs-read /r"
        ));
        assert!(flags.zero_fill_buffers && flags.experimental_vm_modules);
        assert_eq!(flags.title.as_deref(), Some("t1"));
        assert_eq!(flags.allow_fs_read, vec!["/r"]);
        let mut spaced = super::NodeFlags::default();
        assert!(super::apply_node_options(
            &mut spaced,
            "--title t2 --allow-fs-write /w"
        ));
        assert_eq!(spaced.title.as_deref(), Some("t2"));
        assert_eq!(spaced.allow_fs_write, vec!["/w"]);
        for name in [
            "--zero-fill-buffers",
            "--experimental-vm-modules",
            "--title",
        ] {
            assert!(super::is_folded_node_option(name), "{name}");
        }
    }

    #[test]
    fn exit_status_keeps_a_failure_a_failure() {
        assert_eq!(super::exit_status(0), 0);
        assert_eq!(super::exit_status(1), 1);
        assert_eq!(super::exit_status(255), 255);
        // POSIX keeps the low byte, as node's exit there does.
        assert_eq!(super::exit_status(-1), 255);
        assert_eq!(super::exit_status(257), 1);
        if cfg!(unix) {
            assert_eq!(super::exit_status(256), 0);
        } else {
            assert_eq!(super::exit_status(256), 1);
        }
    }

    #[test]
    fn lift_works_for_every_subcommand_not_just_run() {
        // The scan keys on the first bare token, whatever subcommand it is.
        assert_eq!(
            joined(&["serve", "--env-file=.env", "app.ts"]),
            "oam --env-file=.env serve app.ts"
        );
    }

    #[test]
    fn lift_does_not_lift_a_value_flag_left_with_no_value() {
        // A spaced-value flag at the END of the option block has no value
        // to take; lifting it alone made `oam run --env-file` consume `run`
        // as the value in the pre-parse and fall into the REPL (a silent
        // mis-dispatch). It stays where the user put it, and clap refuses
        // it there (exit 2), not the pre-parse's exit 9 that the same flag
        // gets before the subcommand.
        assert_eq!(joined(&["run", "--env-file"]), "oam run --env-file");
        // Same when an unknown flag follows: the block ends there anyway.
        assert_eq!(
            joined(&["run", "--v8-pool-size", "--no-warnings", "app.ts"]),
            "oam run --v8-pool-size --no-warnings app.ts"
        );
    }

    #[test]
    fn lift_lifts_nothing_when_an_unknown_flag_precedes_the_subcommand() {
        // `oam --unknown run --flag x`: the pre-parse breaks at --unknown,
        // so a flag lifted from after `run` would move it in front of the
        // unknown one and the two parsers would disagree. Nothing lifts;
        // clap answers the unknown flag (measured: clap's error names
        // --unknown, and the node flag never gets the misleading tip).
        assert_eq!(
            joined(&["--unknown", "run", "--throw-deprecation", "app.ts"]),
            "oam --unknown run --throw-deprecation app.ts"
        );
    }

    #[test]
    fn lift_carries_repeated_occurrences_individually() {
        // Two occurrences of one flag are two grants: each is pushed to the
        // lifted list as it is met and removed from the tail by position,
        // so a repeated flag arrives twice.
        assert_eq!(
            joined(&["run", "--allow-fs-read=a", "--allow-fs-read=b", "app.ts"]),
            "oam --allow-fs-read=a --allow-fs-read=b run app.ts"
        );
        // Identical tokens too -- nothing collapses them by value -- in both
        // the `=` and the spaced spelling.
        assert_eq!(
            joined(&["run", "--allow-fs-read=a", "--allow-fs-read=a", "app.ts"]),
            "oam --allow-fs-read=a --allow-fs-read=a run app.ts"
        );
        assert_eq!(
            joined(&[
                "run",
                "--disable-warning",
                "W",
                "--disable-warning",
                "W",
                "app.ts"
            ]),
            "oam --disable-warning W --disable-warning W run app.ts"
        );
        // A script arg that repeats a lifted token is past the option block
        // and stays where it is.
        assert_eq!(
            joined(&["run", "--no-warnings", "app.ts", "--no-warnings"]),
            "oam --no-warnings run app.ts --no-warnings"
        );
    }

    #[test]
    fn lift_is_a_no_op_for_the_bare_script_shape() {
        // `oam script.mjs args` (node's execPath shape): everything after
        // the script path belongs to the SCRIPT -- node gives
        // `node x.js --no-warnings` the argv ["--no-warnings"] (measured
        // v22.22.2, and main's bare-script dispatch passes raw args
        // through) -- so the lift must never scan past a bare script, and
        // a node-flag-shaped script arg must stay a script arg.
        assert_eq!(
            joined(&["script.mjs", "--no-warnings", "arg"]),
            "oam script.mjs --no-warnings arg"
        );
        // While a real subcommand keeps lifting around itself.
        assert_eq!(
            joined(&["run", "--no-warnings", "app.ts"]),
            "oam --no-warnings run app.ts"
        );
    }

    #[test]
    fn lift_treats_a_subcommand_shaped_value_as_a_value() {
        // `oam run --env-file test`: `test` is the flag's VALUE here (a
        // file named `test`), not the test-runner subcommand. The lift
        // consumes it with its flag -- the pre-parse then reads --env-file
        // test and the run dies on the missing <FILE>, naming the real
        // mistake instead of silently running the wrong subcommand.
        assert_eq!(
            joined(&["run", "--env-file", "test"]),
            "oam --env-file test run"
        );
    }

    #[test]
    fn space_form_hint_fires_only_on_a_nonexistent_non_flag() {
        // The space form a Deno user would reach for.
        assert!(
            super::space_form_hint("--allow-net", Some(&"127.0.0.1:5432".to_string())).is_some()
        );
        assert!(super::space_form_hint("--allow-env", Some(&"DATABASE_URL".to_string())).is_some());

        // A real script path is the legitimate next token -- must not fire.
        let script = std::env::temp_dir().join(format!("oam-sfh-{}.mjs", std::process::id()));
        std::fs::write(&script, "").unwrap();
        let as_str = script.to_string_lossy().to_string();
        assert!(super::space_form_hint("--allow-net", Some(&as_str)).is_none());
        std::fs::remove_file(&script).ok();

        // Another flag, or nothing at all, is fine.
        assert!(super::space_form_hint("--allow-net", Some(&"--permission".to_string())).is_none());
        assert!(super::space_form_hint("--allow-net", None).is_none());

        // EVERY subcommand is a legitimate token after a bare grant. Asserting
        // the whole list, not a sample, so adding a subcommand without
        // updating this cannot silently start rejecting it.
        for sub in super::SUBCOMMANDS {
            assert!(
                super::space_form_hint("--allow-env", Some(&sub.to_string())).is_none(),
                "`--allow-env {sub}` must dispatch to the subcommand, not be read as a grant list"
            );
        }
    }

    /// SUBCOMMANDS and clap must not drift: the `cache` subcommand shipped
    /// without a list entry, so `oam ... cache` could dispatch a cwd FILE
    /// named `cache` and `oam --allow-env cache info` died with a bogus
    /// space-form hint. Bidirectional: every clap subcommand is listed, and
    /// every listed name (minus clap's auto `help`) is a real subcommand.
    #[test]
    fn subcommands_const_matches_clap_exactly() {
        use clap::CommandFactory;
        let cmd = super::Cli::command();
        let clap_names: Vec<String> = cmd
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        // Every name clap answers on: canonical names plus every alias, visible
        // or hidden. `help` is clap's auto subcommand; it never shows in
        // get_subcommands() but is a real dispatch target, so it is whitelisted
        // exactly as before.
        let mut clap_known: Vec<String> = clap_names.clone();
        for sub in cmd.get_subcommands() {
            clap_known.push(sub.get_name().to_string());
            clap_known.extend(sub.get_all_aliases().map(str::to_string));
        }
        for name in &clap_names {
            assert!(
                super::SUBCOMMANDS.contains(&name.as_str()),
                "clap subcommand '{name}' is missing from SUBCOMMANDS: the \
                 bare-script dispatch and space_form_hint would mis-handle it"
            );
        }
        // An alias folds into the same list, or it is second-class to every
        // consumer of SUBCOMMANDS: a cwd file named for it would win the
        // bare-script dispatch over the subcommand, and `oam --allow-env
        // <alias>` would fire the space-form hint instead of dispatching.
        // Walk EVERY alias, so the next alias cannot skip the fold. (`update`
        // is no longer among them -- it is a subcommand of its own -- but the
        // walk stays, because the next alias will not announce itself.)
        for sub in cmd.get_subcommands() {
            for alias in sub.get_all_aliases() {
                assert!(
                    super::SUBCOMMANDS.contains(&alias),
                    "clap alias '{alias}' of '{}' is missing from SUBCOMMANDS: the \
                     bare-script dispatch and space_form_hint would mis-handle it",
                    sub.get_name()
                );
            }
        }
        for name in super::SUBCOMMANDS {
            assert!(
                *name == "help" || clap_known.iter().any(|c| c == name),
                "SUBCOMMANDS entry '{name}' is not a clap subcommand or alias"
            );
        }
    }

    /// The THIRD copy of the subcommand list: `OAM_SUBCOMMANDS` in
    /// js/node_compat.js, which the self-spawn rewrite reads to decide
    /// `execPath <first>` is already oam-shaped and must not become
    /// `execPath run <first> ...`. It is written by hand in another language,
    /// so nothing enforces it -- `cache` shipped missing and every
    /// `spawnSync(process.execPath, ['cache', ...])` died of
    /// "cannot read .../cache" until a later fix noticed. Read the set out of
    /// the source and require exact equality with SUBCOMMANDS (parse, don't
    /// regex-extract entries: a parse failure must fail, not pass).
    #[test]
    fn js_self_spawn_subcommand_set_matches_subcommands() {
        let src = include_str!("../../../js/node_compat.js");
        const ANCHOR: &str = "const OAM_SUBCOMMANDS = new Set([";
        let start = src
            .find(ANCHOR)
            .expect("node_compat.js defines OAM_SUBCOMMANDS");
        let body = &src[start + ANCHOR.len()..];
        let end = body.find("]);").expect("OAM_SUBCOMMANDS set is closed");
        let mut js: Vec<&str> = Vec::new();
        let mut rest = &body[..end];
        while let Some(q) = rest.find('"') {
            rest = &rest[q + 1..];
            let Some(e) = rest.find('"') else { break };
            js.push(&rest[..e]);
            rest = &rest[e + 1..];
        }
        assert!(
            !js.is_empty(),
            "parsed no entries out of OAM_SUBCOMMANDS -- the parse anchors drifted"
        );
        for name in super::SUBCOMMANDS {
            assert!(
                js.contains(name),
                "js OAM_SUBCOMMANDS is missing '{name}': the self-spawn rewrite would \
                 turn `execPath {name} ...` into `execPath run {name} ...` and break it"
            );
        }
        for name in &js {
            assert!(
                super::SUBCOMMANDS.contains(name),
                "js OAM_SUBCOMMANDS lists '{name}' which is not an oam subcommand: a \
                 script file named that would stop being rewritten to `run`"
            );
        }
    }

    /// `oam ci` parses as its own subcommand (not a clap alias of `install`,
    /// which would leave `frozen_lockfile` false), and takes the frozen
    /// install's flags.
    #[test]
    fn ci_is_a_subcommand_that_means_frozen_install() {
        use clap::Parser as _;
        let cli = super::Cli::try_parse_from(["oam", "ci"]).expect("oam ci parses");
        match cli.command {
            Some(super::Command::Ci { .. }) => {}
            _ => panic!("oam ci must parse as Command::Ci"),
        }
        let cli = super::Cli::try_parse_from([
            "oam",
            "ci",
            "--precompile",
            "--registry",
            "https://r.test",
        ])
        .expect("ci takes the install flags");
        match cli.command {
            Some(super::Command::Ci {
                precompile,
                registry,
                ..
            }) => {
                assert!(precompile);
                assert_eq!(registry.as_deref(), Some("https://r.test"));
            }
            _ => panic!("oam ci with flags must parse as Command::Ci"),
        }
    }

    /// `oam ci` is already frozen: `--frozen-lockfile` is an `install` flag and
    /// must be rejected as an unexpected argument rather than silently accepted
    /// (or mistaken for a duplicate of what `ci` already does).
    #[test]
    fn ci_rejects_the_install_only_frozen_lockfile_flag() {
        use clap::Parser as _;
        let err = match super::Cli::try_parse_from(["oam", "ci", "--frozen-lockfile"]) {
            Ok(_) => panic!("oam ci must not accept --frozen-lockfile"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(
            rendered.contains("--frozen-lockfile"),
            "the error should name the unexpected argument; got: {rendered}"
        );
    }

    #[test]
    fn ends_with_compile_magic_rejects_plain_and_short_input() {
        assert!(!super::ends_with_compile_magic(b"not a compile output"));
        // The magic must be at the END, not merely present.
        let mut leading = super::COMPILE_MAGIC.to_vec();
        leading.extend_from_slice(b"trailing bytes");
        assert!(!super::ends_with_compile_magic(&leading));
        // Shorter than the magic: must not panic on the subtraction.
        assert!(!super::ends_with_compile_magic(b""));
        assert!(!super::ends_with_compile_magic(b"abc"));
    }

    // --- `--allow-net` / `--allow-env` ------------------------------------

    fn perms_for(flags: &super::NodeFlags) -> oam_engine::PermissionsOptions {
        flags.permissions().expect("--permission was set")
    }

    fn is_denied(g: &oam_engine::BoolOrList) -> bool {
        matches!(g, oam_engine::BoolOrList::Bool(false))
    }

    #[test]
    fn permission_without_net_or_env_grants_denies_both() {
        // The pre-existing posture, now reachable only when the grants are
        // actually absent rather than hardcoded.
        let flags = super::NodeFlags {
            permission: true,
            ..Default::default()
        };
        let p = perms_for(&flags);
        assert!(is_denied(&p.net));
        assert!(is_denied(&p.env));
    }

    #[test]
    fn node_options_carries_the_permission_flags_a_child_inherits() {
        // What a parent under `--permission` appends to a child's
        // NODE_OPTIONS (process.execArgv's permission flags, space-joined,
        // as node's copyPermissionModelFlagsToEnv writes them) puts the
        // child under the same permission set.
        let raw = [
            "--max-http-header-size=100",
            "--permission",
            "--allow-fs-read=C:/a,C:/b",
            "--allow-fs-write=*",
            "--allow-net",
            "--allow-env=HOME",
            "--allow-child-process",
            "--allow-worker",
        ]
        .join(" ");
        let mut flags = super::NodeFlags::default();
        assert!(super::apply_node_options(&mut flags, &raw));
        assert!(flags.permission);
        assert_eq!(flags.allow_fs_read, ["C:/a,C:/b"]);
        assert_eq!(flags.allow_fs_write, ["*"]);
        assert_eq!(flags.allow_net, ["*"]);
        assert_eq!(flags.allow_env, ["HOME"]);
        assert!(flags.allow_child_process && flags.allow_worker);
        let p = perms_for(&flags);
        assert!(matches!(p.write, oam_engine::BoolOrList::Bool(true)));
        assert!(matches!(p.child, oam_engine::BoolOrList::Bool(true)));
        // Without them, NODE_OPTIONS leaves the permission model off.
        let mut plain = super::NodeFlags::default();
        super::apply_node_options(&mut plain, "--no-warnings");
        assert!(plain.permissions().is_none());
        // And a bare `--permission` grants nothing.
        let mut bare = super::NodeFlags::default();
        super::apply_node_options(&mut bare, "--permission");
        let p = perms_for(&bare);
        assert!(is_denied(&p.read) && is_denied(&p.write) && is_denied(&p.child));
    }

    /// The entries a list grant holds, or a panic naming what it was.
    fn listed(grant: &oam_engine::BoolOrList) -> Vec<String> {
        match grant {
            oam_engine::BoolOrList::List(v) => v.clone(),
            other => panic!("expected a list grant, got {other:?}"),
        }
    }

    #[test]
    fn a_repeated_list_flag_adds_its_entries_to_the_earlier_ones() {
        // node v22.22.2: `--allow-fs-write=A --allow-fs-write=B` admits
        // writes under A and under B (#363). oam kept only B. The same holds
        // for every list-valued permission flag, oam's own two included.
        let raw = [
            "--permission",
            "--allow-fs-read=/r1",
            "--allow-fs-read=/r2",
            "--allow-fs-write=/w1",
            "--allow-fs-write=/w2",
            "--allow-fs-write=/w3",
            "--allow-net=a.test",
            "--allow-net=b.test:80",
            "--allow-env=ONE",
            "--allow-env=TWO",
        ]
        .join(" ");
        let mut flags = super::NodeFlags::default();
        assert!(super::apply_node_options(&mut flags, &raw));
        let p = perms_for(&flags);
        assert_eq!(listed(&p.read), ["/r1", "/r2"]);
        assert_eq!(listed(&p.write), ["/w1", "/w2", "/w3"]);
        assert_eq!(listed(&p.net), ["a.test", "b.test:80"]);
        assert_eq!(listed(&p.env), ["ONE", "TWO"]);
        // A `*` among them grants everything, as node's does.
        let mut star = super::NodeFlags::default();
        super::apply_node_options(
            &mut star,
            "--permission --allow-fs-read=/r1 --allow-fs-read=* --allow-net=a.test --allow-net",
        );
        let p = perms_for(&star);
        assert!(matches!(p.read, oam_engine::BoolOrList::Bool(true)));
        assert!(matches!(p.net, oam_engine::BoolOrList::Bool(true)));
    }

    #[test]
    fn node_options_grants_add_to_argvs_and_exec_argv_lists_every_occurrence() {
        // node applies NODE_OPTIONS and then argv, and a list flag in both
        // grants both; process.execArgv holds argv's occurrences, each as it
        // was given, which is what a child under `--permission` inherits.
        let mut env = super::NodeFlags::default();
        super::apply_node_options(&mut env, "--allow-fs-write=/env --allow-env=E");
        let mut argv = super::NodeFlags::default();
        super::apply_node_options(
            &mut argv,
            "--permission --allow-fs-write=/a --allow-fs-write=/b --allow-env=A",
        );
        let merged = env.merged(argv);
        let p = perms_for(&merged);
        assert_eq!(listed(&p.write), ["/env", "/a", "/b"]);
        assert_eq!(listed(&p.env), ["E", "A"]);
        assert_eq!(
            merged.exec_argv(),
            [
                "--permission",
                "--allow-fs-write=/a",
                "--allow-fs-write=/b",
                "--allow-env=A",
            ]
        );
    }

    #[test]
    fn bare_allow_net_and_allow_env_grant_everything() {
        let flags = super::NodeFlags {
            permission: true,
            allow_net: vec!["*".into()],
            allow_env: vec!["*".into()],
            ..Default::default()
        };
        let p = perms_for(&flags);
        assert!(matches!(p.net, oam_engine::BoolOrList::Bool(true)));
        assert!(matches!(p.env, oam_engine::BoolOrList::Bool(true)));
    }

    #[test]
    fn list_form_grants_only_the_listed_entries() {
        let flags = super::NodeFlags {
            permission: true,
            allow_net: vec!["127.0.0.1:5432, example.com".into()],
            allow_env: vec!["DATABASE_URL".into()],
            ..Default::default()
        };
        let p = perms_for(&flags);
        match p.net {
            // Whitespace around list entries is trimmed, so a human-spaced
            // list behaves the same as a tight one.
            oam_engine::BoolOrList::List(ref v) => {
                assert_eq!(
                    v,
                    &["127.0.0.1:5432".to_string(), "example.com".to_string()]
                );
            }
            _ => panic!("expected a list grant, got {:?}", p.net),
        }
        match p.env {
            oam_engine::BoolOrList::List(ref v) => assert_eq!(v, &["DATABASE_URL".to_string()]),
            _ => panic!("expected a list grant, got {:?}", p.env),
        }
    }

    #[test]
    fn grants_are_inert_without_permission() {
        // Node's grants only mean anything under --permission; asking for one
        // without it must not silently enable the restrictive mode.
        let flags = super::NodeFlags {
            permission: false,
            allow_net: vec!["*".into()],
            ..Default::default()
        };
        assert!(flags.permissions().is_none());
    }

    #[test]
    fn exec_argv_round_trips_bare_and_list_forms() {
        // A script re-spawning itself from process.execArgv must get back what
        // it was given -- bare stays bare, a list stays a list.
        let bare = super::NodeFlags {
            permission: true,
            allow_net: vec!["*".into()],
            allow_env: vec!["*".into()],
            ..Default::default()
        };
        let argv = bare.exec_argv();
        assert!(argv.contains(&"--allow-net".to_string()));
        assert!(argv.contains(&"--allow-env".to_string()));
        assert!(!argv.iter().any(|a| a.contains("=*")));

        let listed = super::NodeFlags {
            permission: true,
            allow_net: vec!["a,b".into()],
            ..Default::default()
        };
        assert!(listed.exec_argv().contains(&"--allow-net=a,b".to_string()));
    }

    #[test]
    fn exec_argv_lists_the_process_wide_and_file_naming_flags() {
        // fork re-spawns with [...execArgv, "run", file]: a flag missing
        // here is a flag the child silently runs without.
        let flags = super::NodeFlags {
            expose_internals: true,
            allow_natives_syntax: true,
            zero_fill_buffers: true,
            title: Some("worker one".into()),
            input_type: Some("module".into()),
            env_files: vec![("a.env".into(), true), ("b.env".into(), false)],
            ..Default::default()
        };
        assert_eq!(
            flags.exec_argv(),
            vec![
                "--expose-internals",
                "--allow-natives-syntax",
                "--zero-fill-buffers",
                "--title=worker one",
                "--input-type=module",
                "--env-file=a.env",
                "--env-file-if-exists=b.env",
            ]
        );
        assert!(super::NodeFlags::default().exec_argv().is_empty());
    }

    #[test]
    fn process_timeout_values_read_as_node_reads_them() {
        // node v26.13.1 accepts these...
        assert_eq!(super::parse_process_timeout("600000ms"), Some(600_000));
        assert_eq!(super::parse_process_timeout("30s"), Some(30_000));
        assert_eq!(super::parse_process_timeout("5m"), Some(300_000));
        assert_eq!(super::parse_process_timeout("1h"), Some(3_600_000));
        // ...and refuses these (test-process-timeout-options.js).
        for bad in [
            "30",
            "0s",
            "0ms",
            "1.5s",
            "-1s",
            "1d",
            "s",
            "abc",
            " 1s",
            "1s ",
            "99999999999999999999h",
        ] {
            assert_eq!(super::parse_process_timeout(bad), None, "{bad}");
        }
        let tokens = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let refused = |s: &str| super::process_timeout_in_node_options(&tokens(s));
        assert_eq!(
            refused("--no-warnings --process-timeout=1s").as_deref(),
            Some("--process-timeout=")
        );
        assert_eq!(
            refused("--report-on-process-timeout").as_deref(),
            Some("--report-on-process-timeout")
        );
        assert_eq!(
            refused("--no-report-on-process-timeout").as_deref(),
            Some("--no-report-on-process-timeout")
        );
        assert_eq!(
            refused("--no-process-timeout=1s").as_deref(),
            Some("--no-process-timeout=")
        );
        assert_eq!(refused("--no-warnings"), None);
        assert_eq!(refused("--process-timeoutx"), None);
    }

    #[test]
    fn flags_node_26_removed_are_refused_as_node_refuses_them() {
        // node v26.13.1, `node <flag> -e 0`: exit 9 with these texts.
        assert_eq!(
            super::removed_node_flag("--js-float16array").as_deref(),
            Some("bad option: --js-float16array")
        );
        assert_eq!(
            super::removed_node_flag("--experimental-default-type=module").as_deref(),
            Some("bad option: --experimental-default-type=module")
        );
        assert_eq!(
            super::removed_node_flag("--no-experimental-fetch").as_deref(),
            Some(
                "--no-experimental-fetch is an invalid negation because it is not a boolean option"
            )
        );
        for kept in [
            "--expose-gc",
            "--experimental-vm-modules",
            "--js-float16arrayx",
        ] {
            assert_eq!(super::removed_node_flag(kept), None, "{kept}");
        }
    }

    #[test]
    fn env_file_failures_are_not_all_reported_as_missing() {
        // What the in-script catch hands back: [code, message].
        let missing = super::env_file_failure(r#"["ENOENT","ENOENT: no such file, open 'x'"]"#);
        assert_eq!(missing.0, "ENOENT");
        assert_eq!(
            super::env_file_failure_reason(&missing.0, &missing.1),
            "not found"
        );
        // A file that is there but did not load keeps the error's message.
        let dir = super::env_file_failure(r#"["EISDIR","EISDIR: illegal operation, read"]"#);
        assert_eq!(
            super::env_file_failure_reason(&dir.0, &dir.1),
            "EISDIR: illegal operation, read"
        );
        // An error with no code (a TypeError), and output that is not the pair.
        assert_eq!(
            super::env_file_failure_reason("", "bad contents"),
            "bad contents"
        );
        assert_eq!(
            super::env_file_failure("not json"),
            (String::new(), "not json".to_string())
        );
        assert_eq!(
            super::env_file_failure_reason("", ""),
            "could not be loaded"
        );
    }

    #[test]
    fn tls_default_versions_follow_nodes_precedence() {
        let none = super::NodeFlags::default();
        assert_eq!(none.tls_default_versions(), (None, None));
        // lib/tls.js checks v1.0, v1.1, v1.2, v1.3 in that order for the
        // minimum, and v1.3 before v1.2 for the maximum (measured on
        // v22.22.2: `--tls-min-v1.3 --tls-min-v1.0` is TLSv1 and
        // `--tls-max-v1.2 --tls-max-v1.3` is TLSv1.3, from argv and
        // NODE_OPTIONS alike, whichever came first).
        let several = super::NodeFlags {
            tls_min_v1_0: true,
            tls_min_v1_3: true,
            tls_max_v1_2: true,
            tls_max_v1_3: true,
            ..Default::default()
        };
        assert_eq!(
            several.tls_default_versions(),
            (Some("TLSv1"), Some("TLSv1.3"))
        );
        let one_each = super::NodeFlags {
            tls_min_v1_3: true,
            tls_max_v1_2: true,
            ..Default::default()
        };
        assert_eq!(
            one_each.tls_default_versions(),
            (Some("TLSv1.3"), Some("TLSv1.2"))
        );
        let middle = super::NodeFlags {
            tls_min_v1_1: true,
            tls_min_v1_2: true,
            ..Default::default()
        };
        assert_eq!(middle.tls_default_versions(), (Some("TLSv1.1"), None));
        // Every flag given comes back through execArgv, as node hands them
        // back, and none that was not.
        let argv = several.exec_argv();
        for flag in [
            "--tls-min-v1.0",
            "--tls-min-v1.3",
            "--tls-max-v1.2",
            "--tls-max-v1.3",
        ] {
            assert!(argv.contains(&flag.to_string()), "{argv:?}");
        }
        assert!(
            !argv
                .iter()
                .any(|a| a == "--tls-min-v1.1" || a == "--tls-min-v1.2"),
            "{argv:?}"
        );
        assert!(none.exec_argv().iter().all(|a| !a.starts_with("--tls-")));
    }

    #[test]
    fn merged_folds_node_options_under_argv_and_reflects_argv_alone() {
        let env = super::NodeFlags {
            no_warnings: true,
            tls_max_v1_2: true,
            max_http_header_size: Some("1000".into()),
            max_http_header_size_spaced: true,
            title: Some("from-env".into()),
            disabled_warnings: vec!["EnvWarning".into()],
            env_files: vec![("env.env".into(), true)],
            ..Default::default()
        };
        let argv = super::NodeFlags {
            expose_gc: true,
            tls_max_v1_3: true,
            max_http_header_size: Some("2000".into()),
            max_http_header_size_spaced: false,
            disabled_warnings: vec!["ArgvWarning".into()],
            env_files: vec![("argv.env".into(), false)],
            ..Default::default()
        };
        let merged = env.merged(argv);
        // Toggles from either source are on; a value argv gave wins as a
        // pair; a value only the environment gave stands; lists apply the
        // environment's entries first.
        assert!(merged.no_warnings && merged.expose_gc);
        assert!(merged.tls_max_v1_2 && merged.tls_max_v1_3);
        assert_eq!(merged.max_http_header_size.as_deref(), Some("2000"));
        assert!(!merged.max_http_header_size_spaced);
        assert_eq!(merged.title.as_deref(), Some("from-env"));
        assert_eq!(merged.disabled_warnings, vec!["EnvWarning", "ArgvWarning"]);
        assert_eq!(
            merged.env_files,
            vec![
                ("env.env".to_string(), true),
                ("argv.env".to_string(), false)
            ]
        );
        // execArgv is argv's alone: node never lists NODE_OPTIONS there.
        let reflected = merged.exec_argv();
        assert_eq!(
            reflected,
            vec![
                "--expose-gc",
                "--env-file-if-exists=argv.env",
                "--disable-warning=ArgvWarning",
                "--max-http-header-size=2000",
                "--tls-max-v1.3",
            ]
        );
        // An environment-only set reflects nothing; argv-only, everything.
        let env_only = super::NodeFlags {
            no_warnings: true,
            ..Default::default()
        }
        .merged(super::NodeFlags::default());
        assert!(env_only.no_warnings);
        assert!(env_only.exec_argv().is_empty());
        let argv_only = super::NodeFlags::default().merged(super::NodeFlags {
            no_warnings: true,
            ..Default::default()
        });
        assert_eq!(argv_only.exec_argv(), vec!["--no-warnings"]);
    }

    #[test]
    fn trace_flags_come_from_node_options_and_argv_and_only_argv_reflects_them() {
        // NODE_OPTIONS carries --trace-warnings / --trace-deprecation, as
        // node's does (#364).
        let mut env = super::NodeFlags::default();
        assert!(super::apply_node_options(&mut env, "--trace-deprecation"));
        assert!(env.trace_deprecation && !env.trace_warnings);
        let mut both = super::NodeFlags::default();
        assert!(super::apply_node_options(
            &mut both,
            "--trace-warnings --trace-deprecation"
        ));
        assert!(both.trace_warnings && both.trace_deprecation);
        // Merged under argv's: either source turns a flag on, and execArgv
        // lists argv's alone.
        let merged = env.merged(super::NodeFlags {
            trace_warnings: true,
            ..Default::default()
        });
        assert!(merged.trace_warnings && merged.trace_deprecation);
        assert_eq!(merged.exec_argv(), vec!["--trace-warnings"]);
        let argv_both = super::NodeFlags::default().merged(super::NodeFlags {
            trace_warnings: true,
            trace_deprecation: true,
            ..Default::default()
        });
        assert_eq!(
            argv_both.exec_argv(),
            vec!["--trace-warnings", "--trace-deprecation"]
        );
    }

    #[test]
    fn throw_deprecation_comes_from_node_options_and_argv_and_only_argv_reflects_it() {
        let mut env = super::NodeFlags::default();
        assert!(super::apply_node_options(&mut env, "--throw-deprecation"));
        assert!(env.throw_deprecation);
        let merged = env.merged(super::NodeFlags::default());
        assert!(merged.throw_deprecation);
        assert!(merged.exec_argv().is_empty());
        let argv = super::NodeFlags::default().merged(super::NodeFlags {
            throw_deprecation: true,
            ..Default::default()
        });
        assert_eq!(argv.exec_argv(), vec!["--throw-deprecation"]);
    }

    #[test]
    fn trace_uncaught_comes_from_node_options_and_argv_and_only_argv_reflects_it() {
        let mut env = super::NodeFlags::default();
        assert!(super::apply_node_options(&mut env, "--trace-uncaught"));
        assert!(env.trace_uncaught);
        assert!(env.environment_js(false).contains("__oamTraceUncaught"));
        // NODE_OPTIONS turns it on but is not execArgv; argv's is.
        let merged = env.merged(super::NodeFlags::default());
        assert!(merged.trace_uncaught);
        assert!(merged.exec_argv().is_empty());
        let argv = super::NodeFlags::default().merged(super::NodeFlags {
            trace_uncaught: true,
            ..Default::default()
        });
        assert_eq!(argv.exec_argv(), vec!["--trace-uncaught"]);
        assert!(
            !super::NodeFlags::default()
                .environment_js(false)
                .contains("__oamTraceUncaught")
        );
    }

    #[test]
    fn node_options_takes_v8_pool_size_in_both_forms_and_ignores_an_empty_one() {
        // Pins the NODE_OPTIONS arms for --v8-pool-size, which mirror the
        // header-size ones: an empty `=` value is node's exit 9, but the
        // allowlist ignores the token instead (it must not read as a pool of
        // 0), and the spaced form takes the next token as the value.
        let mut flags = super::NodeFlags::default();
        assert!(super::apply_node_options(
            &mut flags,
            "--v8-pool-size= --v8-pool-size 2"
        ));
        assert_eq!(flags.v8_pool_size.as_deref(), Some("2"));
        // The `=` form alone sets it too.
        let mut eq = super::NodeFlags::default();
        assert!(super::apply_node_options(&mut eq, "--v8-pool-size=3"));
        assert_eq!(eq.v8_pool_size.as_deref(), Some("3"));
        // An empty `=` value alone leaves it unset, and the return value
        // reports that nothing changed rather than an error.
        let mut empty = super::NodeFlags::default();
        assert!(!super::apply_node_options(&mut empty, "--v8-pool-size="));
        assert_eq!(empty.v8_pool_size, None);
        // A trailing spaced form with no value is ignored the same way.
        let mut trailing = super::NodeFlags::default();
        assert!(!super::apply_node_options(&mut trailing, "--v8-pool-size"));
        assert_eq!(trailing.v8_pool_size, None);
    }

    #[test]
    fn max_old_space_size_values_are_classified_as_node_reads_them() {
        use super::MaxOldSpace::{Cap, Illegal, OutOfBounds, UseDefault};
        use super::classify_max_old_space_size as classify;
        // A positive whole number is a cap (node v22.22.2 reads `+5` as 5).
        assert_eq!(classify("512"), Cap(512));
        assert_eq!(classify(" 64"), Cap(64));
        assert_eq!(classify("+5"), Cap(5));
        // node v22.22.2: `=0` and an empty `=` both run on the default limit.
        assert_eq!(classify("0"), UseDefault);
        assert_eq!(classify(""), UseDefault);
        // node reports a value outside size_t out of bounds and carries on:
        // a negative, and anything from 2^63 up (i64::MAX itself still runs).
        assert_eq!(classify("9223372036854775807"), Cap(9223372036854775807));
        assert_eq!(classify("9223372036854775808"), OutOfBounds);
        assert_eq!(classify("18446744073709551614"), OutOfBounds);
        assert_eq!(classify("-5"), OutOfBounds);
        assert_eq!(classify("18446744073709551615"), OutOfBounds);
        assert_eq!(classify("99999999999999999999"), OutOfBounds);
        // node's exit 9: not a whole number.
        for bad in [
            "abc",
            "512m",
            "4g",
            "1.5",
            "0x10",
            "64abc",
            "-",
            "run",
            "app.js",
            "--no-warnings",
        ] {
            assert_eq!(classify(bad), Illegal, "{bad:?}");
        }
    }

    #[test]
    fn node_options_refuses_an_unusable_max_old_space_size_as_node_does() {
        use super::MaxOldSpaceRefusal::{Illegal, NotAllowed};
        let refused = |raw: &str| {
            let mut flags = super::NodeFlags::default();
            super::apply_node_options(&mut flags, raw);
            assert_eq!(flags.max_old_space_mb, None, "{raw:?}");
            flags.max_old_space_refused
        };
        // node v22.22.2 exits 9 on each, naming the token as it reads it.
        assert_eq!(
            refused("--max-old-space-size=4g"),
            Some(Illegal("--max-old-space-size=4g".into()))
        );
        for raw in [
            "--max-old-space-size",
            "--max-old-space-size --no-warnings",
            "--max-old-space-size --dns-result-order=ipv4first",
            "--max-old-space-size -",
            "--max-old-space-size abc",
        ] {
            assert_eq!(
                refused(raw),
                Some(Illegal("--max-old-space-size".into())),
                "{raw:?}"
            );
        }
        // Any other dash-led token is node's "not allowed in NODE_OPTIONS",
        // whether a number or not (node v22.22.2, each exit 9).
        for tok in ["-5", "-0", "-abc", "-5x", "--bogus", "-e", "--allow-net"] {
            assert_eq!(
                refused(&format!("--max-old-space-size {tok}")),
                Some(NotAllowed(tok.into())),
                "{tok:?}"
            );
        }
        // The rendering: V8's two lines then node's, or node's one.
        assert_eq!(
            Illegal("--max-old-space-size=4g".into()).message("node"),
            "Error: illegal value for flag --max-old-space-size=4g of type size_t\n\
             Try --help for options\n\
             node: bad option: --max-old-space-size=4g"
        );
        assert_eq!(
            NotAllowed("-5".into()).message("node"),
            "node: -5 is not allowed in NODE_OPTIONS"
        );
        // Both usable forms set it.
        let mut eq = super::NodeFlags::default();
        assert!(super::apply_node_options(
            &mut eq,
            "--max-old-space-size=256"
        ));
        assert_eq!(eq.max_old_space_mb.as_deref(), Some("256"));
        let mut sp = super::NodeFlags::default();
        assert!(super::apply_node_options(
            &mut sp,
            "--max-old-space-size 128"
        ));
        assert_eq!(sp.max_old_space_mb.as_deref(), Some("128"));
    }

    #[test]
    fn max_old_space_resolves_node_options_then_argv_in_node_order() {
        use oam_engine::MaxOldSpaceSource::{Argv, NodeOptions};
        let with = |value: Option<&str>, spaced: bool| super::NodeFlags {
            max_old_space_mb: value.map(String::from),
            max_old_space_mb_spaced: spaced,
            ..Default::default()
        };
        let resolve = |env: Option<&str>, argv: Option<&str>| {
            super::resolve_max_old_space(&with(env, false), &with(argv, false))
        };
        assert_eq!(resolve(None, None), (None, vec![]));
        assert_eq!(resolve(Some("64"), None).0, Some((64, NodeOptions)));
        assert_eq!(resolve(None, Some("64")).0, Some((64, Argv)));
        assert_eq!(resolve(Some("64"), Some("96")).0, Some((96, Argv)));
        // node v22.22.2: argv's `=0` puts the default back over
        // NODE_OPTIONS's value, and an out-of-bounds one is reported and
        // leaves it (NODE_OPTIONS=--max-old-space-size=64 with argv `=-5`
        // runs on the 64 MB cap).
        assert_eq!(resolve(Some("64"), Some("0")).0, None);
        let (cap, warnings) = resolve(Some("64"), Some("-5"));
        assert_eq!(cap, Some((64, NodeOptions)));
        assert_eq!(
            warnings,
            vec![
                "Error: Value for flag --max-old-space-size=-5 of type size_t is out of bounds \
                 [0-18446744073709551615]\nTry --help for options"
                    .to_string()
            ]
        );
        // The spaced form is named bare, as node names it.
        let (_, warnings) =
            super::resolve_max_old_space(&with(None, false), &with(Some("-5"), true));
        assert!(
            warnings[0].starts_with("Error: Value for flag --max-old-space-size of type"),
            "{warnings:?}"
        );
    }

    #[test]
    fn lift_removes_lifted_tokens_by_position_not_by_value() {
        // The flag's value spells the subcommand: only the value moves, the
        // subcommand stays, and the run option after it still reaches clap
        // behind `run`.
        assert_eq!(
            joined(&["run", "--env-file", "run", "--check=block", "app.ts"]),
            "oam --env-file run run --check=block app.ts"
        );
        assert_eq!(
            joined(&["run", "--env-file", "run", "app.ts"]),
            "oam --env-file run run app.ts"
        );
    }

    #[test]
    fn repl_continuation_ignores_comments_and_ends_plain_strings_at_the_line() {
        use super::input_balanced as balanced;
        // An apostrophe in a comment opens nothing.
        assert!(balanced("// don't\n"));
        assert!(balanced("let a = 1; /* it's */\n"));
        assert!(balanced("x = 1 // say \"hi\n"));
        // A bracket in a comment does not count either way.
        assert!(balanced("// {\n"));
        assert!(!balanced("function f() { // }\n"));
        // An open block comment and an open template continue.
        assert!(!balanced("/* not yet\n"));
        assert!(balanced("/* not yet\n done */\n"));
        assert!(!balanced("const t = `a\n"));
        assert!(balanced("const t = `a\nb`\n"));
        // A `'` or `"` string cannot span a line: an unterminated one goes
        // to the parser instead of holding the prompt...
        assert!(balanced("const s = 'abc\n"));
        // ...unless the newline is escaped (a line continuation).
        assert!(!balanced("const s = 'abc\\\n"));
        // A regex holding a quote or an escaped slash is not a comment or a
        // string that outlives its line.
        assert!(balanced("const r = /'/;\n"));
        assert!(!balanced("s.replace(/\\//g, () => {\n"));
        // What it always did.
        assert!(!balanced("if (x) {\n"));
        assert!(balanced("if (x) {\n}\n"));
        assert!(balanced("f('{')\n"));
        assert!(balanced("'http://example.test/{'\n"));
    }

    #[test]
    fn napi_export_list_matches_the_implemented_surface() {
        // build.rs's NAPI_EXPORTS is the only source of the Windows .def;
        // Linux and macOS export every symbol, so a function implemented in
        // napi.rs and missing from the list fails only there, at addon load.
        let implemented: std::collections::BTreeSet<String> =
            include_str!("../../oam_engine/src/napi.rs")
                .lines()
                .filter(|line| line.trim_start().starts_with("pub "))
                .filter_map(|line| line.split("extern \"C\" fn ").nth(1))
                .map(|rest| {
                    rest.chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect::<String>()
                })
                .filter(|name| name.starts_with("napi_"))
                .collect();
        let listed: std::collections::BTreeSet<String> = include_str!("../build.rs")
            .lines()
            .filter_map(|line| line.trim().strip_prefix("\"napi_"))
            .filter_map(|rest| rest.strip_suffix("\","))
            .map(|rest| format!("napi_{rest}"))
            .collect();
        assert!(
            implemented.len() > 100,
            "the scan of napi.rs found only {} functions; its pattern is stale",
            implemented.len()
        );
        let unlisted: Vec<&String> = implemented.difference(&listed).collect();
        let unimplemented: Vec<&String> = listed.difference(&implemented).collect();
        assert!(
            unlisted.is_empty() && unimplemented.is_empty(),
            "NAPI_EXPORTS (crates/oam_cli/build.rs) and napi.rs disagree.\n\
             implemented but not exported: {unlisted:?}\n\
             exported but not implemented: {unimplemented:?}"
        );
    }

    #[test]
    fn merged_takes_argv_v8_pool_size_as_a_pair_and_reflects_it() {
        // Pins the merge arm for --v8-pool-size: argv's value wins together
        // with its spacing (the environment's spaced `1` does not leak its
        // `spaced` bit onto argv's `=2`), and execArgv hands argv's form
        // back so a fork child sizes its pool the same way.
        let env = super::NodeFlags {
            v8_pool_size: Some("1".into()),
            v8_pool_size_spaced: true,
            ..Default::default()
        };
        let argv = super::NodeFlags {
            v8_pool_size: Some("2".into()),
            v8_pool_size_spaced: false,
            ..Default::default()
        };
        let merged = env.merged(argv);
        assert_eq!(merged.v8_pool_size.as_deref(), Some("2"));
        assert!(!merged.v8_pool_size_spaced);
        assert_eq!(merged.exec_argv(), vec!["--v8-pool-size=2"]);
        // A value only the environment gave stands, pair intact, and is
        // not reflected: node never lists NODE_OPTIONS in execArgv.
        let env_only = super::NodeFlags {
            v8_pool_size: Some("1".into()),
            v8_pool_size_spaced: true,
            ..Default::default()
        }
        .merged(super::NodeFlags::default());
        assert_eq!(env_only.v8_pool_size.as_deref(), Some("1"));
        assert!(env_only.v8_pool_size_spaced);
        assert!(env_only.exec_argv().is_empty());
        // argv's spaced form is reflected as two tokens.
        let spaced = super::NodeFlags::default().merged(super::NodeFlags {
            v8_pool_size: Some("4".into()),
            v8_pool_size_spaced: true,
            ..Default::default()
        });
        assert_eq!(spaced.exec_argv(), vec!["--v8-pool-size", "4"]);
    }

    #[test]
    fn a_worker_given_env_or_exec_argv_decides_its_own_flags() {
        // #370, node v22.22.2's Worker: given either, the worker starts from
        // the defaults, takes NODE_OPTIONS from the environment it is given,
        // then its execArgv; NODE_NO_WARNINGS is its own environment's.
        // (The main thread's inheriting path reads PARENT_OPTIONS,
        // process-global state conformance case 490 covers end to end.)
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (none, _) = super::worker_flags_js(None, false, &[], &env(&[]));
        assert!(!none.contains("__oamNoWarnings"), "{none}");
        let (quiet, _) =
            super::worker_flags_js(None, false, &[], &env(&[("NODE_NO_WARNINGS", "1")]));
        assert!(quiet.contains("__oamNoWarnings"), "{quiet}");
        let (argv, _) = super::worker_flags_js(None, false, &args(&["--no-warnings"]), &env(&[]));
        assert!(argv.contains("__oamNoWarnings"), "{argv}");
        let (options, _) = super::worker_flags_js(
            None,
            false,
            &args(&["--tls-min-v1.3"]),
            &env(&[("NODE_OPTIONS", "--no-deprecation --tls-min-v1.0")]),
        );
        assert!(options.contains("__oamNoDeprecation"), "{options}");
        // Both minimums set: node's precedence takes the lowest.
        assert!(options.contains("\"TLSv1\""), "{options}");
        let (pending, _) =
            super::worker_flags_js(None, false, &[], &env(&[("NODE_PENDING_DEPRECATION", "1")]));
        assert!(pending.contains("__oamPendingDeprecation"), "{pending}");
        // --trace-require-module is per environment in node too: a worker's
        // own execArgv sets it, and one given execArgv: [] does not have it.
        let (traced, _) = super::worker_flags_js(
            None,
            false,
            &args(&["--trace-require-module=all"]),
            &env(&[]),
        );
        assert!(traced.contains("__oamTraceRequireModule"), "{traced}");
        assert!(!none.contains("__oamTraceRequireModule"), "{none}");
        // A worker that inherits takes its creator's resolved options: a
        // worker given `--no-warnings` creates one with no options, and that
        // one has no 'warning' listener either. Given an execArgv instead, it
        // starts from the defaults again.
        let (_, creator) =
            super::worker_flags_js(None, false, &args(&["--no-warnings"]), &env(&[]));
        let (inner, _) = super::worker_flags_js(Some(&creator), true, &[], &env(&[]));
        assert!(inner.contains("__oamNoWarnings"), "{inner}");
        let (fresh, _) = super::worker_flags_js(Some(&creator), false, &[], &env(&[]));
        assert!(!fresh.contains("__oamNoWarnings"), "{fresh}");
    }

    #[test]
    fn enable_source_maps_is_accepted_and_reflected_as_spelled() {
        // node v26.15.1: the flag (and its --no- form) is a boolean option
        // reflected in process.execArgv as spelled, an `=value` included
        // (and ignored: `--enable-source-maps=false` still enables on node).
        // In oam neither spelling switches anything -- the transpiled-file
        // position remap is always on (docs/node-divergences.md entry 25).
        let flags = |spellings: &[&str]| super::NodeFlags {
            source_maps: spellings.iter().map(|s| (*s).to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(
            flags(&["--enable-source-maps"]).exec_argv(),
            vec!["--enable-source-maps"]
        );
        assert_eq!(
            flags(&["--no-enable-source-maps"]).exec_argv(),
            vec!["--no-enable-source-maps"]
        );
        assert_eq!(
            flags(&["--enable-source-maps=false"]).exec_argv(),
            vec!["--enable-source-maps=false"]
        );
        // Every occurrence is listed, in order (node lists the repeated ones).
        assert_eq!(
            flags(&["--enable-source-maps", "--no-enable-source-maps"]).exec_argv(),
            vec!["--enable-source-maps", "--no-enable-source-maps"]
        );
        // Both spellings are on the node-style list so the lift carries them
        // from after a subcommand (`oam run --enable-source-maps app.ts`).
        assert!(super::is_node_style_flag("--enable-source-maps"));
        assert!(super::is_node_style_flag("--no-enable-source-maps"));
        assert!(super::is_node_style_flag("--enable-source-maps=false"));
        // NODE_OPTIONS folds both, and the merged set reflects argv's alone.
        let mut env = super::NodeFlags::default();
        assert!(super::apply_node_options(
            &mut env,
            "--enable-source-maps --no-enable-source-maps"
        ));
        assert_eq!(
            env.source_maps,
            vec!["--enable-source-maps", "--no-enable-source-maps"]
        );
        let merged = env.merged(super::NodeFlags::default());
        assert!(merged.exec_argv().is_empty());
        let argv_only = super::NodeFlags::default().merged(flags(&["--no-enable-source-maps"]));
        assert_eq!(argv_only.exec_argv(), vec!["--no-enable-source-maps"]);
        // The fold's own flags list names it, as node's NODE_OPTIONS allows it.
        assert!(super::is_folded_node_option("--enable-source-maps"));
        assert!(super::is_folded_node_option("--no-enable-source-maps=true"));
    }

    #[test]
    fn process_timeout_is_reflected_in_exec_argv_as_spelled() {
        // node v26.15.1: every occurrence as given, in order -- the `=` form
        // as one token, a spaced value as two ("--process-timeout", "30s"),
        // and --[no-]report-on-process-timeout too. argv only: node refuses
        // the options in NODE_OPTIONS (exit 9, which oam mirrors).
        let flags = super::NodeFlags {
            process_timeout_argv: vec!["--process-timeout=30s".into()],
            ..Default::default()
        };
        assert_eq!(flags.exec_argv(), vec!["--process-timeout=30s"]);
        let spaced = super::NodeFlags {
            process_timeout_argv: vec!["--process-timeout".into(), "30s".into()],
            ..Default::default()
        };
        assert_eq!(spaced.exec_argv(), vec!["--process-timeout", "30s"]);
        let repeated = super::NodeFlags {
            process_timeout_argv: vec![
                "--process-timeout=30s".into(),
                "--process-timeout".into(),
                "10s".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            repeated.exec_argv(),
            vec!["--process-timeout=30s", "--process-timeout", "10s"]
        );
        // The empty spaced value node unsets the timeout with is still
        // listed: ["--process-timeout", ""] (measured on v26.15.1).
        let unset = super::NodeFlags {
            process_timeout_argv: vec!["--process-timeout".into(), String::new()],
            ..Default::default()
        };
        assert_eq!(unset.exec_argv(), vec!["--process-timeout", ""]);
        // The report toggle is listed as given.
        let report = super::NodeFlags {
            process_timeout_argv: vec![
                "--process-timeout=30s".into(),
                "--no-report-on-process-timeout".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            report.exec_argv(),
            vec!["--process-timeout=30s", "--no-report-on-process-timeout"]
        );
        // NODE_OPTIONS never carries it (the fold leaves the field alone),
        // and the merged set keeps argv's tokens only.
        let mut env = super::NodeFlags::default();
        assert!(!super::apply_node_options(
            &mut env,
            "--process-timeout=30s"
        ));
        assert!(env.process_timeout_argv.is_empty());
        let merged = super::NodeFlags::default().merged(repeated);
        assert_eq!(
            merged.exec_argv(),
            vec!["--process-timeout=30s", "--process-timeout", "10s"]
        );
        // The spaced form is on the lift's spaced list so `oam run
        // --process-timeout 30s app.ts` carries the value with the flag.
        assert!(super::SPACED_VALUE_FLAGS.contains(&"--process-timeout"));
        let lifted = super::lift_node_flags_after_subcommand(
            ["oam", "run", "--process-timeout", "30s", "app.ts"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        assert_eq!(lifted.join(" "), "oam --process-timeout 30s run app.ts");
    }
}

/// Every all-granted runtime construction in this binary has to be something
/// somebody wrote down.
///
/// `--permission` is only as strong as its weakest entry point. `oam run` and
/// `oam -e` took a permission set from the start; `oam repl` and `oam test` did
/// not, and used the all-granted constructor instead. So
/// `oam --permission test suspect.test.js` accepted the flag, printed no
/// warning, and ran the file with full disk, network and spawn access. A flag
/// that is silently ignored is worse than one that does not exist, because it
/// is precisely what you reach for when you already suspect the code.
///
/// Permissions are fixed at construction -- the ops read an `Arc<Permissions>`
/// out of an isolate slot written by `new_inner` -- so this cannot be caught by
/// looking at what happens after the runtime exists. It has to be checked at
/// the call.
///
/// The engine-side sibling is `oam_engine`'s `permission_audit`, which holds
/// every `op_*` to the same rule. That one cannot see CLI entry points; this
/// one covers them.
#[cfg(test)]
mod runtime_construction_audit {
    const SRC: &str = include_str!("main.rs");

    /// How many call sites may build an all-granted runtime. Currently one:
    /// `run_embedded`, which runs before the node-flag pre-parse and forwards
    /// unrecognised argv straight to the embedded script.
    ///
    /// Raising this is a security decision, not a mechanical fix. An entry
    /// point that can reach `NODE_FLAGS` should construct with
    /// `flags.permissions()` rather than be added here.
    const ALLOWED_ALL_GRANTED: usize = 1;

    /// Entry points that must keep constructing WITH a permission set:
    /// `run`, `eval`, `repl`, `test`.
    const SANDBOX_CAPABLE_ENTRY_POINTS: usize = 4;

    // Built at runtime from pieces so this module's own source does not match
    // the scan it performs.
    fn all_granted_needle() -> String {
        format!("JsRuntime::{}", "new()")
    }
    fn declaration_marker() -> String {
        format!("ALL-GRANTED, {}", "deliberately")
    }
    fn permissioned_needle() -> String {
        format!("JsRuntime::{}", "new_with_permissions(")
    }

    #[test]
    fn every_all_granted_runtime_is_declared() {
        let needle = all_granted_needle();
        let marker = declaration_marker();
        let lines: Vec<&str> = SRC.lines().collect();
        let mut sites = 0usize;
        let mut undeclared = Vec::new();

        for (i, line) in lines.iter().enumerate() {
            if !line.contains(&needle) {
                continue;
            }
            sites += 1;
            // The justification has to sit directly above the call, not in some
            // other file a reader will not open.
            let from = i.saturating_sub(25);
            if !lines[from..i].iter().any(|l| l.contains(&marker)) {
                undeclared.push(i + 1);
            }
        }

        assert!(
            undeclared.is_empty(),
            "main.rs builds an all-granted runtime at line(s) {undeclared:?} with no \
             justification above the call.\nThat entry point ignores --permission: it \
             will accept the flag and run with full disk, network and spawn access.\n\
             Either construct it with `flags.permissions()` (see `test_command` / \
             `repl_command`), or, if it genuinely cannot take a permission set, write a \
             comment above the call containing `{marker}` explaining why and bump \
             ALLOWED_ALL_GRANTED.",
        );

        assert_eq!(
            sites, ALLOWED_ALL_GRANTED,
            "expected {ALLOWED_ALL_GRANTED} all-granted runtime construction(s) in \
             main.rs, found {sites}. A new one is a new way for --permission to be \
             silently ignored -- justify it at the call site and update this constant, \
             or give the entry point a permission set.",
        );
    }

    #[test]
    fn sandbox_capable_entry_points_still_take_permissions() {
        let found = SRC.matches(&permissioned_needle()).count();
        assert_eq!(
            found, SANDBOX_CAPABLE_ENTRY_POINTS,
            "expected {SANDBOX_CAPABLE_ENTRY_POINTS} entry points constructing with a \
             permission set (run, eval, repl, test), found {found}. If one was swapped \
             back to the all-granted constructor, --permission stops working for that \
             command with no other symptom.",
        );
    }
}
