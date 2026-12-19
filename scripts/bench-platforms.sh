#!/bin/bash
# =============================================================================
# Cross-platform benchmark sweep -- replaces bench.yml (removed b2f8e24).
# Advisory, on-demand, NOT a gate (same contract as the old workflow_dispatch
# job). Produces per-platform oam-vs-node-vs-bun numbers; the committed
# BENCHMARKS.md stays the windows-aarch64 dev-host reference, this gives the
# cross-platform directional picture.
# =============================================================================
# What it runs, per platform (a failed leg warns and the sweep continues):
#   mac-arm64 (tailnet)   scripts/build-platforms-tailnet.sh --mode=bench
#   linux-x64 (Lima VM)   scripts/build-platforms-mac-linux.sh --mode=bench
#                         (an x86_64 container under Rosetta in a VM on the
#                         same Mac, run after the mac leg -- the two do not fit
#                         in its memory together; includes the Linux-only
#                         io_uring same-binary A/B -- bench.yml's io-uring-ab
#                         job. Its numbers come from translated code, so they
#                         say less about an x86_64 machine than the other
#                         legs' say about theirs. Its preflight, which stops a
#                         left-running VM, runs before the mac leg.)
#   local (this box)      cargo run -p xtask -- bench --release --compare
#                         (run LAST, after both remote legs: it rewrites the
#                         tracked BENCHMARKS.md + bench/results.json in the
#                         working tree, and src-sync.sh stamps the tarball it
#                         sends the remote legs from `git status --porcelain`,
#                         so a local leg run first would leave every remote
#                         leg stamping its results <sha>+wip instead of the
#                         clean commit)
#
# Runtime pinning: every leg runs the Node in .node-version (fail-closed: a
# leg whose pin cannot be provisioned is skipped, never compared against a
# different Node) and the Bun in .bun-version (the local leg here via
# lib/node-pin.sh and lib/bun-pin.sh; the remote legs inside build-remote.sh
# run_bench). An unavailable pinned Bun drops that column instead of comparing
# against a different version. BENCH_HARDWARE_CLASS is set for the local leg
# when unset from a plain CPU + memory string (never a hostname).
# Dedicated hosts beat GitHub's noisy shared runners, but treat cross-host
# numbers as directional, not publication-grade.
#
# Output: a stage dir with per-platform BENCHMARKS.md + results.json.
# LAST stdout line = the stage dir.
#
# Usage:
#   ./scripts/bench-platforms.sh                 # all three platforms
#   OAM_SKIP_MAC=1 ./scripts/bench-platforms.sh  # drop the mac leg
#   OAM_SKIP_LINUX=1 ...                         # drop the linux leg
#   OAM_SKIP_LOCAL=1 ...                         # drop the local leg
# Remote host config: same env as the two platform scripts (OAM_MAC_HOST,
# OAM_MAC_USER, OAM_MAC_KEY, OAM_LIMA_INSTANCE, OAM_KEEP_VM).
#
# NOTE: the local leg (run last) overwrites the committed BENCHMARKS.md +
# bench/results.json in the working tree (that is how the dev-host reference
# gets refreshed); review the diff before committing.
# =============================================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_DIR"

RED='\033[0;31m'; GRN='\033[0;32m'; YEL='\033[1;33m'; CYA='\033[1;36m'; NC='\033[0m'
ok()  { echo -e "${GRN}  [ok]${NC} $*" >&2; }
warn(){ echo -e "${YEL}  [warn]${NC} $*" >&2; }
step(){ echo -e "\n${CYA}=== $* ===${NC}" >&2; }

case "${1:-}" in
  -h|--help) awk 'NR==1{next} !/^#/{exit} {sub(/^# ?/, ""); print}' "$0"; exit 0 ;;
esac

STAGE_DIR="$(mktemp -d -t oam-bench-XXXXXX)"

# local_hardware_class: a plain class-of-machine string for the local leg's
# BENCH_HARDWARE_CLASS (CPU model plus installed memory, never a hostname).
# Git Bash on Windows: CIM's Win32_Processor.Name (PowerShell), falling back to
# wmic, then to "<os> <arch>". macOS: sysctl brand_string + hw.memsize. Linux:
# /proc/cpuinfo model name + /proc/meminfo MemTotal.
local_hardware_class() {
  local cpu="" mem="" os arch bytes kb gb=""
  case "$(uname -s 2>/dev/null)" in
    MINGW* | MSYS*)
      if command -v powershell.exe >/dev/null 2>&1; then
        cpu="$(powershell.exe -NoProfile -Command "(Get-CimInstance Win32_Processor | Select-Object -First 1).Name" 2>/dev/null | tr -d '\r' | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
        bytes="$(powershell.exe -NoProfile -Command "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory" 2>/dev/null | tr -dc '0-9')"
      elif command -v wmic >/dev/null 2>&1; then
        cpu="$(wmic cpu get name 2>/dev/null | tr -d '\r' | sed 's/^[[:space:]]*//; s/[[:space:]]*$//' | grep -v '^Name$' | grep -v '^$' | head -1)"
      fi
      ;;
    Darwin)
      cpu="$(sysctl -n machdep.cpu.brand_string 2>/dev/null | tr -d '\r' | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
      bytes="$(sysctl -n hw.memsize 2>/dev/null | tr -dc '0-9')"
      ;;
    Linux)
      cpu="$(awk -F: '/^model name[[:space:]]*:/ { sub(/^[[:space:]]+/, "", $2); sub(/[[:space:]]+$/, "", $2); print $2; exit }' /proc/cpuinfo 2>/dev/null | tr -d '\r')"
      kb="$(awk '/^MemTotal:/ { print $2; exit }' /proc/meminfo 2>/dev/null | tr -dc '0-9')"
      if [ -n "$kb" ]; then gb="$(( (kb + 524288) / 1048576 )) GB"; fi
      ;;
  esac
  if [ -n "$bytes" ]; then gb="$(( (bytes + 536870912) / 1073741824 )) GB"; fi
  mem="$gb"
  if [ -n "$cpu" ] && [ -n "$mem" ]; then printf '%s, %s' "$cpu" "$mem"
  elif [ -n "$cpu" ]; then printf '%s' "$cpu"
  elif [ -n "$mem" ]; then printf '%s' "$mem"
  else
    os="$(uname -s 2>/dev/null)"
    arch="$(uname -m 2>/dev/null)"
    printf '%s %s' "${os:-unknown}" "${arch:-unknown}"
  fi
}

# --- remote legs (advisory: warn-and-continue on failure) -------------------------
# Both remote legs run BEFORE the local leg (below): each one syncs the source
# tarball, and src-sync.sh derives its commit stamp from `git status
# --porcelain`. The local leg rewrites the tracked BENCHMARKS.md +
# bench/results.json, so running it first would make the tarball stamp carry
# the +wip suffix and every remote leg would record <sha>+wip instead of the
# clean commit.
#
# A linux-leg VM left running would hold the build Mac's memory through the
# mac leg. The linux leg's preflight stops one it finds Running with no live
# lock, as release-local does before its mac legs. A VM an earlier run left
# with OAM_KEEP_VM=1 comes with that run's Mac build lock still held: this
# preflight then warns BUSY and stops nothing, and this run's linux leg is
# BUSY too -- clear it by hand first (the BUSY message prints the limactl
# stop and rm -rf ~/.lima-build.lock commands). The preflight runs with
# OAM_KEEP_VM=0 whatever is exported here: under OAM_KEEP_VM=1 the preflight
# keeps the Mac build lock (protocol v1.2, every mode), and this run's own
# linux leg would then find it BUSY. The knob still applies to that leg.
if [ "${OAM_SKIP_MAC:-0}" != "1" ] && [ "${OAM_SKIP_LINUX:-0}" != "1" ]; then
  OAM_KEEP_VM=0 bash "$SCRIPT_DIR/build-platforms-mac-linux.sh" --preflight-only \
    || warn "linux leg preflight failed (see above) -- a VM it could not stop, or one an OAM_KEEP_VM=1 run left with the Mac build lock held (BUSY), would slow the mac leg; continuing"
fi

if [ "${OAM_SKIP_MAC:-0}" = "1" ]; then
  warn "OAM_SKIP_MAC=1 -- mac leg skipped"
else
  step "Mac leg (tailnet, --mode=bench)"
  if MAC_ART=$(bash "$SCRIPT_DIR/build-platforms-tailnet.sh" --mode=bench); then
    MAC_ART="${MAC_ART##*$'\n'}"   # contract: artifact dir = LAST stdout line
    # `&& ok || warn`: under set -e a bare cp would end the sweep here, with
    # no summary and no stage-dir line, when the leg handed back no such dir.
    cp -r "$MAC_ART/mac-arm64" "$STAGE_DIR/" && ok "mac leg done" \
      || warn "mac leg exited 0 but handed back no mac-arm64 dir under '${MAC_ART}' (sweep continues without it)"
  else
    warn "mac leg failed (sweep continues without it)"
  fi
fi

if [ "${OAM_SKIP_LINUX:-0}" = "1" ]; then
  warn "OAM_SKIP_LINUX=1 -- linux leg skipped"
else
  step "Linux leg (Lima VM on the build Mac, --mode=bench, incl. io_uring A/B)"
  if LINUX_ART=$(bash "$SCRIPT_DIR/build-platforms-mac-linux.sh" --mode=bench); then
    LINUX_ART="${LINUX_ART##*$'\n'}"   # contract: artifact dir = LAST stdout line
    cp -r "$LINUX_ART/linux-x64" "$STAGE_DIR/" && ok "linux leg done" \
      || warn "linux leg exited 0 but handed back no linux-x64 dir under '${LINUX_ART}' (sweep continues without it)"
  else
    warn "linux leg failed (sweep continues without it)"
  fi
fi

# --- local leg --------------------------------------------------------------------
# Last, not first: see the note at the top of the remote legs. This leg
# rewrites the tracked BENCHMARKS.md + bench/results.json, which leaves the
# working tree dirty and would turn the tarball's commit stamp into <sha>+wip
# for any remote leg that synced after it.
if [ "${OAM_SKIP_LOCAL:-0}" = "1" ]; then
  warn "OAM_SKIP_LOCAL=1 -- local leg skipped"
else
  step "Local leg (bench --release --compare)"
  # The local leg must compare against the SAME pinned runtimes as the remote
  # legs. Node is fail-closed (the oracle). Bun is optional: if the pin cannot
  # be provisioned, warn, strip any host bun from PATH (the bench harness bails
  # on a version mismatch) and run without the bun column.
  # shellcheck source=lib/node-pin.sh
  . "$SCRIPT_DIR/lib/node-pin.sh"
  # The local leg is advisory like the remote ones: a pin that cannot be
  # provisioned skips the leg with a warning (never `exit 1`), so the remote
  # results already staged stay reachable through the LAST-stdout-line stage
  # dir contract at the bottom of this script. Running the comparison against
  # an unpinned Node is what the pin exists to refuse, so the leg does not
  # fall back to the host's node.
  if ! node_pin_use "$REPO_DIR"; then
    warn "could not put the pinned Node (.node-version) first on PATH (reason above) -- local leg skipped"
  else
    ok "local node: $(node --version) at $(command -v node)"
    if [ -f "$SCRIPT_DIR/lib/bun-pin.sh" ]; then
      # shellcheck source=lib/bun-pin.sh
      . "$SCRIPT_DIR/lib/bun-pin.sh"
      if bun_pin_use "$REPO_DIR"; then
        ok "local bun: $(bun --version) at $(command -v bun)"
      else
        warn "pinned Bun (.bun-version) unavailable (reason above) -- bun column dropped"
        bun_pin_strip_host \
          || warn "a host bun still resolves after stripping PATH -- the bench harness may bail on the bun version mismatch"
      fi
    else
      warn "scripts/lib/bun-pin.sh is missing -- bun column dropped"
    fi
    if [ -z "${BENCH_HARDWARE_CLASS+x}" ]; then
      export BENCH_HARDWARE_CLASS="$(local_hardware_class)"
      ok "BENCH_HARDWARE_CLASS=$BENCH_HARDWARE_CLASS (detected)"
    fi
    node --version >&2 2>/dev/null || warn "node not on PATH -- comparison columns will be thin"
    bun --version >&2 2>/dev/null || warn "bun not on PATH -- bun column dropped"
    if cargo run -p xtask -- bench --release --compare >&2; then
      mkdir -p "$STAGE_DIR/local"
      cp BENCHMARKS.md bench/results.json "$STAGE_DIR/local/" 2>/dev/null \
        || warn "some local bench outputs missing"
      ok "local leg done"
    else
      warn "local bench failed (sweep continues without it)"
    fi
  fi
fi

# --- summary ----------------------------------------------------------------------
step "Staged bench results"
find "$STAGE_DIR" -type f -exec ls -lh {} \; >&2
ls "$STAGE_DIR"/*/results.json >/dev/null 2>&1 || warn "no results staged -- every leg failed or was skipped"

ok "bench results staged under $STAGE_DIR"
# LAST stdout line = the stage dir.
echo "$STAGE_DIR"
