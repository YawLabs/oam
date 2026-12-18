# shellcheck shell=bash
# =============================================================================
# The Bun the benchmark's bun column runs as: ONE pinned version, on every leg.
# =============================================================================
# The three-platform bench sweep (scripts/bench-platforms.sh) ran with
# different runtimes per host: the Windows dev box had whatever bun its PATH
# carried (1.3.14), while the Mac and Linux legs ran build-remote.sh run_bench,
# which curled bun.sh/install -- whatever bun was latest that day (1.4.5). So
# the bun column compared machines AND Bun versions at once, and nothing said
# so. The Node oracle already has one exact pin (.node-version,
# scripts/lib/node-pin.sh); Bun gets the same treatment.
#
# The pin lives in `.bun-version` at the repo root, exactly MAJOR.MINOR.PATCH.
# Consumers:
#   scripts/build-remote.sh     run_bench provisions exactly that Bun from
#                               github.com/oven-sh/bun releases (the official
#                               zip, sha256-verified against the tag's
#                               SHASUMS256.txt) into a cache under the remote
#                               $HOME, and puts it FIRST on PATH. Bun is only a
#                               comparison column, so failure drops the column
#                               and strips any other bun off PATH (the bench
#                               harness refuses a bun that is not the pin).
#   scripts/bench-platforms.sh  the local leg does the same before it benches.
#
# Same convention as lib/node-pin.sh and lib/src-sync.sh: sourced, never
# executed. Functions RETURN status and put the reason on stderr; the caller
# owns fail()/warn()/die().
# =============================================================================

# Where releases come from, and where provisioned installs are cached. The dist
# URL is overridable for a mirror (and for scripts/test-scripts.sh, which serves
# a planted release over file:// so the provisioning path runs for real with no
# network). The cache is outside any synced checkout on purpose: the
# orchestrators replace everything but target/ on every sync.
OAM_BUN_DIST_URL="${OAM_BUN_DIST_URL:-https://github.com/oven-sh/bun/releases/download}"
OAM_BUN_CACHE="${OAM_BUN_CACHE:-$HOME/.cache/oam-bun}"

# --- the pin -----------------------------------------------------------------

# bun_pin_parse <text>
# Echoes the version WITHOUT a leading v ("1.4.5"). Accepts surrounding
# whitespace, CRLF, and an optional leading "v" -- and nothing else: exactly
# one MAJOR.MINOR.PATCH. A range or an alias ("1", "latest") is refused rather
# than resolved, because the whole point is that every host lands on the SAME
# build.
bun_pin_parse() {
  local v="$1"
  # Trim the ends only. Whitespace INSIDE stays and fails the pattern below, so
  # a second token on another line is refused loudly rather than dropped.
  v="${v#"${v%%[![:space:]]*}"}"
  v="${v%"${v##*[![:space:]]}"}"
  v="${v#v}"
  [[ "$v" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || return 1
  printf '%s' "$v"
}

# bun_pin_read <repo-dir>
# bun_pin_parse over <repo-dir>/.bun-version, with the reason on stderr.
bun_pin_read() {
  local file="$1/.bun-version" v
  if [ ! -f "$file" ]; then
    echo "bun-pin: $file is missing -- it pins the Bun the benchmark's bun column must be" >&2
    return 1
  fi
  if ! v="$(bun_pin_parse "$(cat "$file")")"; then
    echo "bun-pin: $file must hold exactly one MAJOR.MINOR.PATCH version (e.g. 1.4.5), got: '$(head -c 80 "$file")'" >&2
    return 1
  fi
  printf '%s' "$v"
}

# --- provisioning -------------------------------------------------------------

# bun_dist_platform <uname -s> <uname -m>
# The platform suffix of oven-sh/bun's release asset names: the zip is
# bun-<platform>.zip (windows-aarch64, windows-x64, darwin-aarch64,
# darwin-x64, linux-x64, linux-aarch64). Non-zero for a host Bun publishes no
# official build for (the caller names it).
bun_dist_platform() {
  local os arch
  case "$1" in
    Darwin) os=darwin ;;
    Linux) os=linux ;;
    # Git Bash / MSYS. On Windows on ARM, Git Bash is an x64 build running
    # under emulation, so `uname -m` says x86_64 there; the kernel's real
    # architecture survives only as the -ARM64 suffix on `uname -s`. Trusting
    # -m would provision an emulated x64 bun on an arm64 box.
    MINGW*-ARM64 | MSYS*-ARM64)
      printf 'windows-aarch64'
      return 0 ;;
    MINGW* | MSYS*) os=windows ;;
    *) return 1 ;;
  esac
  case "$2" in
    arm64 | aarch64) arch=aarch64 ;;
    x86_64 | amd64) arch=x64 ;;
    *) return 1 ;;
  esac
  printf '%s-%s' "$os" "$arch"
}

# bun_shasum_for <SHASUMS256.txt> <file-name>
# The sha256 recorded for EXACTLY <file-name>. Matched on the whole name field,
# not a substring: bun-linux-x64-baseline.zip is a prefix-sibling of
# bun-linux-x64.zip, and a grep would happily return the wrong line. Non-zero
# when absent or when the field is not a 64-hex digest.
bun_shasum_for() {
  local sum
  [ -f "$1" ] || return 1
  sum="$(awk -v f="$2" '$2 == f { print $1; exit }' "$1")"
  case "$sum" in '' | *[!0-9a-f]*) return 1 ;; esac
  [ "${#sum}" -eq 64 ] || return 1
  printf '%s' "$sum"
}

# bun_sha256 <file>
# Over stdin, not the path: GNU sha256sum backslash-prefixes its output line for
# a name with a backslash or newline in it, and `hash -` never has either.
bun_sha256() {
  local out
  if command -v sha256sum >/dev/null 2>&1; then
    out="$(sha256sum <"$1")" || return 1
  elif command -v shasum >/dev/null 2>&1; then
    out="$(shasum -a 256 <"$1")" || return 1
  else
    echo "bun-pin: neither sha256sum nor shasum is available to verify the download" >&2
    return 1
  fi
  printf '%s' "${out%% *}"
}

# bun_fetch <url> <out-file>
# --proto-redir =https: a redirect may not downgrade the transport. The initial
# URL is not restricted, which is what lets a file:// or internal mirror work.
bun_fetch() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --proto-redir =https --retry 3 --retry-delay 2 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$2" "$1"
  else
    echo "bun-pin: neither curl nor wget is available to fetch $1" >&2
    return 1
  fi
}

# bun_pin_dir <version> <platform> -- the cached install root.
bun_pin_dir() { printf '%s/bun-v%s-%s' "$OAM_BUN_CACHE" "$1" "$2"; }

# bun_pin_bin <install-root> -- the directory holding `bun` (bun.exe on
# Windows) inside an install. oven-sh/bun's zips extract to bun-<platform>/
# with the binary at the root of that directory (no bin/).
bun_pin_bin() { printf '%s' "$1"; }

# bun_pin_installed <install-root> <version>
# 0 when the install's own binary reports exactly <version>. `bun --version`
# prints a bare "1.4.5" (no leading v), unlike `node --version`. Asking the
# binary, not trusting the directory name, is what makes a truncated or
# hand-edited cache entry re-provision instead of being believed.
bun_pin_installed() {
  local bin got
  bin="$(bun_pin_bin "$1")"
  [ -x "$bin/bun" ] || [ -f "$bin/bun.exe" ] || return 1
  got="$("$bin/bun" --version 2>/dev/null | tr -d '\r')"
  [ "$got" = "$2" ]
}

# bun_pin_provision <version> <platform>
# Echoes the bin dir of a verified install of exactly <version>, downloading it
# the first time. Everything lands in a private temp dir beside the cache and is
# only renamed into place once the checksum AND the binary's own version have
# checked out, so an interrupted download can never be mistaken for an install.
bun_pin_provision() {
  local version="$1" platform="$2" dir name arc base tmp want got
  dir="$(bun_pin_dir "$version" "$platform")"
  if bun_pin_installed "$dir" "$version"; then
    bun_pin_bin "$dir"
    return 0
  fi
  name="bun-$platform"
  arc="$name.zip"
  base="$OAM_BUN_DIST_URL/bun-v$version"
  mkdir -p "$OAM_BUN_CACHE" || {
    echo "bun-pin: cannot create the cache dir $OAM_BUN_CACHE" >&2
    return 1
  }
  tmp="$(mktemp -d "$OAM_BUN_CACHE/.partial-XXXXXX")" || {
    echo "bun-pin: cannot create a staging dir under $OAM_BUN_CACHE" >&2
    return 1
  }
  if ! bun_fetch "$base/SHASUMS256.txt" "$tmp/SHASUMS256.txt"; then
    echo "bun-pin: could not fetch $base/SHASUMS256.txt -- is bun v$version a released Bun, and is $OAM_BUN_DIST_URL reachable from this host?" >&2
    rm -rf "$tmp"
    return 1
  fi
  if ! want="$(bun_shasum_for "$tmp/SHASUMS256.txt" "$arc")"; then
    echo "bun-pin: $base/SHASUMS256.txt lists no $arc -- Bun publishes no official build for this platform at v$version" >&2
    rm -rf "$tmp"
    return 1
  fi
  if ! bun_fetch "$base/$arc" "$tmp/$arc"; then
    echo "bun-pin: could not fetch $base/$arc" >&2
    rm -rf "$tmp"
    return 1
  fi
  got="$(bun_sha256 "$tmp/$arc")" || {
    rm -rf "$tmp"
    return 1
  }
  if [ "$got" != "$want" ]; then
    echo "bun-pin: CHECKSUM MISMATCH for $arc: SHASUMS256.txt says $want, the download hashes to $got -- refusing to install it" >&2
    rm -rf "$tmp"
    return 1
  fi
  if ! unzip -q "$tmp/$arc" -d "$tmp"; then
    echo "bun-pin: could not extract $arc (is unzip installed?)" >&2
    rm -rf "$tmp"
    return 1
  fi
  # Info-ZIP restores the archive's permission bits; make it explicit anyway so
  # an archive built without them still yields a runnable binary on POSIX.
  if [ -f "$tmp/$name/bun" ]; then chmod +x "$tmp/$name/bun" 2>/dev/null || true; fi
  if ! bun_pin_installed "$tmp/$name" "$version"; then
    echo "bun-pin: the extracted $name bun binary does not run or does not report $version" >&2
    rm -rf "$tmp"
    return 1
  fi
  # A previous entry that failed bun_pin_installed above is broken; replace it.
  # Removed first because `mv src dst` onto an existing directory would nest
  # src INSIDE it rather than replace it.
  if [ -e "$dir" ]; then rm -rf "$dir"; fi
  if ! mv "$tmp/$name" "$dir"; then
    echo "bun-pin: could not move the verified install into $dir" >&2
    rm -rf "$tmp"
    return 1
  fi
  rm -rf "$tmp"
  bun_pin_installed "$dir" "$version" || {
    echo "bun-pin: $dir does not hold a working $version after install (a concurrent install racing this one?)" >&2
    return 1
  }
  bun_pin_bin "$dir"
}

# bun_pin_path_without_bun <path>
# Echoes <path> with every directory that holds a bun executable (bun, bun.exe,
# bun.cmd, bun.bat) removed. When provisioning the pin fails, the bench harness
# bails on a bun version mismatch instead of dropping the column, so any bun
# the host happens to carry must come off PATH rather than resolve to itself.
bun_pin_path_without_bun() {
  local out="" d
  local IFS=:
  # shellcheck disable=SC2086  # word-split on ':' on purpose: this IS a PATH
  for d in $1; do
    [ -n "$d" ] || continue
    if [ -e "$d/bun" ] || [ -e "$d/bun.exe" ] || [ -e "$d/bun.cmd" ] || [ -e "$d/bun.bat" ]; then
      continue
    fi
    out="${out:+$out:}$d"
  done
  printf '%s' "$out"
}

# bun_pin_strip_host
# Drops every host bun directory from PATH in the calling shell (see
# bun_pin_path_without_bun). Non-zero with the reason on stderr when a `bun`
# still resolves after the strip, so the caller can warn about it.
bun_pin_strip_host() {
  PATH="$(bun_pin_path_without_bun "$PATH")"
  export PATH
  hash -r 2>/dev/null || true
  if command -v bun >/dev/null 2>&1; then
    echo "bun-pin: stripped host bun directories from PATH but 'bun' still resolves to $(command -v bun)" >&2
    return 1
  fi
  return 0
}

# bun_pin_use <repo-dir> [platform]
# Provision the pinned Bun and put it first on PATH in the calling shell, then
# prove that `bun` now resolves to it and prints the pin. The platform defaults
# to THIS host's (uname); the argument exists for scripts/test-scripts.sh,
# whose Windows box has no Bun release of its own to run. Every step that can
# go wrong returns non-zero with its reason on stderr.
bun_pin_use() {
  local version platform="${2:-}" bin
  version="$(bun_pin_read "$1")" || return 1
  if [ -z "$platform" ] && ! platform="$(bun_dist_platform "$(uname -s)" "$(uname -m)")"; then
    echo "bun-pin: oven-sh/bun publishes no release this script knows for $(uname -s)/$(uname -m)" >&2
    return 1
  fi
  bin="$(bun_pin_provision "$version" "$platform")" || return 1
  export PATH="$bin:$PATH"
  hash -r 2>/dev/null || true
  if [ "$(command -v bun)" != "$bin/bun" ]; then
    echo "bun-pin: put $bin first on PATH but 'bun' still resolves to $(command -v bun)" >&2
    return 1
  fi
  [ "$(bun --version 2>/dev/null | tr -d '\r')" = "$version" ] || {
    echo "bun-pin: $bin/bun does not report $version" >&2
    return 1
  }
}
