#!/bin/bash
# =============================================================================
# Local CI gate -- replaces .github/workflows/ci.yml (removed b2f8e24)
# =============================================================================
# Runs the same checks ci.yml used to run on every push to main / PR, on the
# local platform (the daily-driver dev box is win-arm64, the one target the
# hosted runners never covered anyway):
#   1. scripts/check-control-bytes.sh     (GATING; raw C0 bytes in tracked
#                                            text -- nothing else here can see
#                                            one, and it runs first because a
#                                            finding invalidates the build
#                                            behind it)
#   2. cargo fmt --all --check
#   3. cargo clippy --workspace --all-targets --all-features -- -D warnings
#   4. --no-default-features build + clippy + test  (GATING; the napi-off
#                                            configuration, which nothing else
#                                            here compiles -- see below)
#   5. cargo build --workspace
#   6. cargo test --workspace          (15-min ceiling where `timeout` exists)
#   7. smoke: <target dir>/debug/oam run   (expects "ci smoke 42", byte-identical;
#      the target dir is CARGO_TARGET_DIR when set, else target/)
#   8. cargo run -p xtask -- conformance    (node-differential gate + builtin
#                                            export-parity ratchet; GATING)
#   9. cargo run -p xtask -- node-suite     (skip-ratchet gate; pass-rate is
#                                            advisory, only a ratchet violation
#                                            fails -- node-compat.yml parity)
#  10. THIRD_PARTY_LICENSES.md drift        (cargo-about; GATING when the tool
#                                            is installed -- see below. Runs
#                                            under --fast too whenever an
#                                            attribution input changed vs
#                                            origin/main: scripts/lib/attribution.sh)
#  11. unsafe budget bidirectional ratchet  (GATING; AI-POLICY.md gate 5 --
#                                            real unsafe_count ceiling per
#                                            crate; per-site coverage is
#                                            clippy's job, enforced in step 3)
#      + vendored crates                  (GATING; scripts/check-vendor.sh --
#                                            each vendor/ crate is its
#                                            crates.io release plus the
#                                            reviewed OAM-PATCH.diff, and
#                                            builds for its feature sets)
#      + deno-free gate                   (GATING while the committed
#                                            deno-free.mode says enforce;
#                                            scripts/lib/deno-free.sh -- no
#                                            Deno-owned crate, Deno-origin fetch
#                                            or deno-running build script in
#                                            the locked build graph)
#  12. npm/ launcher packaging            (GATING when node is present --
#                                            manifest drift against
#                                            [workspace.package], plus the
#                                            five node --test files under
#                                            npm/test. Neither ran in ANY
#                                            gate before this step existed)
#  13. scripts/test-scripts.sh             (GATING; the shell scripts under
#                                            scripts/ -- gc-target.sh selection
#                                            logic, the linux leg's ssh
#                                            transport choice and process-
#                                            tree reaping, tunnel-log
#                                            parsing, sshd detection, disk
#                                            thresholds, and
#                                            THIS script's miri-gate verdicts)
#      + scripts/test-deno-free.sh        (GATING; the deno-free gate's
#                                            fixtures, on real cargo
#                                            workspaces, offline)
#      + scripts/test-changelog-tools.sh  (GATING; release-local.sh's changelog
#                                            gate block, sliced verbatim and run
#                                            on fixtures, its position above the
#                                            bump and the tag, and
#                                            scripts/changelog-release.sh)
#      + mcp-sidecar-matrix.mjs --self-test (GATING when node is present --
#                                            the release gate's own verdicts:
#                                            whose fault a failed sidecar is,
#                                            which arm gets the node pin, what
#                                            an uncalled row counts as)
#  14. miri aliasing models               (GATING when nightly+miri present,
#                                            SKIPPED with a notice otherwise --
#                                            machine-checks the raw-pointer
#                                            disciplines napi.rs relies on)
#
# Cross-platform coverage moved to the remote legs: scripts/release-local.sh
# gates a release on this script PLUS gate+test+conformance on the tailnet
# Mac and in the linux container in a VM on it (see scripts/build-remote.sh). For an on-demand
# cross-platform sweep outside a release, use scripts/node-compat-measure.sh.
#
# Usage:
#   ./scripts/ci-local.sh              # full gate (steps 1-14)
#   ./scripts/ci-local.sh --fast       # skip conformance + node-suite (8-9); attribution
#                                        (10) is skipped ONLY when Cargo.lock, the
#                                        manifests, about.toml/about.hbs and the
#                                        generated file are unchanged vs origin/main
#   ./scripts/ci-local.sh --no-tests   # skip both cargo test runs (step 4's, and 6).
#                                        Step 12's node tests are not cargo tests
#                                        and still run -- they cost about 3s.
#
# Neither flag skips steps 1 or 11-14; step 14 skips itself when nightly+miri
# is absent, and step 12 skips itself with no node on PATH.
#
# Env:
#   OAM_SKIP_ATTRIBUTION=1   downgrade step 10 to a warning. Step 10 fails CLOSED,
#                            so an offline box (cargo-about resolves some license
#                            texts over the network) cannot push without this.
#   OAM_ALLOW_NODE_MISMATCH=1  let steps 8-9 run against a `node` that is not the
#                            version pinned in .node-version (warns instead of
#                            refusing; xtask conformance honours it too). For an
#                            ad-hoc run only -- the receipts then name the node
#                            that really ran, which is not the parity target.
#   OAM_ALLOW_RUST_MISMATCH=1  let the gate run on a `rustc` that is not the
#                            version pinned in rust-toolchain.toml (warns
#                            instead of refusing). Ad-hoc runs only: clippy
#                            (step 3) then lints with a toolchain the other
#                            legs do not gate on. It does not stand in for a
#                            missing rustc.
#   OAM_TEST_THREADS=1       append `-- --test-threads=1` to every cargo test
#                            run here (steps 4 and 6). Release legs set it so
#                            tests sharing process-global state cannot race;
#                            the default stays parallel, which is the daily
#                            run that surfaces that interference.
#   OAM_SCRIPT_TESTS_RETRY=0 do not run step 13's script suite a second time
#                            when the first run fails (default: one re-run, so
#                            a case that flakes under load does not end a
#                            release; a real failure fails both runs). Both
#                            runs' output is kept under target/ci-local/.
#   OAM_E2E_ALLOW_FOREIGN_ANCESTORS=1
#                            run the e2e targets even when a foreign project
#                            file (`package.json`, `package-lock.json`,
#                            `node_modules`, `tsconfig.json`, `jsconfig.json`)
#                            sits above their temp run directory, where oam's
#                            upward lookups would find it. Default: the targets
#                            REFUSE, naming the file (see
#                            crates/oam_cli/tests/temp_guard.rs). For a host
#                            whose temp dir genuinely sits inside a project.
#   OAM_CI_FRESH=1           run every step: clear the step ledger first. By
#                            default a step that already passed on EXACTLY this
#                            tree -- HEAD, the working tree with its untracked
#                            files, rustc -V, cargo -V, the cargo environment
#                            (RUSTFLAGS, CARGO_ENCODED_RUSTFLAGS,
#                            CARGO_BUILD_RUSTFLAGS, CARGO_TARGET_DIR) and the
#                            two flags above all unchanged; for step 14 the
#                            nightly toolchain too -- is skipped with a notice,
#                            so a re-run after one late step failed goes
#                            straight back to that step. The ledger is
#                            target/ci-local/passed (scripts/lib/ci-ledger.sh);
#                            step 5 always runs, see its comment.
#
# The step ledger exists because this file is release-local.sh's local gate
# and takes about seventy minutes: when step 13 failed on a flake on
# 2026-10-04, the fix was to run all fourteen steps again to reach it. A step
# is recorded only when it actually RAN and passed -- never from a warn or
# self-skip path -- and only when the tree it ran on is still the tree on
# disk as it finishes: the key is re-read at the mark, so a step whose own
# run rewrote a tracked file (8 and 9 stamp the conformance receipts) or that
# overlapped an edit in the checkout is left unrecorded and runs again next
# time. A failed step exits before anything is recorded. The ledger is
# per-box, per-checkout state under target/, which is gitignored: it cannot
# dirty the release preflight's clean-tree check, and it is outside its own
# key by the same rule.
#
# Install as a pre-push hook (so you can't push without it passing). A
# wrapper, NOT `ln -s`: MSYS/Git Bash `ln -s` silently COPIES the file, and
# a copy goes stale the next time this script changes:
#   printf '#!/bin/sh\nexec bash scripts/ci-local.sh\n' > .git/hooks/pre-push
#   chmod +x .git/hooks/pre-push
# =============================================================================

set -e
set -o pipefail

# Run from repo root regardless of how this script is invoked (direct call,
# symlinked .git/hooks/pre-push, etc.). $0 under a symlinked hook resolves
# to the hook path, not the script -- git rev-parse is the robust answer.
cd "$(git rev-parse --show-toplevel)"

SKIP_TESTS=0
FAST=0
for arg in "$@"; do
  case "$arg" in
    --no-tests) SKIP_TESTS=1 ;;
    --fast) FAST=1 ;;
    -h|--help)
      # Print the leading comment block (after the shebang) with the `# `
      # prefix stripped. Stops at the first non-comment line.
      awk 'NR==1{next} !/^#/{exit} {sub(/^# ?/, ""); print}' "$0"
      exit 0
      ;;
    -*)
      # A mistyped flag must not fall through to the full gate (or to a gate
      # other than the one asked for). Exit 2: nothing ran.
      echo "ci-local.sh: unknown argument: $arg (want --no-tests, --fast, --help)" >&2
      exit 2
      ;;
    *)
      # git hands a pre-push hook two positional arguments (remote name and
      # URL), and a hook that IS this script rather than the wrapper above
      # receives them. Tolerated under that name only.
      case "${0##*/}" in
        pre-push) ;;
        *)
          echo "ci-local.sh: unknown argument: $arg (want --no-tests, --fast, --help)" >&2
          exit 2
          ;;
      esac
      ;;
  esac
done

RED='\033[0;31m'; GRN='\033[0;32m'; YEL='\033[1;33m'; CYA='\033[0;36m'; NC='\033[0m'
say() { echo -e "${CYA}=== $* ===${NC}"; }
ok()  { echo -e "${GRN}  [ok]${NC} $*"; }
warn(){ echo -e "${YEL}  [warn]${NC} $*" >&2; }
ko()  { echo -e "${RED}  [fail]${NC} $*" >&2; exit 1; }

# A build output cannot be replaced while a process is mid-launch from it, and
# oam leaves detached self-spawned daemons behind that keep re-entering that
# window (mechanism + measurements in the lib's header).
# shellcheck source=lib/build-locks.sh
. scripts/lib/build-locks.sh

# The V8 prebuilt's content pins (why in the lib's header): before the first
# cargo step, every asset this host's build fetches is downloaded from the
# YawLabs/oam_v8 release and kept only if it matches .cargo/rusty_v8-assets.sha256;
# after the build, the lib it linked and the binding it compiled are hashed
# against the same file. A pre-set RUSTY_V8_MIRROR / RUSTY_V8_ARCHIVE /
# V8_FROM_SOURCE fails both.
# shellcheck source=lib/v8-mirror.sh
. scripts/lib/v8-mirror.sh

# Windows CRT-linkage gate, asserted alongside the smoke step below: a released
# oam.exe must carry the CRT statically or it cannot start without the VC++
# redistributable (rationale + method in the lib's header).
# shellcheck source=lib/crt-linkage.sh
. scripts/lib/crt-linkage.sh

# The deno-free gate (step 11): what is left of Deno in the build graph --
# Deno-owned crates in the locked graph, Deno-origin URLs a build or script can
# fetch, build scripts that run deno. Its mode is the committed deno-free.mode,
# never an environment variable (why in the lib's header).
# shellcheck source=lib/deno-free.sh
. scripts/lib/deno-free.sh

# Step 14's pass/fail decision, extracted so scripts/test-scripts.sh can drive
# it with captured miri output on boxes that have no nightly toolchain (which
# is most of them). Rationale for every verdict is in the lib's header.
# shellcheck source=lib/miri-gate.sh
. scripts/lib/miri-gate.sh

# Step 10's inputs, comparison and --fast skip rule, shared with
# release-local.sh's preflight reconcile and driven by scripts/test-scripts.sh.
# shellcheck source=lib/attribution.sh
. scripts/lib/attribution.sh

# The pinned Node oracle (.node-version): the parse and the verdict the
# preflight below makes, shared with the remote legs' provisioning.
# shellcheck source=lib/node-pin.sh
. scripts/lib/node-pin.sh

# The pinned Rust toolchain (rust-toolchain.toml): the parse and the same
# verdict, shared with the remote legs' prep and the release preflight. The
# gate IS clippy, and clippy's lint set moves between versions -- the exact
# pin is what keeps every leg gating on the same one.
# shellcheck source=lib/rust-pin.sh
. scripts/lib/rust-pin.sh

# The step ledger: which steps already passed on exactly this tree. The key's
# rationale and the atomic-mark shape are in the lib's header; the wiring is
# the block after the EXIT trap below.
# shellcheck source=lib/ci-ledger.sh
. scripts/lib/ci-ledger.sh

# Leftovers under target/debug are, by definition, orphans of an earlier run:
# nothing a human uses long-term runs out of the debug tree. Clearing them
# before a step that relinks is what keeps LNK1104 from surfacing at the worst
# possible moment (mid-release). Scoped to target/debug BY PATH, so a live
# `target/release/oam.exe` typed-cli session is out of reach by construction.
#
# DEBUG_DIR is that tree wherever cargo actually builds it: cargo honours
# CARGO_TARGET_DIR, so a hardcoded ./target/debug would have steps 4-7 clear,
# park, smoke and CRT-check a binary step 5 never wrote (missing, or stale from
# an earlier build). Same rule as xtask's ensure_oam_built: unset or empty
# means target/, a relative value resolves against the repo root (this
# script's cwd). Absolute, because oam_kill_under matches on image paths.
case "${CARGO_TARGET_DIR:-}" in
  "") DEBUG_DIR="$PWD/target/debug" ;;
  /* | [A-Za-z]:[/\\]*) DEBUG_DIR="${CARGO_TARGET_DIR%/}/debug" ;;
  *) DEBUG_DIR="$PWD/${CARGO_TARGET_DIR%/}/debug" ;;
esac
# The binary step 5 builds, by its real name. On Windows that is oam.exe, and
# the extensionless "$DEBUG_DIR/oam" is NOT a synonym for it: Git Bash only
# falls back to oam.exe when no file named `oam` exists, and a WSL build run
# against this same checkout (no CARGO_TARGET_DIR) drops a Linux ELF at
# target/debug/oam. Step 7 then ran that ELF and died "cannot execute binary
# file" (2026-11-24, v0.21.2 gate). Naming the suffix makes the stray inert.
case "$(uname -s 2>/dev/null || echo unknown)" in
  MINGW* | MSYS* | CYGWIN*) OAM_DEBUG_BIN="$DEBUG_DIR/oam.exe" ;;
  *) OAM_DEBUG_BIN="$DEBUG_DIR/oam" ;;
esac
clear_debug_holders() {
  oam_kill_under "$DEBUG_DIR"
  oam_reap_bin "$DEBUG_DIR" oam_cli
}

# Fallback for a holder the kill could not reach (elevated process, AV handle):
# renaming works where deleting does not. Parking the link-stage file is NOT
# free, though: deleting it dirties cargo's bin-unit fingerprint, so
# the next build relinks the binary even on an otherwise-fresh tree (measured
# ~7.6s vs a 0.68s no-op in debug; the release scripts pay more). That cost is
# accepted -- a locked binary fails the link outright, which is worse than a
# relink.
#
# EVERY path gets parked: cargo's link writes the stage file FIRST and only
# promotes it to debug/oam.exe on success, so the LNK1104 deny window lands
# on the stage file. An orphan test binary (a previous run's `cargo test`
# left mapped) is the usual holder there -- same deny window, same fix. The
# stage is deps/oam.exe on a tree cargo <= 1.99 built and
# build/oam_cli/<hash>/out/oam.exe since cargo 1.100 (cargo#17354);
# oam_park_bin (scripts/lib/build-locks.sh) covers both.
#
# Called by every step that LINKS the oam binary, which is more than the plain
# build: `cargo test -p oam_cli` builds the package's bin targets too, so the
# feature-off step hits the same deny window.
park_link_targets() {
  local hint="find the holder with: Get-CimInstance Win32_Process | Where-Object { \$_.ExecutablePath -like '*target*' } | Select-Object ProcessId,ExecutablePath"
  local held
  held="$(oam_park_bin "$DEBUG_DIR" oam_cli oam.exe)" \
    || ko "$held is locked and could not be parked -- $hint"
}

# `cargo test` args, appended to every invocation: release legs set
# OAM_TEST_THREADS=1 so their run is deterministic -- tests sharing
# process-global state (see CONTRIBUTING.md, "Tests touching process-global
# state") race only under parallel threads, and a release must not die on a
# flake a re-run might not repeat. This script default stays PARALLEL: step 6's
# parallel run is the daily loop that surfaces exactly that interference class.
# A caller-named `--test-threads` already beats the env var, so an explicit
# choice wins over this default either way.
test_thread_args() {
  if [ "${OAM_TEST_THREADS:-}" = "1" ]; then printf '%s\n' -- --test-threads=1; fi
}

# ci.yml bounded a hung test at 15 min (the deadlocked/lingering test class).
# Git Bash ships coreutils timeout; macOS needs brew coreutils (gtimeout) --
# unbounded as the last resort.
#
# -k 30 matters as much as the ceiling: plain `timeout` TERMs CARGO only. The
# test binaries cargo already launched, and the detached daemons THOSE spawned,
# sit in other process groups and survive -- which is how one hung run poisons
# the NEXT run's link step. KILL after 30s, then reap by image path at the call
# site, whatever the outcome was.
bounded_cargo_test() {
  local st=0
  if command -v timeout >/dev/null 2>&1; then
    timeout -k 30 900 cargo test "$@" || st=$?
  elif command -v gtimeout >/dev/null 2>&1; then
    gtimeout -k 30 900 cargo test "$@" || st=$?
  else
    cargo test "$@" || st=$?
  fi
  return "$st"
}

# ONE EXIT trap for the whole script: a second `trap ... EXIT` silently REPLACES
# the first, so every temp path registers here instead of installing its own.
CLEANUP_PATHS=()
cleanup() {
  if [ ${#CLEANUP_PATHS[@]} -gt 0 ]; then rm -rf "${CLEANUP_PATHS[@]}"; fi
  return 0
}
trap cleanup EXIT

# --- the step ledger -----------------------------------------------------------
# Every gating step but 5 asks step_done_earlier first and calls step_passed
# as the last statement of its body. The key is computed here, once, RE-READ
# when a step finishes (the mark is written only when the key is still the
# one the step was asked under), and RE-READ again after every step that may
# rewrite a tracked file (8 and 9: xtask stamps the conformance receipts when
# the results moved) -- mutable state is re-read at step boundaries, never
# cached across one that can change it. A step whose run changed the tree, or
# overlapped an edit to it, is therefore never recorded under the tree it
# started on: a skip is a claim about THIS tree, and that is the only claim
# the ledger makes.
CI_LEDGER_DIR="target/ci-local/passed"
# Validated before anything runs: a mistyped value must not be read as "fresh"
# or as "not fresh" by accident.
case "${OAM_CI_FRESH:-}" in
  ""|0) ;;
  1) ci_ledger_clear "$CI_LEDGER_DIR"
     ok "OAM_CI_FRESH=1 -- step ledger cleared, every step runs" ;;
  *) ko "OAM_CI_FRESH must be unset, 0 or 1 (got '$OAM_CI_FRESH')" ;;
esac
CI_KEY_FLAGS=""
[ "$FAST" -eq 0 ]       || CI_KEY_FLAGS="--fast"
[ "$SKIP_TESTS" -eq 0 ] || CI_KEY_FLAGS="$CI_KEY_FLAGS --no-tests"
# step_key [input]... -- the key for the tree, toolchain and cargo environment
# as they stand, under this run's flags, plus any input a step measures on its
# own (step 14 passes the nightly toolchain it runs on). About half a second
# warm, so it is read at every step boundary rather than cached.
step_key() {
  # Unquoted on purpose: the flags are separate arguments to the key.
  # shellcheck disable=SC2086
  ci_ledger_key $CI_KEY_FLAGS "$@"
}
CI_KEY="$(step_key)" || ko "cannot key the step ledger (reason above)"
STEP_KEY=""
STEPS_RAN=0; STEPS_SKIPPED=0
# step_done_earlier <step-id> [input]... -- 0, with a notice, when the ledger
# holds a pass for this step under its key; 1 otherwise. The key is CI_KEY, or
# with inputs a key read now that folds them in; either way it is kept in
# STEP_KEY for step_passed to check against. A step is not counted as run
# here: a body may still take a warn/self-skip path that checks nothing, and
# only step_passed knows it did not.
step_done_earlier() {
  local step="$1"; shift
  if [ $# -eq 0 ]; then STEP_KEY="$CI_KEY"
  else STEP_KEY="$(step_key "$@")" || ko "cannot key the step ledger for $step (reason above)"; fi
  if ci_ledger_passed "$CI_LEDGER_DIR" "$STEP_KEY" "$step"; then
    STEPS_SKIPPED=$((STEPS_SKIPPED + 1))
    ok "$step -- passed earlier on this exact tree ($CI_LEDGER_DIR), skipped; OAM_CI_FRESH=1 runs it again"
    return 0
  fi
  return 1
}
# step_passed <step-id> [input]... -- the LAST statement of a step's body, with
# the same inputs its ask was given: every failure above it is a ko, which
# exits, so reaching it is the pass, and the step is counted as run. The key
# is re-read HERE, and the pass is recorded only when it is still the key the
# step was asked under: a step that rewrote a tracked file (8 and 9 stamp the
# receipts) or overlapped an edit in this shared checkout ran on a tree that
# is no longer the one on disk, and a mark under the old key would skip it on
# a re-run of a tree it never passed on (a revert, or the release restoring
# the committed receipts, brings exactly that tree back). Not recording is a
# warning, not a failure -- the gate passed; only the memo of it is withheld,
# and the next run on whichever tree it finds runs the step again.
step_passed() {
  local step="$1" now; shift
  STEPS_RAN=$((STEPS_RAN + 1))
  now="$(step_key "$@")" \
    || { warn "could not re-key the step ledger after $step (reason above) -- not recorded; a re-run will run it again"; return 0; }
  if [ "$now" != "$STEP_KEY" ]; then
    warn "the tree changed while $step ran -- its pass is not recorded, because a skip must describe the tree it is read on; a re-run will run it again"
    return 0
  fi
  ci_ledger_mark "$CI_LEDGER_DIR" "$STEP_KEY" "$step" \
    || warn "could not record $step in $CI_LEDGER_DIR -- a re-run will run it again"
}
# rekey_after <what> -- re-read the key after a step that may have rewritten a
# tracked file, so the steps that follow are asked and recorded under the tree
# as it is now. A changed key is announced: the step that changed it was not
# recorded (step_passed saw the change), and the steps recorded before it are
# keyed to a tree that no longer exists on disk.
rekey_after() {
  local new
  new="$(step_key)" || ko "cannot re-key the step ledger after $1 (reason above)"
  if [ "$new" != "$CI_KEY" ]; then
    echo "  tree changed during $1 -- the remaining steps are keyed to the tree as it is now; a re-run runs the earlier steps again"
    CI_KEY="$new"
  fi
}

# Preflight, not a numbered step: the conformance oracle must be EXACTLY the
# Node pinned in .node-version. xtask conformance refuses any other node too,
# but it only runs at step 8 -- after the build, both test runs and the smoke
# -- so a box with the wrong node would learn it ten minutes in. Checked here
# it fails in a second. --fast skips steps 8-9, the only consumers, so it skips
# this with them. Like the remote legs (scripts/build-remote.sh), this box
# PROVISIONS the pinned Node (sha256-verified, from nodejs.org, cached under
# $OAM_NODE_CACHE) and puts it first on PATH, rather than trusting whatever
# `node` the PATH holds: a package manager auto-updating the system Node (scoop
# moved nodejs22 22.22.2 -> 22.23.5 under the v0.21.0 release) must not be able
# to fail a release. OAM_ALLOW_NODE_MISMATCH=1 skips the provisioning and keeps
# the PATH node, with the warning below. A failed provision (offline box) falls
# through to the PATH verdict, so a box that already carries the pin still runs.
node_oracle_preflight() {
  local pinned found verdict
  pinned="$(node_pin_read .)" || ko "cannot read the pinned Node version (reason above)"
  if [ "${OAM_ALLOW_NODE_MISMATCH:-0}" != "1" ]; then
    if node_pin_use .; then
      ok "provisioned the pinned node v$pinned at $(command -v node)"
    else
      warn "could not provision the pinned node v$pinned (reason above) -- checking the node already on PATH"
    fi
  fi
  found="$(node --version 2>/dev/null || true)"
  verdict="$(node_pin_verdict "$pinned" "$found" "${OAM_ALLOW_NODE_MISMATCH:-0}" || true)"
  case "$verdict" in
    pinned)
      ok "node $found on PATH is the pinned oracle (.node-version)" ;;
    mismatch-allowed)
      warn "node on PATH is $found, NOT the pinned v$pinned -- continuing because OAM_ALLOW_NODE_MISMATCH=1; conformance receipts from this run do not describe the parity target" ;;
    absent-allowed)
      warn "no node on PATH (pinned: v$pinned) -- OAM_ALLOW_NODE_MISMATCH=1 does not make step 8 runnable without one" ;;
    mismatch)
      ko "node on PATH is $found ($(command -v node)), but .node-version pins v$pinned -- the conformance oracle must be exactly that Node. Install v$pinned and put it first on PATH, or set OAM_ALLOW_NODE_MISMATCH=1 for an ad-hoc run (or use --fast, which skips conformance)." ;;
    *)
      ko "no node on PATH, and conformance (step 8) needs exactly v$pinned (.node-version) -- install it, or use --fast, which skips conformance." ;;
  esac
}
if [ "$FAST" -eq 0 ]; then
  say "Preflight: pinned Node oracle"
  node_oracle_preflight
fi

# Preflight, not a numbered step: the gate IS clippy, and clippy's lint set
# moves between rustc versions -- run it on exactly the pinned toolchain or
# not at all. The v0.18.1 release lost its linux leg to exactly this: channel
# = "stable" resolved to 1.96 here and 1.97 on the builder, and the builder's
# newer clippy linted a line this box's gate had never seen. Not under --fast,
# because clippy (step 3) is not either. The remote legs assert the same pin
# in remote_prep (scripts/build-remote.sh); release-local.sh asserts it on the
# release box before its slow half.
rust_oracle_preflight() {
  local pinned found verdict
  pinned="$(rust_pin_read .)" || ko "cannot read the pinned Rust toolchain version (reason above)"
  found="$(rustc --version 2>/dev/null | awk '{print $2}' || true)"
  verdict="$(rust_pin_verdict "$pinned" "$found" "${OAM_ALLOW_RUST_MISMATCH:-0}" || true)"
  case "$verdict" in
    pinned)
      ok "rustc $found on PATH is the pinned toolchain (rust-toolchain.toml)" ;;
    mismatch-allowed)
      warn "rustc on PATH is $found, NOT the pinned $pinned -- continuing because OAM_ALLOW_RUST_MISMATCH=1; this run does not gate on the toolchain the other legs gate on" ;;
    absent-allowed)
      ko "no rustc on PATH, and clippy (step 3) needs exactly $pinned (rust-toolchain.toml) -- OAM_ALLOW_RUST_MISMATCH=1 does not build anything. Run 'rustup toolchain install' in the repo root." ;;
    mismatch)
      ko "rustc on PATH is $found ($(command -v rustc)), but rust-toolchain.toml pins $pinned -- 'rustup toolchain install' in the repo root should have made it first on PATH. The gate must run on exactly the pinned toolchain, or the legs lint with different clippy versions." ;;
    *)
      ko "no rustc on PATH, and clippy (step 3) needs exactly $pinned (rust-toolchain.toml) -- run 'rustup toolchain install' in the repo root." ;;
  esac
}
rust_oracle_preflight

# Before ANY cargo step: on Windows, cargo can check out the oam_v8 git
# dependency only with core.longpaths (lib/v8-mirror.sh, v8_git_longpaths).
# Without it the first build dies in cargo's checkout with an error that
# names neither the setting nor the fix.
if ! v8_git_longpaths >/dev/null; then
  ko "git core.longpaths is not true for cargo on this Windows host -- the oam_v8 git checkout holds paths past MAX_PATH. Fix: git config --global core.longpaths true"
fi

# Before ANY cargo step (fmt runs no build script, but clippy at step 3 runs
# v8's): put the verified prebuilt where v8's build.rs takes it from, so no
# build in this run downloads a lib or binding nobody hashed (lib/v8-mirror.sh).
# Not ledger-skipped: a cached seed costs one hash per asset, and the ledger
# key cannot see $CARGO_HOME.
V8_LOCKED="$(v8_locked_version)" || ko "could not read the locked v8 version from Cargo.lock"
V8_HOST_TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
[ -n "$V8_HOST_TRIPLE" ] || ko "could not read the host triple from 'rustc -vV'"
if ! v8_seed_verified "$V8_LOCKED" "$V8_HOST_TRIPLE"; then
  ko "the V8 prebuilt for $V8_HOST_TRIPLE could not be verified against .cargo/rusty_v8-assets.sha256 (reason above) -- nothing unverified was kept"
fi

say "1/14 Control bytes (raw C0 in tracked text)"
# FIRST because it is the cheapest gate in the file (~1s over 859 tracked
# files) and because a finding here invalidates everything after it: a raw
# control byte in a source file is a corrupt payload, not a style question,
# and there is no point spending ten minutes on cargo build to compile it.
#
# Nothing else in this script can see it. A NUL inside a string literal is
# semantically valid, so fmt, clippy, the build and the tests all pass with it
# present -- and `git diff` reports the file as "Binary file ... matches" with
# no hunks, so it is unreviewable rather than merely easy to miss. Five literal
# NULs reached main in a sibling repo (YawLabs/mcp, b365955) exactly that way.
# Relative, because the cd near the top already moved to the repo root. A "$REPO_ROOT/..."
# spelling would expand to "/scripts/..." here -- this script defines no such
# variable and does not run under `set -u` (only -e and pipefail, above), so
# the undefined name expands to empty without a word.
# Exit code 2 is "the gate could not RUN" (no node on PATH), which is a
# different fact from "the gate found something" and must not be reported as
# the latter -- a scanner that cannot run is the false-clean shape this whole
# step exists to guard, and mislabelling it sends the reader looking for a
# control byte that does not exist. It is a WARN rather than a hard fail so
# that a Rust-only box without node can still run the other thirteen steps;
# node is already a soft dependency here (step 12 skips itself without it).
if ! step_done_earlier 01-control-bytes; then
  set +e
  bash scripts/check-control-bytes.sh
  control_rc=$?
  set -e
  case "$control_rc" in
    0) ok "no raw control bytes"; step_passed 01-control-bytes ;;
    # Not recorded: a scan that could not run is not a pass, so the next run
    # tries it again (it costs a second).
    2) warn "control-byte scan could not run (needs node on PATH) -- NOT a clean result" ;;
    *) ko "raw control bytes above -- see the fix line in the report" ;;
  esac
fi

say "2/14 Format (cargo fmt --check)"
if ! step_done_earlier 02-fmt; then
  if cargo fmt --all --check; then
    ok "fmt clean"
  else
    ko "fmt diffs above -- run 'cargo fmt --all' and re-stage"
  fi
  step_passed 02-fmt
fi

say "3/14 Clippy (-D warnings, --all-features)"
# -D warnings via clippy args, NOT RUSTFLAGS: a global RUSTFLAGS would
# fingerprint-poison the cargo cache against the plain build/test steps.
#
# --all-features is kept for step 11. The unsafe-budget scanner is LEXICAL --
# it counts every `unsafe` under src/ and tests/ whether or not the current
# feature set compiles it -- so a feature-gated unsafe block would count toward
# a crate's ceiling while never being seen by undocumented_unsafe_blocks =
# deny, i.e. the ratchet would gate code the safety lint never checked. The
# workspace has exactly one feature today (napi, already default), so this is
# currently a no-op; it stays so the next feature does not reopen that gap.
# (The ConPTY e2e used to be the live case, behind a conpty-e2e feature. Since
# YawLabs/oam#109 it is crates/oam_cli/tests/conpty.rs, cfg(windows) and
# always on, so a Windows run lints it like any other test.)
if ! step_done_earlier 03-clippy; then
  if cargo clippy --workspace --all-targets --all-features -- -D warnings; then
    ok "clippy clean (all features)"
  else
    ko "clippy warnings above"
  fi
  step_passed 03-clippy
fi

say "4/14 Feature-off configuration (--no-default-features)"
# GATING. `napi` is a DEFAULT feature of both oam_engine and oam_cli, so every
# other step in this file compiles exactly one of the two configurations the
# repo ships. The other one -- napi off, which drops the whole of src/napi.rs
# and the 132-symbol exported ABI, and makes a `.node` require() throw
# OAM-NATIVE0002 instead of reaching a gated dlopen path -- was verified BY HAND
# once when it landed (#90) and then had no coverage of any kind: the string
# `no-default-features` appeared nowhere in scripts/, crates/*/tests/, or CI.
# A `#[cfg(feature = "napi")]` boundary that stops compiling is invisible until
# someone builds that way on purpose, which is to say: at a release.
#
# Runs HERE, before the default build, on purpose. `cargo test -p oam_cli`
# builds the package's bin targets, so this step leaves target/debug/oam.exe
# holding a napi-LESS binary; step 5's `cargo build --workspace` relinks it with
# default features immediately after. Ordering it later would hand the smoke,
# conformance and node-suite steps the wrong binary, or leave one behind for
# the developer after a green run.
#
# Scoped to the two crates that HAVE the feature. `--no-default-features` across
# the whole workspace would also strip unrelated third-party defaults, which
# tests a configuration nobody ships.
if ! step_done_earlier 04-feature-off; then
  clear_debug_holders
  park_link_targets
  if cargo build -p oam_cli -p oam_engine --no-default-features; then
    ok "napi-off build links"
  else
    ko "the --no-default-features build failed -- a #[cfg(feature = \"napi\")] boundary has rotted"
  fi
  if cargo clippy -p oam_cli -p oam_engine --no-default-features --all-targets -- -D warnings; then
    ok "napi-off clippy clean"
  else
    ko "clippy warnings in the --no-default-features configuration (above)"
  fi
  if [ "$SKIP_TESTS" -eq 0 ]; then
    nodefault_status=0
    # shellcheck disable=SC2046  # word-splitting of the empty default is intended
    bounded_cargo_test -p oam_cli -p oam_engine --no-default-features $(test_thread_args) || nodefault_status=$?
    clear_debug_holders
    [ "$nodefault_status" -eq 0 ] \
      || ko "napi-off tests failed (status $nodefault_status -- 124 means it hit the 15-min hang ceiling)"
    ok "napi-off tests passed"
  else
    warn "napi-off tests SKIPPED (--no-tests) -- build + clippy still ran"
  fi
  # Recorded under --no-tests too: --no-tests is part of the key, so that pass
  # is only ever reused by another --no-tests run.
  step_passed 04-feature-off
fi

say "5/14 Build (cargo build --workspace)"
# The one step the ledger never skips, and not because it is expensive: on an
# unchanged tree cargo has nothing to do and this is a sub-second no-op. Running
# it is what GUARANTEES that target/debug/oam is the default-feature binary
# steps 7-9 execute. Step 4 leaves a napi-LESS one behind whenever it runs, and
# a `cargo build --no-default-features` by hand between two gate runs does the
# same -- and the ledger cannot see either, because target/ is outside its key
# on purpose (it is ignored, and the ledger itself lives there). So the only
# honest answer is to let cargo re-check the tree every time; the linker-
# diagnostics scan below rides along, since a no-op build emits none.
STEPS_RAN=$((STEPS_RAN + 1))
clear_debug_holders
park_link_targets
# Captured, not streamed straight through. rustc surfaces linker diagnostics --
# LNK4098 "defaultlib 'libcmt.lib' conflicts", the two-CRT bug that
# .cargo/config.toml exists to prevent -- through the linker_messages lint,
# which is a WARNING: cargo still exits 0. Clippy cannot see them either, since
# checking never links. So nothing here would fail if that regression came back;
# it would surface as two more lines in a wall of build output and ship.
#
# The pattern is deliberately broad (any LNK#### or rustc linker-message line)
# rather than LNK4098 alone: a full relink of this workspace emits ZERO linker
# diagnostics today, so anything at all is new signal. If a future toolchain
# starts emitting something genuinely benign -- LNK4099 "PDB not found" against
# a prebuilt lib is the usual candidate -- narrow it THEN, with a note saying
# which warning was judged benign and why.
BUILD_LOG="$(mktemp)"
CLEANUP_PATHS+=("$BUILD_LOG")
if cargo build --workspace 2>&1 | tee "$BUILD_LOG"; then
  ok "build ok"
else
  ko "build failed"
fi
if linker_msgs="$(grep -nE 'LNK[0-9]{4}|linker (stdout|stderr):' "$BUILD_LOG")"; then
  echo "$linker_msgs" >&2
  ko "linker diagnostics during the build (above) -- a defaultlib conflict means two CRTs in one binary; see the crt-static block in .cargo/config.toml"
else
  ok "no linker diagnostics"
fi
# The bytes this step linked, for the profile it built (debug only; a release
# lib left by an older build says nothing about this one). The seed above
# covers what this run fetched; this covers a lib already in target/ from an
# earlier download, which v8's build.rs never fetches again while its receipt
# names the same URL. The `!` catches the assert's 1, so this stays safe under
# set -e.
if ! assert_v8_linked_digests "$V8_LOCKED" "$DEBUG_DIR"; then
  ko "the V8 static lib or binding this build linked does not match .cargo/rusty_v8-assets.sha256 (reason above) -- delete $DEBUG_DIR/build/gn_out and rebuild; if it fails again, the YawLabs/oam_v8 release or the oam_v8 git checkout under \$CARGO_HOME/git is serving bytes that were never pinned"
fi

if [ "$SKIP_TESTS" -eq 0 ]; then
  say "6/14 Tests (cargo test --workspace)"
  if ! step_done_earlier 06-tests; then
    # ci.yml installed tsgo per matrix leg (continue-on-error); locally just
    # surface the gap -- the oam-check differential tests self-skip without it.
    command -v tsgo >/dev/null 2>&1 \
      || warn "tsgo not on PATH -- oam-check tests will self-skip (npm install -g @typescript/native-preview)"
    # The http_server_wire flood tests dial ~300 sockets at once, above a stock
    # POSIX soft limit (macOS ships 256), and skip themselves when the harness
    # would be the one to run out. A no-op on Windows, which has no such limit.
    ulimit -n 4096 2>/dev/null || ulimit -n "$(ulimit -Hn)" 2>/dev/null || true
    # The harnesses cargo is about to relink are exactly the images a previous
    # run's orphans are still executing.
    clear_debug_holders
    test_status=0
    # shellcheck disable=SC2046  # word-splitting of the empty default is intended
    bounded_cargo_test --workspace $(test_thread_args) || test_status=$?
    # Unconditional, and BEFORE the failure exit: a failed or timed-out run leaks
    # more orphans than a clean one, and the smoke step below executes
    # target/debug/oam.
    clear_debug_holders
    [ "$test_status" -eq 0 ] \
      || ko "tests failed (status $test_status -- 124 means it hit the 15-min hang ceiling)"
    ok "tests passed"
    step_passed 06-tests
  fi
else
  say "6/14 Tests SKIPPED (--no-tests)"
fi

say "7/14 Smoke (oam run)"
# Skippable: it reads $OAM_DEBUG_BIN, which step 5 has just re-checked with
# cargo on this same tree, and writes nothing a later step reads.
if ! step_done_earlier 07-smoke; then
  SMOKE_DIR="$(mktemp -d)"
  CLEANUP_PATHS+=("$SMOKE_DIR")
  echo "console.log('ci smoke', 6 * 7)" > "$SMOKE_DIR/smoke.js"
  # Guarded capture (a crash inside $() under set -e dies without a message)
  # + ci.yml's 5-min smoke ceiling where a timeout tool exists.
  #
  # OAM_DAEMON_IDLE_MS: without it the type-check daemon this run may spawn idles
  # for THIRTY MINUTES (crates/oam_ts/src/daemon.rs), detached, holding
  # target/debug/oam.exe -- long enough to break the next gate's link step. The
  # e2e suite already pins 45s for the same reason; the smoke step never needs a
  # warm daemon at all.
  if command -v timeout >/dev/null 2>&1; then
    out=$(OAM_DAEMON_IDLE_MS=1500 timeout 300 "$OAM_DEBUG_BIN" run "$SMOKE_DIR/smoke.js") || ko "smoke run failed (crash or 5-min hang)"
  else
    out=$(OAM_DAEMON_IDLE_MS=1500 "$OAM_DEBUG_BIN" run "$SMOKE_DIR/smoke.js") || ko "smoke run failed (crashed)"
  fi
  if [ "$out" = "ci smoke 42" ]; then
    ok "smoke ok"
  else
    ko "smoke output unexpected: '$out'"
  fi

  # Still step 7: running is necessary but not sufficient. This box has the VC++
  # redistributable (every box with Visual Studio does), so a binary that imports
  # the dynamic CRT smokes green here and dies on a clean end-user machine. Only
  # an import check catches that, and only on the Windows leg -- elsewhere there
  # is no oam.exe to inspect.
  if [ -f "$DEBUG_DIR/oam.exe" ]; then
    # Self-check first. Every bug this checker has had degenerated it toward
    # always-passing, which looks exactly like a clean binary from out here.
    assert_static_crt_canary || ko "CRT-linkage self-check failed -- see above"
    if assert_static_crt "$DEBUG_DIR/oam.exe"; then
      ok "CRT linkage static (no VC++ redist dependency)"
    else
      ko "oam.exe imports the dynamic CRT -- see the diagnostic above"
    fi
    # The other half, and the half that regresses invisibly: oam_engine's build
    # script links V8 to generate the startup snapshot and was the original source
    # of the libcmt.lib LNK4098. Adding --target back to a Windows cargo
    # invocation withholds the crt-static rustflags from host units, which leaves
    # the shipped binary correct and this build script wrong.
    if assert_static_crt_build_script "$DEBUG_DIR" oam_engine; then
      ok "CRT linkage static in the oam_engine build script (links V8)"
    else
      ko "the oam_engine build script imports the dynamic CRT -- see above"
    fi
  fi
  step_passed 07-smoke
fi

# attribution_step [why-under-fast] -- step 10, as a function because BOTH
# branches below call it: the full gate unconditionally, --fast whenever
# scripts/lib/attribution.sh says an input changed. The optional argument is
# the --fast reason, echoed so the log explains a step the flag used to skip.
attribution_step() {
  say "10/14 Attribution (THIRD_PARTY_LICENSES drift)"
  # Skippable: it compares a fresh generate in a temp file against the tracked
  # file and writes nothing into the tree. Recorded only on the real match
  # below -- the two warn paths (no cargo-about, OAM_SKIP_ATTRIBUTION=1) checked
  # nothing, and neither the tool's presence nor that knob is in the key.
  if step_done_earlier 10-attribution; then return 0; fi
  [ -z "$1" ] || echo "  running under --fast: $1"
  # Every released binary statically links ~380 crates, so their notices have to
  # travel with it. Cargo.lock changes silently invalidate the checked-in file;
  # this catches that.
  #
  # Generate to a TEMP file OUTSIDE the repo and diff -- never regenerate in
  # place. The release preflight demands a porcelain-clean tree, so a gate that
  # rewrites (or drops an untracked file next to) a tracked artifact mid-run
  # makes the NEXT release fail its clean-tree check. That is exactly the
  # self-dirtying trap the conformance stamps hit, and it needed a restore step
  # in release-local.sh to dig out of.
  if ! command -v cargo-about >/dev/null 2>&1; then
    warn "cargo-about not installed -- attribution drift unchecked (cargo install cargo-about --locked --features cli)"
  elif [ "${OAM_SKIP_ATTRIBUTION:-}" = "1" ]; then
    warn "OAM_SKIP_ATTRIBUTION=1 -- attribution drift unchecked"
  else
    attr_tmp="$(mktemp)"; CLEANUP_PATHS+=("$attr_tmp")
    attr_err="$(mktemp)"; CLEANUP_PATHS+=("$attr_err")
    if cargo about generate about.hbs -o "$attr_tmp" 2>"$attr_err" >/dev/null; then
      # Compare CR-insensitively. .gitattributes marks this file `-text` so the
      # stored bytes match a fresh generate, but that only holds for checkouts
      # made after that rule landed -- an older clone, or a stray core.autocrlf,
      # would otherwise fail the gate over line endings that carry no meaning.
      # The V8 binding crate must be listed BY NAME in what cargo-about just
      # generated, not only in the committed file (see attribution_lists_crate).
      v8_attr_pkg="$(v8_locked_package)" || v8_attr_pkg=""
      if ! attribution_matches "$attr_tmp" THIRD_PARTY_LICENSES.md; then
        ko "THIRD_PARTY_LICENSES.md is stale -- regenerate with: cargo about generate about.hbs -o THIRD_PARTY_LICENSES.md"
      elif ! attribution_lists_crate "$attr_tmp" "$v8_attr_pkg" "$V8_LOCKED"; then
        ko "cargo about does not list the V8 binding crate '${v8_attr_pkg:-?} $V8_LOCKED' -- its MIT notice would be missing from THIRD_PARTY_LICENSES.md (a publish = false crate is dropped by about.toml's private.ignore)"
      else
        ok "THIRD_PARTY_LICENSES.md matches the dependency graph and lists $v8_attr_pkg $V8_LOCKED"
        step_passed 10-attribution
      fi
    else
      # FAIL CLOSED. A non-zero exit is NOT necessarily infrastructure: an
      # unaccepted or unresolvable license exits 1 too, and that is precisely
      # the compliance violation this gate exists to catch (verified: dropping
      # "ISC" from about.toml's accepted list -- which makes ring's conjunctive
      # "Apache-2.0 AND ISC" unsatisfiable -- exits 1). Treating every non-zero
      # as a warning would wave that through. Offline boxes use the env escape.
      sed 's/^/      /' "$attr_err" >&2
      ko "cargo about generate failed (see above) -- a rejected license fails here too; if this is only network, re-run or set OAM_SKIP_ATTRIBUTION=1"
    fi
  fi
}

if [ "$FAST" -eq 0 ]; then
  say "8/14 Conformance (node-differential gate)"
  # Skippable, with one thing to know: xtask REWRITES the tracked receipts
  # (CONFORMANCE.md, conformance/scorecard.json) when the results moved, and
  # release-local.sh reads them after this gate -- and restores the COMMITTED
  # ones afterwards (restore_gate_artifacts), which puts the tree back to the
  # key this step was asked under. So a pass that rewrote the receipts is NOT
  # recorded: step_passed re-reads the key, sees the rewrite, and withholds
  # the mark; the release's next run finds no pass for the restored tree and
  # measures again, instead of skipping with HEAD's stale receipts on disk
  # and reporting "nothing to land". A pass that left the receipts untouched
  # is recorded, and on that skip they are exactly what the recorded pass
  # left on disk. The rewrite is also why the key is re-read right after: the
  # steps recorded above are keyed to the tree before it, and the steps below
  # must be keyed to the tree after it.
  if ! step_done_earlier 08-conformance; then
    command -v node >/dev/null 2>&1 || ko "conformance needs node on PATH"
    if cargo run -p xtask -- conformance; then
      ok "conformance clean"
    else
      ko "conformance diverged from Node -- see output above / conformance/scorecard.json"
    fi
    step_passed 08-conformance
    rekey_after "step 8 (conformance receipts)"
  fi

  say "9/14 Node-suite (skip-ratchet + pass-floor gate)"
  # Same shape as step 8: CONFORMANCE-NODE.md and
  # conformance/node-suite-scorecard.json are tracked and may be rewritten, so
  # a pass that rewrote them is not recorded, and the key is re-read after.
  if ! step_done_earlier 09-node-suite; then
    if cargo run -p xtask -- node-suite; then
      ok "node-suite gate ok (pass-rate in CONFORMANCE-NODE.md)"
    else
      ko "node-suite gate failed (skip-ratchet or pass-floor violation -- see output above)"
    fi
    step_passed 09-node-suite
    rekey_after "step 9 (node-suite receipts)"
  fi

  attribution_step ""
else
  say "8/14 + 9/14 Conformance + node-suite SKIPPED (--fast)"
  # --fast used to skip step 10 with these two, and that is how stale attribution
  # reached main: a PR that changed Cargo.lock, gated with --fast, and the first
  # gate to notice was the v0.15.0 RELEASE run. Step 10 costs ~50s, all of it
  # cargo-about, and its inputs are a short, known list -- so skip it only when
  # that list is provably unchanged against origin/main (merge-base, so a branch
  # is measured against where it forked, not against everything main gained
  # since). No base at all means run: "cannot prove unchanged" is not
  # "unchanged". The decision is a pure function, tested in test-scripts.sh.
  attr_base="$(git merge-base HEAD origin/main 2>/dev/null || true)"
  attr_changed=""
  if [ -n "$attr_base" ]; then
    attr_changed="$(attribution_changed_paths "$attr_base")"
  fi
  attr_decision="$(attribution_fast_decision "$attr_base" "$attr_changed")"
  case "$attr_decision" in
    run:*)  attribution_step "${attr_decision#run:}" ;;
    skip:*) say "10/14 Attribution SKIPPED (--fast; ${attr_decision#skip:})" ;;
    *)      ko "attribution_fast_decision returned '$attr_decision' -- expected run:<why> or skip:<why>" ;;
  esac
fi

say "11/14 Unsafe budget (bidirectional ratchet -- AI-POLICY.md gate 5) + vendored crates + deno-free"
# GATING. Replaces the old advisory `grep -c unsafe` loop: xtask lexes out the
# noise that grep counted (#[unsafe(...)] attributes, // SAFETY: comments, and
# unsafe extern "C" fn(...) POINTER TYPES) and ratchets the real count. A crate
# above its unsafe_count ceiling -- OR any count strictly BELOW the committed
# baseline (which must be re-blessed) -- fails here. The old documented_count
# FLOOR is retired: it conflicted with clippy's unnecessary_safety_comment, and
# per-site justification is now denied-by-lint on every crate (step 3).
# Baseline: conformance/unsafe-budget.json; regen with
# `cargo run -p xtask -- unsafe-budget --regen`.
if ! step_done_earlier 11-unsafe-budget; then
  if cargo run -p xtask -- unsafe-budget; then
    ok "unsafe budget within ceilings"
  else
    ko "unsafe-budget ratchet violated (see above) -- fix, or re-bless with 'cargo run -p xtask -- unsafe-budget --regen'"
  fi
  # The budget scan walks crates/ and xtask only, and vendor/ is outside the
  # workspace (no fmt, clippy or tests) with no Cargo.lock checksum. So a
  # vendored crate's one gate is this: byte-equal to its checksummed crates.io
  # release plus the committed OAM-PATCH.diff, and warning-free in every feature
  # set OAM-PATCH.features lists. Exit 2 is "could not run" (crate neither in
  # cargo's cache nor downloadable), which is not a clean result.
  set +e
  bash scripts/check-vendor.sh --build
  vendor_rc=$?
  set -e
  case "$vendor_rc" in
    0) ok "vendored crates match their releases plus OAM-PATCH.diff" ;;
    2) ko "vendored-crate check could not run (above) -- NOT a clean result" ;;
    *) ko "vendored crate drifted from its release plus OAM-PATCH.diff, or does not build (above)" ;;
  esac
  # The deno-free gate, in the mode deno-free.mode commits (enforce: any
  # finding fails, and so does an input it could not read). It reads the
  # graph from `cargo metadata --locked`, which needs every LOCKED crate on
  # disk, not just this host's -- a macOS-only crate is never extracted by a
  # Windows build, and an unread crate is an unreadable input, not a clean
  # one. `cargo fetch` extracts every target's packages and is a no-op when
  # they are present. The step's key is the whole tree, so flipping the mode
  # file re-keys this step: a pass recorded under one mode is never replayed
  # under the other.
  cargo fetch --locked >/dev/null || ko "cargo fetch --locked failed -- the deno-free gate needs every locked crate on disk"
  deno_mode="$(deno_free_mode .)" || ko "deno-free.mode is missing or not one of report/enforce (above)"
  if ! deno_free_gate "$deno_mode" .; then
    ko "deno-free gate ($deno_mode): Deno dependencies in the build graph, or an input could not be read (above) -- a real dependency must go; a false positive is a rule fix in scripts/lib/deno-free.sh, reviewed"
  fi
  step_passed 11-unsafe-budget
fi

say "12/14 npm launcher packaging (manifest drift + node --test)"
# GATING, and compiles nothing -- seconds, not minutes.
#
# npm/ ships the `oamjs` launcher and its five per-platform binary packages, and
# until this step NO gate touched the tree. The five test files under npm/test
# ran nowhere; `sync-packages.mjs --check`, which exists precisely to catch a
# manifest left behind by a version bump, was called by neither this script nor
# release-local.sh. `npm/package.json` has declared both as `test` and `check`
# the whole time. So a green run here said nothing at all about the npm channel,
# and the invariant it protects held only by hand -- the exact shape of
# gc-target.sh collecting nothing on Linux while reporting success.
#
# The optionalDependency pins are why this gates rather than warns: the launcher
# pins each binary package EXACTLY (never `^`), because a launcher and its
# binary are one artifact cut from one commit. A launcher published pinning
# 0.13.2 while the binaries went out as 0.14.0 resolves nothing, and npm reports
# that as "optional dependency skipped" -- an error that points at the user's
# install rather than at ours.
#
# `node`, not `npm run`: these ARE npm/package.json's `check` and `test`
# scripts, spelled without the wrapper, because npm's exit cleanup is unreliable
# on win-arm64 (a clean script can still exit 139) and this is a pre-push gate
# whose exit status has to mean something.
#
# `--no-tests` does NOT skip these: it is documented as skipping the two CARGO
# test runs, which are minutes of compilation. This is three seconds.
if ! step_done_earlier 12-npm; then
  if ! command -v node >/dev/null 2>&1; then
    # Not recorded: nothing was checked.
    warn "npm packaging gate SKIPPED -- no node on PATH (the conformance step needs it too, so a full run cannot get this far)"
  else
    ( cd npm && node sync-packages.mjs --check ) \
      || ko "npm/ manifests do not match Cargo.toml (above) -- regenerate with 'node npm/sync-packages.mjs' and commit the result"
    ok "npm/ manifests match the workspace version"
    ( cd npm && node --test "test/*.test.mjs" ) \
      || ko "npm launcher tests failed (above) -- reproduce with: cd npm && node --test \"test/*.test.mjs\""
    ok "npm launcher tests passed"
    step_passed 12-npm
  fi
fi

say "13/14 Scripts (release-orchestration shell tests + changelog tooling + sidecar matrix self-test)"
# GATING, and compiles nothing -- but NOT the ~2s this comment used to claim.
# Measured on win-arm64: ~7m30s for 59 assertions (2026-08-30), then ~4m20s for
# 107 (2026-09-09, after a batch of pure-function cases). The two are not
# comparable as a rate -- box state differs -- but the shape holds: the suite is
# spawn-bound (each case forks a shell), so its cost tracks process-creation
# speed, which on Windows is roughly an order of magnitude worse than on the
# Linux/mac legs, and the run that nearly doubled the assertion count while
# getting FASTER did it by adding cases that spawn nothing. Keep new cases cheap
# and prefer pure-function assertions over fixtures that shell out; a case that
# shells out in a loop dominates the step.
# scripts/ ships the binaries but had no gate of its own until now -- which is
# how gc-target.sh spent its entire life collecting NOTHING on Linux while
# reporting success (mawk interval expressions, a dot-requiring family regex,
# and a `cd ""` no-op, all silent). Runs near the end because it shares no
# state with the compile steps above: a failure here invalidates none of the
# Rust work, and steps 10 and 12 already establish that a compile-free gate can
# sit down here. Add `-v` for per-case output.
# Run twice before failing, with both runs' output kept. The suite is 500+
# spawn-bound cases on a loaded box, and on 2026-10-04 one stubbed read came
# back empty under a release's gate and ended the release an hour in, with
# the output gone with the terminal. A flake passes the second run; a real
# failure fails both. The logs live under target/ci-local/ so a failure can
# be read after the fact -- and so a second-run pass still leaves the first
# run's failures on disk: a case that fails only under load is a bug to file,
# not a pass.
SCRIPTS_LOG_DIR="target/ci-local"
mkdir -p "$SCRIPTS_LOG_DIR"
run_script_tests(){  # <run-number>
  local rc=0
  bash scripts/test-scripts.sh 2>&1 | tee "$SCRIPTS_LOG_DIR/test-scripts-$1.log"
  rc="${PIPESTATUS[0]}"
  return "$rc"
}
# Skippable, and the step this ledger was built for: the suite below is the
# one that flaked. Its logs live under target/ci-local/, beside the ledger and
# outside the key. Recorded as one step, after all three suites.
if ! step_done_earlier 13-scripts; then
  if run_script_tests 1; then
    ok "script tests passed (log: $SCRIPTS_LOG_DIR/test-scripts-1.log)"
  elif [ "${OAM_SCRIPT_TESTS_RETRY:-1}" != "1" ]; then
    ko "script tests failed (see above; log: $SCRIPTS_LOG_DIR/test-scripts-1.log; OAM_SCRIPT_TESTS_RETRY=0, so no second run) -- './scripts/test-scripts.sh -v' for per-case detail"
  else
    warn "script tests failed on the first run -- running the suite once more (a flake passes now; a real failure fails twice; OAM_SCRIPT_TESTS_RETRY=0 skips this)"
    if run_script_tests 2; then
      ok "script tests passed on the second run -- the first run's failures are in $SCRIPTS_LOG_DIR/test-scripts-1.log; a case that fails only under load is a bug to file"
    else
      ko "script tests failed twice (see above; logs: $SCRIPTS_LOG_DIR/test-scripts-1.log and test-scripts-2.log) -- './scripts/test-scripts.sh -v' for per-case detail"
    fi
  fi

  # Still step 13: the deno-free gate's own fixtures -- every finding kind, the
  # comment-vs-command rules, cargo's graph for registry, git and path
  # sources, the unreadable inputs that must fail closed, and the committed
  # mode file. Real `cargo metadata` on throwaway workspaces with their own
  # CARGO_HOME, offline. Its own script beside the lib it covers, as the
  # changelog suite below is. Spawn-bound: 2-6 min on the Windows box.
  if bash scripts/test-deno-free.sh; then
    ok "deno-free gate tests passed"
  else
    ko "deno-free gate tests failed (see above) -- './scripts/test-deno-free.sh -v' for per-case detail"
  fi

  # Still step 13: the changelog tooling. release-local.sh's changelog gate had
  # no test of its own and passed six releases (0.15.1 through 0.16.3) whose
  # notes never left [Unreleased]; the helper that now promotes them shipped
  # claiming a strictness its code did not have. The suite slices the gate block VERBATIM out of
  # release-local.sh (so it tests what the release runs, not a copy), runs it and
  # scripts/changelog-release.sh on fixtures, checks the two agree on one file,
  # and asserts the gate still sits above the auto-bump and the tag -- the order
  # whose violation once left a half-released state. Its own script rather than
  # a group in test-scripts.sh: it belongs beside the two scripts it covers. A
  # release runs it only here, on the Windows box -- the Linux and Mac legs run
  # scripts/build-remote.sh, which calls neither this suite nor this script --
  # but it is kept to bash + POSIX awk so any checkout can run it.
  # Compiles nothing. Spawn-bound like the suite above: ~280 process spawns;
  # measured 2m13s on win-arm64 on a day the box spawned a bare awk in 0.8s
  # (2026-09-21), and 4m18s for 35 assertions on the same box later that day.
  if bash scripts/test-changelog-tools.sh; then
    ok "changelog tooling tests passed"
  else
    ko "changelog tooling tests failed (see above) -- './scripts/test-changelog-tools.sh -v' for per-case detail"
  fi

  # Still step 13: the MCP sidecar matrix's offline self-test. The matrix gates
  # every release (release-local.sh runs it live against the staged binary), and
  # its self-test is what holds the matrix's own verdicts -- whose fault a failed
  # sidecar is, which arm is pinned to node, what an uncalled row counts as. It
  # ran in no gate until this block, so it guarded only when someone ran it by
  # hand, and a verdict mutation that turned an oam regression into a warn passed
  # every release. Offline by construction: no network, npm or oam, and no disk
  # beyond reading its own source; five cases spawn on node's own -e: two
  # stand-in sidecars (one through a detached child that exits by itself), a
  # stand-in install -- a node, and a child of its, under a shell -- that is left
  # to time out and is killed with everything under it, one more that an
  # interrupt of the run kills, and a node handed npm's arguments the way npm is.
  # About ten seconds on an idle box.
  # Skips without node, like step 12 -- a full run cannot get this far without
  # one anyway.
  if ! command -v node >/dev/null 2>&1; then
    # Not recorded: two of the three suites ran, the step did not.
    warn "sidecar matrix self-test SKIPPED -- no node on PATH"
  elif node scripts/mcp-sidecar-matrix.mjs --self-test; then
    ok "sidecar matrix self-test passed"
    step_passed 13-scripts
  else
    ko "sidecar matrix self-test failed (see above) -- reproduce with: node scripts/mcp-sidecar-matrix.mjs --self-test"
  fi
fi

say "14/14 Miri aliasing models (Stacked Borrows check on napi.rs's pointer disciplines)"
# Every aliasing claim in this repo used to be argued, never machine-checked --
# and one candidate napi wrapper design reviewed in 2026-08-26 would have ADDED
# UB while passing every other gate here. oam_aliasing_model closes that.
#
# It cannot be pointed at oam_engine directly: miri cannot execute foreign
# functions (V8), and cargo-miri rejects the argfile cargo uses for a large
# dependency graph on Windows. So the crate has ZERO dependencies and MODELS the
# disciplines -- see its lib.rs for what that does and does not prove.
#
# Two halves, and both matter:
#   - the default tests model the CURRENT design and must PASS, and must have
#     actually RUN -- libtest exits 0 on a run that executed nothing, so an
#     emptied or wholly-#[ignore]d crate would report a clean gate;
#   - the `held_*` tests model shapes that were REAL BUGS, are #[ignore]d, and
#     must still be REJECTED. A harness whose failing cases went quiet reads as
#     coverage while providing none, so the absence of detection is itself a
#     failure here.
#
# Neither half decides anything inline: both hand (status, output) to a verdict
# function in scripts/lib/miri-gate.sh, which test-scripts.sh drives with
# captured miri output on every box -- including the ones with no nightly
# toolchain, where this step never runs at all.
#
# SKIPPED rather than fatal when nightly+miri is absent: it is a large toolchain
# to require of every checkout, and the rest of the gate is unaffected. The skip
# is loud on purpose.
#
# Skippable, under a key of its own: this is the one step that runs on a
# toolchain other than the pinned stable one, so the nightly's `rustc -V` and
# miri's version are added to its key as inputs -- a `rustup update nightly`
# changes what every aliasing verdict means without touching a tracked byte
# or the stable toolchain the shared key measures. Which is why the toolchain
# is checked BEFORE the ledger is asked: the key needs it. The two SKIPPED
# paths are not recorded (nothing ran, and whether nightly+miri is installed
# is not in the key -- install it and the step runs).
#
# The list is captured and matched in the shell, not piped into `grep -q`:
# under pipefail, grep exiting on its first match can fail rustup's remaining
# writes, and that non-zero pipeline would read as "no nightly" and skip a
# gating step.
toolchains="$(rustup toolchain list 2>/dev/null || true)"
case "
$toolchains" in
  *"
nightly"*) have_nightly=1 ;;
  *) have_nightly=0 ;;
esac
if [ "$have_nightly" = "0" ]; then
  warn "miri models SKIPPED -- no nightly toolchain (install: rustup toolchain install nightly --component miri)"
elif ! miri_v="$(cargo +nightly miri --version 2>/dev/null)"; then
  warn "miri models SKIPPED -- nightly present but miri component missing (rustup component add miri --toolchain nightly)"
elif ! nightly_v="$(rustc +nightly -V 2>/dev/null)"; then
  ko "rustc +nightly -V failed although the toolchain is listed -- the nightly install is broken (rustup toolchain install nightly --component miri)"
elif ! step_done_earlier 14-miri "nightly=$nightly_v" "miri=$miri_v"; then
  # tee'd rather than captured: a miri run is minutes long, and swallowing its
  # progress to parse the summary afterwards would trade live feedback for a
  # count. Same shape as the build log above -- tee reads to EOF, so there is
  # no SIGPIPE for pipefail to trip over.
  MIRI_LOG="$(mktemp)"
  CLEANUP_PATHS+=("$MIRI_LOG")
  miri_status=0
  cargo +nightly miri test -p oam_aliasing_model 2>&1 | tee "$MIRI_LOG" || miri_status=$?
  case "$(miri_current_verdict "$miri_status" "$(cat "$MIRI_LOG")")" in
    pass) ok "miri: $OAM_MIRI_CURRENT_MIN+ current-design models ran and passed" ;;
    rejected)
      ko "miri rejected a model of the CURRENT design -- a pointer discipline napi.rs relies on has regressed (output above)" ;;
    not-exercised)
      ko "miri ran fewer than $OAM_MIRI_CURRENT_MIN current-design models (output above) -- models were deleted or #[ignore]d, so this half proved nothing. Restore them, or re-bless OAM_MIRI_CURRENT_MIN in scripts/lib/miri-gate.sh" ;;
    *)
      ko "miri exited 0 without a libtest summary -- it never got as far as running the models (output above)" ;;
  esac

  # The teeth. Each held_* case must fail, and must fail because miri DETECTED
  # UNDEFINED BEHAVIOUR -- not merely exit non-zero. Keying on the exit status
  # alone would let a case that fails for any other reason (a plain assert, an
  # ICE, an OOM) read as "still rejected", which is the quiet-harness failure
  # this step exists to prevent. The list lives in the lib so a test can assert
  # every name still exists and is still #[ignore]d.
  for case in "${OAM_MIRI_HELD_CASES[@]}"; do
    case_status=0
    case_out=$(cargo +nightly miri test -p oam_aliasing_model -- --ignored "$case" 2>&1) || case_status=$?
    case "$(miri_held_verdict "$case_status" "$case_out")" in
      rejected-ub) : ;;
      accepted)
        ko "miri ACCEPTED $case -- it models known UB, so the harness has lost its teeth" ;;
      missing)
        ko "'--ignored $case' matched no test -- the case was renamed, deleted, or is no longer #[ignore]d, so this loop silently stopped covering it" ;;
      *)
        printf '%s\n' "$case_out" >&2
        ko "miri failed $case WITHOUT reporting undefined behaviour -- the case no longer models the class it names (output above)" ;;
    esac
  done
  ok "miri: all ${#OAM_MIRI_HELD_CASES[@]} known-UB models still rejected, each on a reported UB diagnosis"
  step_passed 14-miri "nightly=$nightly_v" "miri=$miri_v"
fi

echo ""
# "Ran" is counted where a step's body reached step_passed (and in step 5,
# which always runs): a step a flag turned off (--fast, --no-tests) and a step
# that took a warn/self-skip path (no node, no cargo-about, no nightly, a scan
# that could not run) are in neither number -- the latter checked nothing,
# and its warning above says so.
ok "All local CI gates passed ($STEPS_RAN steps ran, $STEPS_SKIPPED skipped -- passed earlier on this exact tree; OAM_CI_FRESH=1 runs them all)"
