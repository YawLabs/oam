# shellcheck shell=bash
# =============================================================================
# The checks behind .cargo/config.toml's RUSTY_V8_MIRROR (the YawLabs/oam_v8
# releases every prebuilt V8 comes from):
#
#   v8_mirror_asset_urls      -- the exact URLs a build of a given
#                                target-triple set would fetch for a given
#                                locked v8 version (the release preflight
#                                probes them).
#   v8_seed_verified          -- BEFORE cargo: fetch those assets, keep only
#                                bytes matching .cargo/rusty_v8-assets.sha256,
#                                and put them where v8's build.rs takes them
#                                from instead of downloading.
#   assert_v8_linked_digests  -- AFTER cargo: the lib a tree linked and the
#                                binding it compiled match the same pins.
#   v8_digests_cover          -- the pins cover every asset of a triple set.
#   v8_git_longpaths          -- Windows can check out the oam_v8 git dependency.
#
# Why they exist: the config [env] entry does NOT override a pre-set
# environment variable, so one stray RUSTY_V8_MIRROR in a leg's environment
# silently bypasses the committed origin while every build stays green. And
# the release path embeds CARGO_PKG_VERSION (the LOCKED binding-crate
# version, per Cargo.lock: oam_v8's git tag v<X.Y.Z> carries X.Y.Z), so moving
# the tag in Cargo.toml -- or a `cargo update -p oam_v8` after the tag moved
# -- needs a YawLabs/oam_v8 release that may not exist yet; checking the
# release BEFORE the legs start costs seconds instead of failing deep inside
# a gate run. Every check compares against the value COMMITTED in
# .cargo/config.toml, never the environment's, and refuses when the
# environment overrides it. The content pins (second half of the file) are why
# an origin check alone is not enough.
#
# Same convention as lib/build-locks.sh: sourced, never executed. All
# functions RETURN status rather than exiting; the caller owns fail()/ok().
# The assert_ variant prints ok() lines on success and nothing on stdout on
# failure, so it is safe under ci-local.sh's `set -e` as a bare statement
# (set -e stops on an UNCAUGHT non-zero; an `if !` test is caught by
# definition).
# =============================================================================

# v8_mirror_config_base -- the base URL committed in .cargo/config.toml (the
# file the hedge lives in), and nothing else. This is the EXPECTED value every
# check compares against: an env-derived "expected" value would match a stray
# env var's own receipt and wave the bypass through.
v8_mirror_config_base() {
  local cfg=".cargo/config.toml" line
  [ -f "$cfg" ] || return 1
  line="$(sed -n 's/^RUSTY_V8_MIRROR *= *"\(.*\)"[[:space:]]*$/\1/p' "$cfg")" || return 1
  [ -n "$line" ] || return 1
  printf '%s\n' "$line"
}

# v8_mirror_base  -- the base URL a cargo build in this environment actually
# fetches from: the config value, unless RUSTY_V8_MIRROR is pre-set (cargo
# [env] does not override an already-set variable, so the env WINS when set --
# which is exactly the bypass the checks below have to refuse).
v8_mirror_base() {
  if [ -n "${RUSTY_V8_MIRROR:-}" ]; then
    printf '%s\n' "$RUSTY_V8_MIRROR"
    return 0
  fi
  v8_mirror_config_base
}

# v8_mirror_env_bypass <config-base> -- 0 when RUSTY_V8_MIRROR is set in this
# environment to something other than <config-base> (builds here would fetch
# from it instead of the committed mirror), 1 otherwise.
v8_mirror_env_bypass() {
  [ -n "${RUSTY_V8_MIRROR:-}" ] && [ "$RUSTY_V8_MIRROR" != "$1" ]
}

# v8_locked_package [manifest] -- the Cargo.lock package name of the V8
# binding crate: `oam_v8` (oam's fork of rusty_v8; its library target is still
# `v8`, so the code says `use v8::...` either way) or `v8` (crates.io
# rusty_v8, before the switch). Cargo keys `-p` (`cargo clean -p`, `cargo
# update -p`) and the build-script output dir (build/<package>/...) on this
# name, not on the library name. 1 when the lock has neither -- or BOTH, with
# the reason on stderr: two binding crates would link two V8s, and which
# one's version names the mirror path would be a guess.
v8_locked_package() {
  local lock="${1:-Cargo.lock}" names
  [ -f "$lock" ] || return 1
  names="$(awk '
    $0 == "name = \"v8\"" || $0 == "name = \"oam_v8\"" {
      sub(/^name = "/, ""); sub(/"$/, ""); print
    }
  ' "$lock" | sort -u)" || return 1
  case "$names" in
    v8 | oam_v8) printf '%s\n' "$names" ;;
    "") return 1 ;;
    *)
      echo "v8_locked_package: $lock locks both v8 and oam_v8 -- keep exactly one V8 binding crate" >&2
      return 1
      ;;
  esac
}

# v8_locked_version [manifest] -- the binding-crate version builds actually
# use, from Cargo.lock (CARGO_PKG_VERSION is the LOCKED version, not
# Cargo.toml's requirement): the first `name = "<v8_locked_package>"` stanza,
# first `version = "..."` after it.
v8_locked_version() {
  local lock="${1:-Cargo.lock}" pkg ver
  [ -f "$lock" ] || return 1
  pkg="$(v8_locked_package "$lock")" || return 1
  ver="$(awk -v want="name = \"$pkg\"" '
    $0 == want { inv8 = 1; next }
    inv8 && /^version = "/ {
      sub(/^version = "/, ""); sub(/"$/, ""); print; exit
    }
    /^\[\[package\]\]/ { inv8 = 0 }
  ' "$lock")" || return 1
  # awk exits 0 on a stanza-free file too; an empty answer is a failure, not a
  # version -- a caller building a URL from "" would 404 on the base path.
  [ -n "$ver" ] || return 1
  printf '%s\n' "$ver"
}

# v8_mirror_asset_names <version> <target>... -- the asset file names v8's
# build.rs derives for each target (build.rs:590-600, :894-898): the static
# lib in the `release` profile with no feature suffix (prebuilt_profile is
# `release` unless V8_FORCE_DEBUG on non-Windows; oam enables no v8 features)
# and the matching src_binding. Keep the shape in step with a v8 upgrade.
v8_mirror_asset_names() {
  local version="${1:-}" target lib
  # Checked first, and returned rather than `${version:?}` (which EXITS a
  # non-interactive shell): the version is part of every URL.
  [ -n "$version" ] || { echo "v8_mirror_asset_names: version required" >&2; return 1; }
  shift
  for target in "$@"; do
    case "$target" in
      *windows*) lib="rusty_v8_release_${target}.lib" ;;
      *)         lib="librusty_v8_release_${target}.a" ;;
    esac
    printf '%s\n' "${lib}.gz" "src_binding_release_${target}.rs"
  done
}

# v8_published_triples -- the target triples whose prebuilt (static lib +
# src_binding) every YawLabs/oam_v8 release publishes and
# .cargo/rusty_v8-assets.sha256 pins: oam's five release legs
# (release-local.sh) plus aarch64-unknown-linux-gnu, which ships no oam asset
# but is what WSL builds on the arm64 Windows release box (the linux
# conformance step runs a full oam there). scripts/v8-asset-digests.sh hashes
# exactly these, and release-local.sh's preflight refuses a manifest that
# does not pin every one of them. Keep it in step with the oam_v8 release
# workflow.
v8_published_triples() {
  printf '%s\n' \
    x86_64-pc-windows-msvc \
    aarch64-pc-windows-msvc \
    aarch64-apple-darwin \
    x86_64-apple-darwin \
    x86_64-unknown-linux-gnu \
    aarch64-unknown-linux-gnu
}

# v8_git_longpaths [uname-s] -- whether cargo can check oam_v8 out on this
# host. The binding crate is a git dependency (Cargo.toml), and its checkout
# holds paths longer than Windows' MAX_PATH (a 266-character submodule path),
# which git and cargo's libgit2 write on Windows only with core.longpaths
# set. Without it the failure surfaces inside the first cargo step as a
# checkout error that names neither the setting nor the fix. Prints one word:
#   not-needed  -- not Windows (uname -s is not MINGW*/MSYS*/CYGWIN*): no
#                  MAX_PATH, nothing to check;
#   ok          -- core.longpaths is true for cargo;
#   missing     -- it is unset or false; return 1.
# Read the way cargo reads it: cargo's checkouts live under $CARGO_HOME, not
# in this repository, so only the global and system config count, never a
# repo-local core.longpaths in this checkout (which git config --get alone
# would also report). Global wins over system when both set it, as in git.
# --type=bool, so yes/on/1 count as true. The OS is an argument for the
# suite; callers pass nothing.
v8_git_longpaths() {
  local os="${1:-$(uname -s)}" v
  case "$os" in
    MINGW* | MSYS* | CYGWIN*) ;;
    *) printf '%s\n' not-needed; return 0 ;;
  esac
  v="$(git config --global --type=bool --get core.longpaths 2>/dev/null)" \
    || v="$(git config --system --type=bool --get core.longpaths 2>/dev/null)" \
    || v=""
  if [ "$v" = "true" ]; then
    printf '%s\n' ok
    return 0
  fi
  printf '%s\n' missing
  return 1
}

# v8_mirror_asset_urls <version> <target>... -- the full URLs under the
# COMMITTED base (v8_mirror_config_base). Refuses, with the reason on stderr,
# when RUSTY_V8_MIRROR in this environment points elsewhere: a build here would
# not fetch these URLs at all, so probing them would vouch for the wrong origin.
v8_mirror_asset_urls() {
  local base version="${1:-}"
  [ -n "$version" ] || { echo "v8_mirror_asset_urls: version required" >&2; return 1; }
  base="$(v8_mirror_config_base)" || { echo "v8_mirror_asset_urls: no RUSTY_V8_MIRROR in .cargo/config.toml" >&2; return 1; }
  if v8_mirror_env_bypass "$base"; then
    echo "v8_mirror_asset_urls: RUSTY_V8_MIRROR is set in this environment ($RUSTY_V8_MIRROR) and overrides .cargo/config.toml's $base -- unset it" >&2
    return 1
  fi
  v8_mirror_asset_names "$@" | while IFS= read -r name; do
    printf '%s/v%s/%s\n' "$base" "$version" "$name"
  done
}

# =============================================================================
# Content pins: the bytes, not just the origin.
#
# The origin checks (the committed base above, the release preflight's URL
# probe) say WHERE the prebuilt comes from. Nothing in v8's build.rs
# checks WHAT it got: its download cache is keyed on the URL (the .sum receipt
# holds the URL, build.rs:735-736), so a swapped asset on the mirror would link
# with every check above green -- and the src_binding_*.rs fetched next to the
# lib is Rust source compiled into oam. The functions below pin both to
# .cargo/rusty_v8-assets.sha256:
#
#   v8_seed_verified          -- BEFORE cargo: fetch each asset, refuse it
#                                unless its SHA-256 matches, and only then put
#                                it where build.rs looks before it downloads
#                                ($CARGO_HOME/.rusty_v8/<escaped URL>,
#                                build.rs:657-666). The build copies that file
#                                and never runs its own downloader (which tries
#                                `deno eval` first, then python, then curl).
#   assert_v8_linked_digests  -- AFTER cargo: hash the static lib in each given
#                                cargo output dir and the src_binding the build
#                                compiled. This covers what the seed cannot: a
#                                lib already in target/ from an earlier
#                                download, which build.rs never fetches again
#                                while its receipt names the same URL.
#
# Both refuse while the environment points v8's build somewhere the pins do
# not cover (RUSTY_V8_ARCHIVE, RUSTY_V8_SRC_BINDING_PATH, V8_FROM_SOURCE,
# V8_FORCE_DEBUG), and on a manifest with no line, or more than one line, for
# an asset.
# =============================================================================

# v8_digest_manifest -- path of the committed digest manifest (repo-relative;
# the callers run from the repo root, like v8_mirror_config_base).
v8_digest_manifest() {
  printf '%s\n' ".cargo/rusty_v8-assets.sha256"
}

# v8_sha256 <file> -- the lowercase hex SHA-256 of <file>, or 1.
v8_sha256() {
  local out
  [ -f "${1:-}" ] || return 1
  if command -v sha256sum >/dev/null 2>&1; then
    out="$(sha256sum "$1")" || return 1
  elif command -v shasum >/dev/null 2>&1; then
    out="$(shasum -a 256 "$1")" || return 1
  else
    echo "v8_sha256: neither sha256sum nor shasum is on PATH" >&2
    return 1
  fi
  out="${out%% *}"
  case "$out" in
    *[!0-9a-f]*) return 1 ;;
  esac
  [ "${#out}" = 64 ] || return 1
  printf '%s\n' "$out"
}

# v8_expected_digest <version> <asset-name> [manifest] -- the pinned SHA-256
# of v<version>/<asset-name>. Fails, with the reason on stderr, when the
# manifest is missing, has no line for the asset, has several, or holds a
# value that is not 64 lowercase hex digits.
v8_expected_digest() {
  local version="${1:-}" name="${2:-}" manifest="${3:-}" hits
  [ -n "$manifest" ] || manifest="$(v8_digest_manifest)"
  if [ -z "$version" ] || [ -z "$name" ]; then
    echo "v8_expected_digest: version and asset name required" >&2
    return 1
  fi
  [ -f "$manifest" ] || { echo "v8_expected_digest: no digest manifest at $manifest" >&2; return 1; }
  # tr: a CRLF checkout must not turn every digest into a near-miss.
  hits="$(tr -d '\r' < "$manifest" | awk -v k="v${version}/${name}" 'substr($0, 1, 1) != "#" && $2 == k { print $1 }')"
  if [ -z "$hits" ]; then
    echo "v8_expected_digest: $manifest pins no digest for v${version}/${name} -- regenerate it with scripts/v8-asset-digests.sh ${version}" >&2
    return 1
  fi
  case "$hits" in
    *$'\n'*) echo "v8_expected_digest: $manifest has more than one line for v${version}/${name}" >&2; return 1 ;;
    *[!0-9a-f]*) echo "v8_expected_digest: $manifest's digest for v${version}/${name} is not lowercase hex" >&2; return 1 ;;
  esac
  [ "${#hits}" = 64 ] || { echo "v8_expected_digest: $manifest's digest for v${version}/${name} is not 64 hex digits" >&2; return 1; }
  printf '%s\n' "$hits"
}

# v8_prebuilt_env_bypass -- 0, naming the variable on stderr, when the
# environment makes v8's build.rs take its lib or binding from somewhere the
# pins do not cover; 1 otherwise. (RUSTY_V8_MIRROR is v8_mirror_env_bypass's.)
v8_prebuilt_env_bypass() {
  local v
  for v in RUSTY_V8_ARCHIVE RUSTY_V8_SRC_BINDING_PATH V8_FROM_SOURCE V8_FORCE_DEBUG; do
    if [ -n "${!v:-}" ]; then
      echo "$v is set in this environment -- v8's build.rs then takes its prebuilt from outside the pinned mirror assets (.cargo/rusty_v8-assets.sha256). Unset it" >&2
      return 0
    fi
  done
  return 1
}

# v8_cargo_home -- the directory v8's build.rs resolves as cargo home
# (home::cargo_home(): CARGO_HOME, else ~/.cargo), in this shell's spelling.
v8_cargo_home() {
  local h="${CARGO_HOME:-}"
  if [ -z "$h" ]; then
    [ -n "${HOME:-}" ] || { echo "v8_cargo_home: neither CARGO_HOME nor HOME is set" >&2; return 1; }
    h="$HOME/.cargo"
  fi
  # A Windows-spelled CARGO_HOME (C:\...) under Git Bash.
  if command -v cygpath >/dev/null 2>&1; then
    h="$(cygpath -u "$h")" || return 1
  fi
  printf '%s\n' "$h"
}

# v8_seed_name <url> -- build.rs's replace_non_alphanumeric(url): the file
# name it looks for under $CARGO_HOME/.rusty_v8 before downloading.
v8_seed_name() {
  printf '%s\n' "${1:-}" | LC_ALL=C sed 's/[^A-Za-z0-9]/_/g'
}

# v8__ok <msg> -- the caller's ok() when it defines one, else plain stdout.
v8__ok() {
  if declare -F ok >/dev/null 2>&1; then ok "$@"; else echo "  [ok] $*"; fi
}

# v8_seed_verified <version> <target>... -- for every asset a build of the
# given triples fetches (v8_mirror_asset_urls), make sure the cargo-home seed
# exists and hashes to the pinned digest: a seed that already matches stays; a
# seed that does not is deleted and fetched again; a fresh download is moved
# into place only after it matches. Returns 1, with the reason on stderr and
# the rejected bytes deleted, on the first asset that cannot be verified.
# Prints one ok() per asset on success.
v8_seed_verified() {
  local version="${1:-}" urls url name want got dir seed tmp
  [ -n "$version" ] || { echo "v8_seed_verified: version required" >&2; return 1; }
  shift
  [ "$#" -gt 0 ] || { echo "v8_seed_verified: at least one target triple required" >&2; return 1; }
  v8_prebuilt_env_bypass && return 1
  urls="$(v8_mirror_asset_urls "$version" "$@")" || return 1
  dir="$(v8_cargo_home)" || return 1
  dir="$dir/.rusty_v8"
  mkdir -p "$dir" || { echo "v8_seed_verified: cannot create $dir" >&2; return 1; }
  while IFS= read -r url; do
    [ -n "$url" ] || continue
    name="${url##*/}"
    want="$(v8_expected_digest "$version" "$name")" || return 1
    seed="$dir/$(v8_seed_name "$url")"
    if [ -f "$seed" ]; then
      got="$(v8_sha256 "$seed")" || { echo "v8_seed_verified: cannot hash $seed" >&2; return 1; }
      if [ "$got" = "$want" ]; then
        v8__ok "v8 asset matches its pinned SHA-256 (cached): v${version}/${name}"
        continue
      fi
      echo "v8_seed_verified: cached $seed hashes to $got, not the pinned $want -- deleting it and fetching again" >&2
      rm -f "$seed" || { echo "v8_seed_verified: cannot delete $seed" >&2; return 1; }
    fi
    tmp="$seed.partial.$$"
    rm -f "$tmp"
    if ! curl -fsSL --retry 2 -o "$tmp" "$url"; then
      rm -f "$tmp"
      echo "v8_seed_verified: download failed: $url" >&2
      return 1
    fi
    if ! got="$(v8_sha256 "$tmp")"; then
      rm -f "$tmp"
      echo "v8_seed_verified: cannot hash the download of $url" >&2
      return 1
    fi
    if [ "$got" != "$want" ]; then
      rm -f "$tmp"
      echo "v8_seed_verified: $url hashes to $got, not the pinned $want (.cargo/rusty_v8-assets.sha256) -- refused and deleted. The release (RUSTY_V8_MIRROR) is not serving the bytes that were pinned" >&2
      return 1
    fi
    mv -f "$tmp" "$seed" || { rm -f "$tmp"; echo "v8_seed_verified: cannot move the verified download into $seed" >&2; return 1; }
    v8__ok "v8 asset matches its pinned SHA-256 (fetched): v${version}/${name}"
  done <<<"$urls"
}

# v8_lib_stem -- the static lib this shell's OS links: rusty_v8 (.lib) under
# Git Bash / MSYS / Cygwin on Windows, librusty_v8 (.a) everywhere else. A
# cargo output dir shared with WSL also holds the other OS's lib; that one is
# not what this build linked, so it is not this check's to judge.
v8_lib_stem() {
  case "$(uname -s)" in
    MINGW* | MSYS* | CYGWIN*) printf '%s\n' rusty_v8 ;;
    *) printf '%s\n' librusty_v8 ;;
  esac
}

# v8_host_path <path> -- a path a build script printed, in this shell's
# spelling (a Windows C:\... under Git Bash).
v8_host_path() {
  if command -v cygpath >/dev/null 2>&1; then cygpath -u "$1"; else printf '%s\n' "$1"; fi
}

# v8_digest_lib_name <version> <stem> <digest> [manifest] -- the pinned
# decompressed lib (v<version>/<stem>_release_<triple>.lib|.a) whose digest is
# <digest>, or 1. How a linked lib is identified: by its bytes, because a lib
# build.rs copied from a cargo-home seed has NO .sum receipt beside it
# (download_file returns before writing one) -- only a real download writes it.
v8_digest_lib_name() {
  local version="${1:-}" stem="${2:-}" digest="${3:-}" manifest="${4:-}" hits
  [ -n "$manifest" ] || manifest="$(v8_digest_manifest)"
  [ -n "$version" ] && [ -n "$stem" ] && [ -n "$digest" ] && [ -f "$manifest" ] || return 1
  hits="$(tr -d '\r' < "$manifest" | awk -v d="$digest" -v p="v${version}/${stem}_release_" '
    substr($0, 1, 1) != "#" && $1 == d && index($2, p) == 1 && $2 !~ /\.gz$/ {
      sub(/^v[^\/]*\//, "", $2); print $2
    }')"
  [ -n "$hits" ] || return 1
  case "$hits" in *$'\n'*) return 1 ;; esac
  printf '%s\n' "$hits"
}

# v8_build_outputs <cargo-output-dir> -- every saved stdout of a V8 binding
# crate's build script under that dir: <dir>/build/<pkg>/<hash>/run/stdout
# (cargo >= 1.100) and <dir>/build/<pkg>-<hash>/output (older cargo), for
# <pkg> = oam_v8 and v8 (cargo names the dir after the PACKAGE). Both names
# are globbed so a dir that still holds a pre-switch run is judged too; the
# caller keeps only the runs that produced the lib it is checking.
v8_build_outputs() {
  local f
  for f in "$1"/build/oam_v8/*/run/stdout "$1"/build/oam_v8-*/output \
    "$1"/build/v8/*/run/stdout "$1"/build/v8-*/output; do
    if [ -f "$f" ]; then printf '%s\n' "$f"; fi
  done
  return 0
}

# assert_v8_linked_digests <version> <cargo-output-dir>... -- 0 with ok()
# lines when, in EVERY given dir (target/debug, target/release,
# target/<triple>/release, ...):
#   * the static lib this OS links (v8_lib_stem) is there, and hashes to a
#     pinned v<version> lib -- identified by its bytes, so a lib copied from a
#     seed (no .sum receipt) and one downloaded earlier (a receipt) are judged
#     the same way, by what they are;
#   * at least one v8 build-script output in the dir names that lib's asset
#     ("static lib URL: <mirror base>/v<version>/<lib>.gz", the whole URL),
#     and for every such run the binding it
#     told rustc to compile (cargo:rustc-env=RUSTY_V8_SRC_BINDING_PATH=...)
#     hashes to its pinned digest, and was NOT downloaded by build.rs (a
#     "Downloading .../src_binding_*" line): a run that downloaded compiled
#     bytes nobody hashed, whatever the file holds now, so it fails until
#     `cargo clean -p <v8_locked_package>` makes build.rs copy the verified
#     seed instead.
# Reading the path from the run's own output, not a registry glob, is what
# covers a binding redirected by a cargo config [env] table, and a registry
# copy another target dir rewrote after this one compiled. 1, with the reason
# on stderr, otherwise. Prints nothing on stdout unless every check passed.
assert_v8_linked_digests() {
  local version="${1:-}" base dir obj stem ext lib got libname triple want out outs bind seen msg pkg url
  local -a oks=()
  [ -n "$version" ] || { echo "assert_v8_linked_digests: version required" >&2; return 1; }
  shift
  [ "$#" -gt 0 ] || { echo "assert_v8_linked_digests: at least one cargo output dir required" >&2; return 1; }
  v8_prebuilt_env_bypass && return 1
  base="$(v8_mirror_config_base)" || { echo "assert_v8_linked_digests: no RUSTY_V8_MIRROR in .cargo/config.toml" >&2; return 1; }
  if v8_mirror_env_bypass "$base"; then
    echo "assert_v8_linked_digests: RUSTY_V8_MIRROR is set in this environment ($RUSTY_V8_MIRROR) and overrides .cargo/config.toml's $base -- unset it" >&2
    return 1
  fi
  stem="$(v8_lib_stem)"
  case "$stem" in rusty_v8) ext=lib ;; *) ext=a ;; esac
  for dir in "$@"; do
    obj="$dir/build/gn_out/obj"
    lib="$obj/$stem.$ext"
    if [ ! -f "$lib" ]; then
      echo "assert_v8_linked_digests: no $stem.$ext in $obj -- the prebuilt was never fetched into this output dir" >&2
      return 1
    fi
    got="$(v8_sha256 "$lib")" || { echo "assert_v8_linked_digests: cannot hash $lib" >&2; return 1; }
    if ! libname="$(v8_digest_lib_name "$version" "$stem" "$got")"; then
      echo "assert_v8_linked_digests: $lib hashes to $got, which is no pinned v${version} lib in $(v8_digest_manifest) -- the linked V8 is not a pinned prebuilt. Delete $obj and rebuild" >&2
      return 1
    fi
    oks+=("linked V8 matches its pinned SHA-256: $lib (v${version}/${libname})")
    triple="${libname#"${stem}_release_"}"
    triple="${triple%".$ext"}"
    want="$(v8_expected_digest "$version" "src_binding_release_${triple}.rs")" || return 1
    outs="$(v8_build_outputs "$dir")"
    url="${base}/v${version}/${libname}.gz"
    seen=0
    while IFS= read -r out; do
      [ -n "$out" ] || continue
      # Only the runs that produced THIS lib (a dir can hold host and target
      # runs, and stale ones from older fingerprints). Matched on the whole
      # URL -- base, version and name -- because the lib NAME carries no
      # version: a run left behind by an earlier pin (another mirror base, an
      # older v8, or the other binding crate's build/v8/ dir, which `cargo
      # clean -p oam_v8` never removes) names the same file and must not be
      # judged as this build's.
      tr -d '\r' < "$out" | grep -qxF "static lib URL: $url" || continue
      seen=1
      if tr -d '\r' < "$out" | grep -q '^Downloading .*/src_binding_'; then
        pkg="$(v8_locked_package 2>/dev/null)" || pkg=oam_v8
        echo "assert_v8_linked_digests: $out shows v8's build.rs DOWNLOADED its src_binding itself (no hash check) -- run 'cargo clean -p $pkg' for $dir and rebuild, so build.rs copies the verified seed" >&2
        return 1
      fi
      bind="$(tr -d '\r' < "$out" | sed -n 's/^cargo:rustc-env=RUSTY_V8_SRC_BINDING_PATH=//p' | tail -n1)"
      if [ -z "$bind" ]; then
        echo "assert_v8_linked_digests: $out names no RUSTY_V8_SRC_BINDING_PATH -- cannot tell which binding was compiled" >&2
        return 1
      fi
      bind="$(v8_host_path "$bind")"
      got="$(v8_sha256 "$bind")" || { echo "assert_v8_linked_digests: cannot hash $bind (named by $out)" >&2; return 1; }
      if [ "$got" != "$want" ]; then
        echo "assert_v8_linked_digests: $bind (the binding $out compiled) hashes to $got, not the pinned $want -- the compiled V8 binding is not the pinned one" >&2
        return 1
      fi
      oks+=("V8 src_binding matches its pinned SHA-256: $bind")
    done <<<"$outs"
    if [ "$seen" = 0 ]; then
      echo "assert_v8_linked_digests: no v8 build-script output under $dir/build names ${libname}.gz -- cannot tell which binding was compiled" >&2
      return 1
    fi
  done
  for msg in "${oks[@]}"; do
    v8__ok "$msg"
  done
}

# v8_digests_cover <version> <target>... -- 0 when the manifest pins every
# asset a build of the given triples fetches, plus each decompressed lib; 1
# with each missing name on stderr. Local and instant: the release preflight's
# check that a `cargo update -p oam_v8` did not outrun the manifest.
v8_digests_cover() {
  local version="${1:-}" names name rc=0
  [ -n "$version" ] || { echo "v8_digests_cover: version required" >&2; return 1; }
  shift
  names="$(v8_mirror_asset_names "$version" "$@")" || return 1
  while IFS= read -r name; do
    [ -n "$name" ] || continue
    v8_expected_digest "$version" "$name" >/dev/null || rc=1
    case "$name" in
      *.gz) v8_expected_digest "$version" "${name%.gz}" >/dev/null || rc=1 ;;
    esac
  done <<<"$names"
  return "$rc"
}
