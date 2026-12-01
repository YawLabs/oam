#!/usr/bin/env bash
# Promote CHANGELOG.md's [Unreleased] entries to a dated heading for a release.
#
# Why this exists: release-local.sh checked only that [Unreleased] was
# non-empty, and nothing ever moved those entries under a version heading. So
# every release from 0.15.1 on left its notes in [Unreleased], and by 0.16.4 six
# shipped versions had no heading at all and one 1100-line block held them all.
# Backfilled once before (d2632ae, 0.12.0 through 0.15.0), which is how we know
# it recurs. The preflight now refuses a release whose entries are still under
# [Unreleased]; this is the one command that fixes that.
#
# Idempotent, and it REPAIRS a hand promotion: when `## [x.y.z]` already exists
# (renamed by hand from [Unreleased], or a re-run after a failed release) the
# entries are left where they are, but the compare links at the foot are made
# right -- exactly one `[Unreleased]: .../compare/vX.Y.Z...HEAD` and one
# `[X.Y.Z]: .../compare/vPREV...vX.Y.Z` -- and an empty `## [Unreleased]`
# heading is put back above it for the next cycle if the rename removed it.
# A file that is already right is left byte-identical ("nothing to do").
# release-local.sh runs this in its preflight and commits the result, so
# neither state needs a hand fix any more.
#
#   scripts/changelog-release.sh 0.16.5            # dated today
#   scripts/changelog-release.sh 0.16.5 2026-09-21 # dated explicitly
set -euo pipefail

version="${1:?usage: changelog-release.sh <version> [YYYY-MM-DD]   (e.g. 0.16.5)}"
version="${version#v}"
date="${2:-$(date +%F)}"
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
file="$repo_root/CHANGELOG.md"

[ -f "$file" ] || { echo "no CHANGELOG.md at $file" >&2; exit 1; }
# Regexes, not case globs: a glob's `*` matches anything, so `1a.2b.3c` or
# `0.16.5 oops` would pass a `[0-9]*.[0-9]*.[0-9]*` pattern and land in the
# heading and the compare links. An optional pre-release suffix (0.17.0-rc.1)
# is allowed, as the compare-link scan below already expects.
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] \
  || { echo "'$version' is not a x.y.z version" >&2; exit 1; }
# Shape plus month 01-12 and day 01-31; per-month day counts are not checked.
[[ "$date" =~ ^[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])$ ]] \
  || { echo "'$date' is not a YYYY-MM-DD date" >&2; exit 1; }

# Headings are matched LITERALLY: a version spliced into a regex would let each
# of its dots match any character.
has_heading() {
  awk -v head="## [$1]" 'index($0, head) == 1 { found = 1; exit } END { exit !found }' "$2"
}

tmp="$(mktemp)"
trap 'rm -f "$tmp" "$tmp.2"' EXIT

if has_heading "$version" "$file"; then
  promoted=0
  # The version this one follows: the next version heading BELOW ours.
  prev="$(awk -v head="## [$version]" '
    !inside && index($0, head) == 1 { inside = 1; next }
    inside && /^##[[:space:]]*\[[0-9]/ {
      s = $0; sub(/^##[[:space:]]*\[/, "", s); sub(/\].*$/, "", s); print s; exit
    }
  ' "$file")"
  # Put back an empty [Unreleased] heading if the hand rename took it away,
  # directly above ours, so the next cycle has somewhere to write.
  if awk '/^#+[[:space:]]*\[?[Uu]nreleased\]?/ { found = 1; exit } END { exit !found }' "$file"; then
    cp "$file" "$tmp"
  else
    awk -v head="## [$version]" '
      !done && index($0, head) == 1 { print "## [Unreleased]"; print ""; done = 1 }
      { print }
    ' "$file" > "$tmp"
  fi
else
promoted=1

# The heading first: the body scan below cannot tell a missing heading from an
# empty section -- both read as no entries -- and "write them" sends the author
# to fill in a section the file does not have.
awk '/^#+[[:space:]]*\[?[Uu]nreleased\]?/ { found = 1; exit } END { exit !found }' "$file" \
  || { echo "found no [Unreleased] heading to put [${version}] under -- CHANGELOG.md is unchanged" >&2; exit 1; }

body="$(awk '
  /^#+[[:space:]]*\[?[Uu]nreleased\]?/ { inside = 1; next }
  inside && /^#+[[:space:]]/ && !/^###[[:space:]]/ { exit }
  inside && /^###[[:space:]]/ { next }
  inside { print }
' "$file" | tr -d '[:space:]')"
[ -n "$body" ] || { echo "[Unreleased] has no entries -- write them before releasing $version" >&2; exit 1; }

# The version this one follows, for the compare link: whatever sits between the
# brackets of the first version heading below [Unreleased], read before ours is
# inserted. Taken whole, so a pre-release such as 0.17.0-rc.1 survives intact.
prev="$(awk '/^##[[:space:]]*\[[0-9]/ {
  s = $0; sub(/^##[[:space:]]*\[/, "", s); sub(/\].*$/, "", s); print s; exit
}' "$file")"

# Insert the version heading directly under [Unreleased], which keeps every
# entry where it is and leaves [Unreleased] empty for the next cycle. The
# heading is found at any depth, as the release gate and the checks above
# find it. Judged by its effect, like the link rewrites below: with the heading
# checked above, a miss here would mean this regex and that one had drifted.
awk -v v="$version" -v d="$date" '
  { print }
  !done && /^#+[[:space:]]*\[?[Uu]nreleased\]?/ { print ""; print "## [" v "] - " d; done = 1 }
' "$file" > "$tmp"
has_heading "$version" "$tmp" \
  || { echo "inserting the [${version}] heading under [Unreleased] did not take effect -- CHANGELOG.md is unchanged" >&2; exit 1; }
fi

# Link references, matched literally as the headings are: the new version's
# above the previous version's, and [Unreleased] moved on to compare from it.
# Any existing `[x.y.z]:` line for THIS version is dropped first (a hand edit
# may have written it wrong, or twice), and only the first `[Unreleased]:`
# line is kept, so the result is the one right line of each.
#
# Each rewrite is judged by its EFFECT: the line it must have produced is
# looked for in its output, exactly once. awk exits 0 whether or not any line
# matched, so `&& mv` after it only ever caught a failed process -- a file
# missing either link line used to get its heading, no link, and a clean exit,
# while the commit that shipped this claimed the opposite.
link_landed() { # link_landed <line> <file> <what is missing>
  case "$(grep -cFx -- "$1" "$2" || true)" in
    1) return 0 ;;
    0) echo "$3 -- CHANGELOG.md is unchanged" >&2; return 1 ;;
    *) echo "rewriting the link references would leave more than one '$1' line -- CHANGELOG.md is unchanged" >&2; return 1 ;;
  esac
}

if [ -n "$prev" ]; then
  version_link="[${version}]: https://github.com/YawLabs/oam/compare/v${prev}...v${version}"
  awk -v v="$version" -v p="$prev" '
    index($0, "[" v "]:") == 1 { next }
    !done && index($0, "[" p "]:") == 1 {
      print "[" v "]: https://github.com/YawLabs/oam/compare/v" p "...v" v
      done = 1
    }
    { print }
  ' "$tmp" > "$tmp.2" || { echo "could not rewrite the link references -- CHANGELOG.md is unchanged" >&2; exit 1; }
  link_landed "$version_link" "$tmp.2" \
    "CHANGELOG.md has no '[${prev}]:' link reference to put [${version}]'s above (the compare links at the foot of the file) -- add it, then re-run" \
    || exit 1
  mv "$tmp.2" "$tmp"
fi
unreleased_link="[Unreleased]: https://github.com/YawLabs/oam/compare/v${version}...HEAD"
awk -v v="$version" '
  index(tolower($0), "[unreleased]:") == 1 {
    if (!seen) print "[Unreleased]: https://github.com/YawLabs/oam/compare/v" v "...HEAD"
    seen = 1
    next
  }
  { print }
' "$tmp" > "$tmp.2" || { echo "could not rewrite the link references -- CHANGELOG.md is unchanged" >&2; exit 1; }
link_landed "$unreleased_link" "$tmp.2" \
  "CHANGELOG.md has no '[Unreleased]:' link reference to move on to v${version} (the compare links at the foot of the file) -- add it, then re-run" \
  || exit 1
mv "$tmp.2" "$tmp"

if cmp -s "$tmp" "$file"; then
  echo "CHANGELOG.md already has a [${version}] heading and its compare links -- nothing to do"
  exit 0
fi
cp "$tmp" "$file"
if [ "$promoted" = "1" ]; then
  echo "CHANGELOG.md: [Unreleased] -> ## [${version}] - ${date}${prev:+ (compare link from v$prev)}"
else
  echo "CHANGELOG.md: [${version}] was already promoted -- repaired its compare links${prev:+ (from v$prev)} and the [Unreleased] heading"
fi
echo "next: git add CHANGELOG.md && git commit -m \"docs(changelog): release ${version}\""
