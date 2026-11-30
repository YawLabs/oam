#!/usr/bin/env bash
# =============================================================================
# Regenerate .cargo/rusty_v8-assets.sha256 for an oam_v8 version: the SHA-256
# of every prebuilt V8 asset an oam build links (lib/v8-mirror.sh reads it).
#
# Usage (from anywhere in the repo):
#   scripts/v8-asset-digests.sh <X.Y.Z>     # the LOCKED oam_v8 version (Cargo.lock)
#
# Run it as part of an oam_v8 bump, AFTER publishing that version's release on
# YawLabs/oam_v8 (the recipe is in .cargo/config.toml) and BEFORE the first
# build. For every published triple (lib/v8-mirror.sh, v8_published_triples)
# it streams the lib .gz and the src_binding from the COMMITTED release base
# and records three digests: the .gz, the static lib it decompresses to, and
# the binding. Nothing is kept on disk.
#
# It refuses to write unless two independent statements about each asset's
# bytes agree with what it measured:
#   1. GitHub's own digest for the asset on the release (gh api ...
#      .assets[].digest), computed by GitHub from the bytes it stores; and
#   2. the release's own SHA256SUMS asset, written by whoever built and
#      published the release from the files they uploaded. SHA256SUMS is
#      itself checked against GitHub's digest for it before a line of it is
#      believed.
# The publisher's list is the build's word for what it produced; GitHub's
# digest is the host's word for what it holds. An asset replaced after
# publishing makes the two disagree, and pinning whichever bytes we happened
# to download would bake the disagreement in.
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
  "" | *[!0-9.]*) die "usage: scripts/v8-asset-digests.sh <X.Y.Z> (the locked oam_v8 version; got '${VERSION}')" ;;
esac
LOCKED="$(v8_locked_version)" || die "could not read the locked V8 binding-crate version from Cargo.lock"
[ "$VERSION" = "$LOCKED" ] \
  || die "Cargo.lock locks the V8 binding crate at $LOCKED, not $VERSION -- the manifest must pin the version builds actually use"

# Every triple the release publishes a prebuilt for: oam's five release legs
# plus aarch64-unknown-linux-gnu (WSL on the arm64 Windows release box).
mapfile -t TRIPLES < <(v8_published_triples)
[ "${#TRIPLES[@]}" -gt 0 ] || die "v8_published_triples listed no triples"

MANIFEST="$(v8_digest_manifest)"
BASE="$(v8_mirror_config_base)" || die "no RUSTY_V8_MIRROR in .cargo/config.toml"
v8_mirror_env_bypass "$BASE" && die "RUSTY_V8_MIRROR is set in this environment ($RUSTY_V8_MIRROR) -- unset it"

# The release's owner/repo, from its releases/download base URL.
RELEASE_REPO="$(printf '%s\n' "$BASE" | sed -n 's#^https://github.com/\([^/]*/[^/]*\)/releases/download$#\1#p')"
[ -n "$RELEASE_REPO" ] || die "cannot read a GitHub owner/repo from $BASE"
SUMS_NAME="SHA256SUMS"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

hash_stdin() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi | awk '{ print $1 }'
}

# one_digest <file> <name> <who> -- the single digest <who> states for <name>
# in a "<hex> <name>" file. None, several, or a value that is not 64
# lowercase hex digits is a refusal, not a pick.
one_digest() {
  local hits
  hits="$(awk -v n="$2" '$2 == n { print $1 }' "$1")"
  case "$hits" in
    "") die "$2: $3 states no sha256 for it" ;;
    *$'\n'*) die "$2: $3 states more than one sha256 for it" ;;
    *[!0-9a-f]*) die "$2: $3's sha256 for it is not lowercase hex" ;;
  esac
  [ "${#hits}" = 64 ] || die "$2: $3's sha256 for it is not 64 hex digits"
  printf '%s\n' "$hits"
}

# Witness 1: GitHub's per-asset digests, "<hex> <name>" per asset.
API_WHO="GitHub's asset list for $RELEASE_REPO v$VERSION"
gh api "repos/$RELEASE_REPO/releases/tags/v${VERSION}" --jq '.assets[] | "\(.digest) \(.name)"' \
  > "$TMP/api.raw" || die "could not list $RELEASE_REPO v$VERSION assets"
sed -n 's/^sha256:\([0-9a-f]\{64\}\) /\1 /p' "$TMP/api.raw" > "$TMP/api"
[ -s "$TMP/api" ] || die "$RELEASE_REPO v$VERSION reports no sha256 asset digests"

# Witness 2: the release's SHA256SUMS, checked against GitHub's digest for it
# before a single line of it is believed. Lines are `<hex>  <name>` or
# `<hex> *<name>` (sha256sum's text and binary modes), CRLF-tolerant.
SUMS_WHO="the release's $SUMS_NAME"
curl -fsSL --retry 2 -o "$TMP/sums.raw" "$BASE/v${VERSION}/${SUMS_NAME}" \
  || die "download failed: ${SUMS_NAME} -- every oam_v8 release must publish one"
sums_api="$(one_digest "$TMP/api" "$SUMS_NAME" "$API_WHO")"
sums_got="$(hash_stdin < "$TMP/sums.raw")"
[ "$sums_got" = "$sums_api" ] \
  || die "${SUMS_NAME}: measured $sums_got, but $RELEASE_REPO reports $sums_api -- the checksum list is not the file the release holds"
tr -d '\r' < "$TMP/sums.raw" | awk 'NF == 2 { n = $2; sub(/^\*/, "", n); print $1, n }' > "$TMP/sums"

check_both() { # check_both <name> <measured-hex>
  local a s
  a="$(one_digest "$TMP/api" "$1" "$API_WHO")"
  s="$(one_digest "$TMP/sums" "$1" "$SUMS_WHO")"
  [ "$a" = "$2" ] || die "$1: measured $2, but $RELEASE_REPO reports $a"
  [ "$s" = "$2" ] || die "$1: measured $2, but $SUMS_WHO says $s -- the release holds bytes its publisher did not list"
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
  raw="$(gzip -dc < "$TMP/asset.gz" | hash_stdin)" || die "${lib}.gz does not decompress"
  rm -f "$TMP/asset.gz"
  curl -fsSL --retry 2 -o "$TMP/bind.rs" "$BASE/v${VERSION}/${bind}" || die "download failed: ${bind}"
  rs="$(hash_stdin < "$TMP/bind.rs")"
  rm -f "$TMP/bind.rs"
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
