#!/usr/bin/env bash
# =============================================================================
# Regenerate .cargo/rusty_v8-assets.sha256 for a v8 version: the SHA-256 of
# every rusty_v8 prebuilt asset an oam build links (lib/v8-mirror.sh reads it).
#
# Usage (from anywhere in the repo):
#   scripts/v8-asset-digests.sh <X.Y.Z>     # the LOCKED v8 version (Cargo.lock)
#
# Run it as part of a v8 bump, AFTER re-mirroring the release (the recipe is in
# .cargo/config.toml) and BEFORE the first build. For every triple below it
# streams the lib .gz and the src_binding from the COMMITTED mirror base and
# records three digests: the .gz, the static lib it decompresses to, and the
# binding. Nothing is kept on disk.
#
# It refuses to write unless two independent statements about the bytes agree
# with what it measured: GitHub's own digest for the asset on the YawLabs
# mirror release AND on denoland's original release (gh api ... .assets[].digest).
# The mirror is a copy; denoland's release is the source it was copied from. A
# mismatch on either means the copy and the source disagree, and pinning
# whichever one we happened to download would bake the disagreement in.
#
# The existing comment header of the manifest is kept; every data line is
# replaced, so a manifest only ever pins one version (the locked one).
#
# Needs: curl, gzip, sha256sum or shasum, gh (authenticated), awk.
# =============================================================================
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
# shellcheck source=lib/v8-mirror.sh
. scripts/lib/v8-mirror.sh

die(){ echo "v8-asset-digests: $*" >&2; exit 1; }

VERSION="${1:-}"
case "$VERSION" in
  "" | *[!0-9.]*) die "usage: scripts/v8-asset-digests.sh <X.Y.Z> (the locked v8 version; got '${VERSION}')" ;;
esac
LOCKED="$(v8_locked_version)" || die "could not read the locked v8 version from Cargo.lock"
[ "$VERSION" = "$LOCKED" ] \
  || die "Cargo.lock locks v8 $LOCKED, not $VERSION -- the manifest must pin the version builds actually use"

# Every triple an oam build fetches the prebuilt for: the five release legs
# (release-local.sh) plus aarch64-unknown-linux-gnu, which WSL on the arm64
# Windows box builds for the linux conformance step.
TRIPLES=(
  x86_64-pc-windows-msvc
  aarch64-pc-windows-msvc
  aarch64-apple-darwin
  x86_64-apple-darwin
  x86_64-unknown-linux-gnu
  aarch64-unknown-linux-gnu
)

MANIFEST="$(v8_digest_manifest)"
BASE="$(v8_mirror_config_base)" || die "no RUSTY_V8_MIRROR in .cargo/config.toml"
v8_mirror_env_bypass "$BASE" && die "RUSTY_V8_MIRROR is set in this environment ($RUSTY_V8_MIRROR) -- unset it"

# The mirror's owner/repo, from its releases/download base URL.
MIRROR_REPO="$(printf '%s\n' "$BASE" | sed -n 's#^https://github.com/\([^/]*/[^/]*\)/releases/download$#\1#p')"
[ -n "$MIRROR_REPO" ] || die "cannot read a GitHub owner/repo from $BASE"
SOURCE_REPO="denoland/rusty_v8"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

api_digests() { # api_digests <owner/repo> -> "<hex> <name>" per asset
  gh api "repos/$1/releases/tags/v${VERSION}" --jq '.assets[] | "\(.digest) \(.name)"' \
    | sed -n 's/^sha256:\([0-9a-f]\{64\}\) /\1 /p'
}
api_digests "$MIRROR_REPO" > "$TMP/mirror.api" || die "could not list $MIRROR_REPO v$VERSION assets"
api_digests "$SOURCE_REPO" > "$TMP/source.api" || die "could not list $SOURCE_REPO v$VERSION assets"
[ -s "$TMP/mirror.api" ] || die "$MIRROR_REPO v$VERSION reports no sha256 asset digests"
[ -s "$TMP/source.api" ] || die "$SOURCE_REPO v$VERSION reports no sha256 asset digests"

api_lookup() { # api_lookup <file> <name>
  awk -v n="$2" '$2 == n { print $1; exit }' "$1"
}

check_both() { # check_both <name> <measured-hex>
  local m s
  m="$(api_lookup "$TMP/mirror.api" "$1")"
  s="$(api_lookup "$TMP/source.api" "$1")"
  [ "$m" = "$2" ] || die "$1: measured $2, but $MIRROR_REPO reports ${m:-no digest}"
  [ "$s" = "$2" ] || die "$1: measured $2, but $SOURCE_REPO reports ${s:-no digest} -- the mirror does not hold the source's bytes"
}

hash_stdin() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi | awk '{ print $1 }'
}

: > "$TMP/lines"
for t in "${TRIPLES[@]}"; do
  case "$t" in
    *windows*) lib="rusty_v8_release_${t}.lib" ;;
    *)         lib="librusty_v8_release_${t}.a" ;;
  esac
  bind="src_binding_release_${t}.rs"
  echo "hashing v${VERSION}/${lib}.gz ..." >&2
  curl -fsSL --retry 2 -o "$TMP/asset.gz" "$BASE/v${VERSION}/${lib}.gz" || die "download failed: ${lib}.gz"
  gz="$(hash_stdin < "$TMP/asset.gz")"
  raw="$(gzip -dc < "$TMP/asset.gz" | hash_stdin)"
  rm -f "$TMP/asset.gz"
  rs="$(curl -fsSL --retry 2 "$BASE/v${VERSION}/${bind}" | hash_stdin)" || die "download failed: ${bind}"
  check_both "${lib}.gz" "$gz"
  check_both "$bind" "$rs"
  printf '%s  v%s/%s\n' "$gz" "$VERSION" "${lib}.gz" "$raw" "$VERSION" "$lib" "$rs" "$VERSION" "$bind" >> "$TMP/lines"
done

{
  if [ -f "$MANIFEST" ]; then
    tr -d '\r' < "$MANIFEST" | awk 'substr($0, 1, 1) == "#"'
  fi
  cat "$TMP/lines"
} > "$TMP/manifest"
mv -f "$TMP/manifest" "$MANIFEST"
echo "wrote $MANIFEST ($(wc -l < "$TMP/lines" | tr -d ' ') digests for v${VERSION}); review the diff and commit it with the Cargo.lock bump" >&2
