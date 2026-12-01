# shellcheck shell=bash
# =============================================================================
# The deno-free gate: what is still left of Deno in oam's build graph.
#
#   deno_free_findings <repo-root> [oam_v8-checkout]
#       One line per remaining Deno dependency on stdout, LC_ALL=C sorted:
#           kind<TAB>where<TAB>what
#       Returns 0 when there are none, 1 when there are some, 2 when an input
#       could not be read (the findings it did make are still printed, but the
#       list is incomplete -- never a clean result). Lines a reviewed
#       `deno-free: allow` marker exempts go to stderr, never silently away.
#   deno_free_mode <repo-root>
#       The gate's mode from the COMMITTED <repo-root>/deno-free.mode: prints
#       `report` or `enforce`; returns 2 when the file is missing or holds
#       anything else (fail closed -- a typo must not read as "report").
#   deno_free_gate <mode> <repo-root> [oam_v8-checkout]
#       report:  every finding as a warn line plus a count; returns 0 always.
#       enforce: returns 1 on any finding, 2 when an input could not be read,
#                0 (with one ok line) when the graph is Deno-free.
#       Any other <mode> returns 2.
#
# Why the mode is a file and not an environment variable: flipping the gate
# to enforce must be a one-line reviewed diff, and an env var is exactly the
# kind of switch a leg's environment carries silently (the RUSTY_V8_MIRROR
# bypass in lib/v8-mirror.sh's header is the precedent).
#
# Design: the build graph comes from cargo's own resolver, not from parsing
# ----------------------------------------------------------------------------
# `cargo metadata --format-version 1 --locked`, run in <repo-root> (so the
# repo's .cargo/config source replacements apply), lists every package of
# the locked graph for EVERY target platform, with its source, manifest
# fields and targets. That answers, without reading a Cargo.toml or
# Cargo.lock ourselves:
#   * which crates are in the graph and where each one came from;
#   * where each crate's build script is (the `custom-build` target's
#     src_path -- `build = "..."`, the default build.rs, a build/main.rs);
#   * where the registry copy / git checkout / path package lives.
# It also fails closed for free: a locked crate cargo cannot read (no
# registry copy offline, no git checkout, a stale lock under --locked) makes
# cargo metadata fail, and that is rc 2 here. ci-local.sh runs `cargo fetch
# --locked` first, so on a CI box it never has to reach the network.
# The JSON is reduced to tab-separated records by jq when it is on PATH (it
# ships with macOS 15+), else by node (ci-local.sh already needs node for
# conformance); with neither, rc 2.
#
# Kinds
# -----
#   crate  A package of the locked graph whose upstream is Deno-owned:
#          * a registry package (registry+ or sparse+, any registry) whose
#            name is on DF_DENO_CRATES, or whose manifest names Deno in
#            `repository` / `homepage` / `documentation` (a
#            github.com/denoland/ or deno.land / deno.com URL) or `authors`
#            ("the Deno authors", an @deno.land / @deno.com address) -- the
#            manifest test catches a NEW Deno crate without a list edit;
#          * a git package whose source is under github.com/denoland/.
#          Path and non-denoland git packages are never name-matched:
#          oam_v8 depending on itself is the point (their build scripts are
#          scanned below). A source kind other than registry+, sparse+, git+
#          or none = rc 2. where = `Cargo.lock` (name+version identify it).
#          For the oam_v8-checkout argument (read with --no-deps: it is not
#          in oam's graph yet) a DECLARED git dependency under denoland is a
#          crate finding at its manifest.
#   tool   A build script that runs a Deno binary. Scanned: the WHOLE
#          directory tree that holds each build script (from metadata; for
#          the usual root build.rs that is the crate's whole package dir),
#          *.rs plus the scripts a build script can hand off to (*.sh *.bash
#          *.py *.ps1 *.psm1 *.bat *.cmd), target/ .git/ node_modules/
#          pruned -- for every package of the graph (repo, registry copy,
#          git checkout, out-of-repo path) and the oam_v8 checkout. There is
#          no mod / #[path] / include! following: the whole dir is read.
#          The rule is deliberately simple and conservative, COMMENTS
#          INCLUDED, case-sensitive (a program is `deno`; "Deno serializer:"
#          in an error message is prose; `deno` here also means a Windows
#          shim, deno.exe / .cmd / .bat / .ps1, any case of the extension): a
#          string literal that is `deno` / a path ending in /deno or \deno,
#          or starts with `deno ` (an argv string like "deno run x.ts") -- in
#          .rs only "..." delimits a string; in the other files ' " and ` do
#          -- or `deno` in shell command position (line start, after
#          | ; & ( { ) ` or exec/command/which/env/xargs/sudo/npx/if/while/
#          then/do/!/sh -c/cmd /c..., with NAME=value prefixes and an opening
#          quote between; a shell named by path, /bin/sh -c or
#          C:\Windows\System32\cmd.exe /c or /usr/bin/env, counts too): in a
#          non-.rs file on the line, in a .rs file inside each string literal
#          ("..." with its escapes undone, r#"..."# as written: the string a
#          build script hands to sh -c / cmd /c). v8 150's
#          downloader tries `which("deno")` before python and curl -- the
#          case this kind exists for. A false positive (a data list ["node", "deno"], a
#          quoted "deno" in a comment) is accepted: mark the line.
#          The repo's own scripts/ get the same rule on code lines only.
#   url    A Deno origin the build can fetch from, in what metadata cannot
#          see: the build-script dirs above, the repo's scripts/, every
#          .cargo/config[.toml] and .gitmodules in the repo and the oam_v8
#          checkout, the .gitmodules at each git dependency's checkout root
#          (cargo fetches submodules; whether or not it has a build script), and the git config ([url] insteadOf
#          headers and [submodule] urls only -- not remotes; a worktree's
#          shared config is found by `git rev-parse --git-common-dir`).
#          Counted on a CODE line (a line not starting with the file's
#          comment marker; a leading closed /* .. */ is skipped) in a
#          fetchable shape: a github.com/denoland/ (githubusercontent, api
#          repos/) URL in any scheme, a deno.land / deno.com URL, an
#          owner/repo after --repo / -R / clone, or a whole `"denoland/x"`
#          / `=denoland/x` value. Prose that names denoland in an echo is
#          attribution. On a COMMENT line it counts only as a command: an
#          odd number of backticks before it on that line (an open code
#          span), or the comment text indented 4+ spaces (a recipe block).
#          Excluded from scripts/: scripts/test-*.sh, scripts/fixtures/,
#          docs (*.md *.txt LICENSE* NOTICE* CHANGELOG*) and this file.
#
# where = <path>:<line> relative to the workspace root, oam_v8:<path>:<line>,
# registry:<name>-<version>/<path>:<line>, git:<repo>@<rev>/<path>:<line>
# (git:<name>-<version>/ when the source is replaced by a vendored dir), or
# path:<name>-<version>/<path>:<line> for a path package outside the repo.
#
# The allow marker: a line containing `deno-free: allow` is not a finding;
# it is printed to stderr as `deno_free_findings: allowed by marker: ...` on
# every run, so an exemption is a visible, reviewed diff. A false positive in
# a third-party crate cannot carry one: widen the rule here instead, in review.
#
# Known limits (a text scan over a resolved graph, not a build trace): a URL
# or command BUILT at run time (ORG="deno"; ORG="${ORG}land") is not seen; a
# reference split by a line continuation, or a code span wrapped over two
# comment lines, is not joined; a '#' line inside a multi-line shell string
# reads as a comment; a script without one of the extensions above that a
# build script runs is not read; git config outside the scanned trees
# (~/.gitconfig, include files) and cargo config outside the repo
# ($CARGO_HOME/config.toml) are not read.
#
# Same convention as lib/build-locks.sh and lib/v8-mirror.sh: sourced, never
# executed. All functions RETURN status rather than exiting; the caller owns
# ok()/warn()/ko(). Bash 3.2-safe (the mac leg's /bin/bash): no associative
# arrays, no mapfile, no ${x,,}; the awk is POSIX (no interval expressions,
# no gensub, no IGNORECASE -- mawk and BSD awk run it); grep uses only
# -r -n -H -I -i -e --include --exclude --exclude-dir (BSD grep has them).
# =============================================================================

# Crate names that are Deno's whatever their manifest says. `deno_*` is a
# prefix. The manifest test is the safety net; this list is the floor.
DF_DENO_CRATES="v8 urlpattern serde_v8 deno_* fastwebsockets import_map eszip"

# Metadata JSON -> records (one jq program, one node program, same output):
#   W ws_root
#   P name ver source manifest repository homepage documentation authors
#     (authors joined by \037: only the ones naming Deno are reported)
#   B name ver source manifest build-script
#   D name ver dep-name dep-source manifest     (declared git dependencies)
# Paths with forward slashes; tabs and newlines in values become spaces.
DF_JQ='def s: tostring | gsub("[\t\r\n]"; " ");
def p: s | gsub("\\\\"; "/");
"W\t" + (.workspace_root | p),
(.packages[] | . as $k | ($k.source // "" | s) as $src | ($k.manifest_path | p) as $m
 | "P\t\($k.name)\t\($k.version)\t\($src)\t\($m)\t\($k.repository // "" | s)\t\($k.homepage // "" | s)\t\($k.documentation // "" | s)\t\(($k.authors // []) | map(s) | join("\u001f"))",
   ($k.targets[] | select(.kind | index("custom-build")) | "B\t\($k.name)\t\($k.version)\t\($src)\t\($m)\t\(.src_path | p)"),
   ($k.dependencies[]? | select((.source // "") | startswith("git+")) | "D\t\($k.name)\t\($k.version)\t\(.name)\t\(.source | s)\t\($m)"))'
DF_NODE='const m = JSON.parse(require("fs").readFileSync(0, "utf8"));
const s = (v) => (v == null ? "" : String(v)).replace(/[\t\r\n]/g, " "), p = (v) => s(v).replace(/\\/g, "/");
const o = ["W\t" + p(m.workspace_root)];
for (const k of m.packages) {
  const src = s(k.source), mp = p(k.manifest_path);
  o.push(["P", k.name, k.version, src, mp, s(k.repository), s(k.homepage), s(k.documentation), (k.authors || []).map(s).join("\x1f")].join("\t"));
  for (const t of k.targets) if (t.kind.includes("custom-build")) o.push(["B", k.name, k.version, src, mp, p(t.src_path)].join("\t"));
  for (const d of k.dependencies || []) if (s(d.source).startsWith("git+")) o.push(["D", k.name, k.version, d.name, s(d.source), mp].join("\t"));
}
process.stdout.write(o.join("\n") + "\n");'

# df__ok / df__warn <msg> -- the caller's ok()/warn() when it defines one,
# else plain lines (stdout for ok, stderr for warn: ci-local.sh's own split).
df__ok() {
  if declare -F ok >/dev/null 2>&1; then ok "$@"; else echo "  [ok] $*"; fi
}
df__warn() {
  if declare -F warn >/dev/null 2>&1; then warn "$@"; else echo "  [warn] $*" >&2; fi
}

# df__metadata <dir> <extra cargo flag...> -- the records above for <dir>'s
# workspace. DF_JSON_TOOL=jq|node forces one reducer (the suite runs both).
df__metadata() {
  local dir="$1" tool="${DF_JSON_TOOL:-}"
  shift
  if [ -z "$tool" ]; then
    if command -v jq >/dev/null 2>&1; then tool=jq
    elif command -v node >/dev/null 2>&1; then tool=node
    else echo "deno_free_findings: needs jq or node on PATH to read cargo metadata" >&2; return 2
    fi
  fi
  (
    set -o pipefail
    cd "$dir" || exit 2
    case "$tool" in
      jq) cargo metadata --format-version 1 "$@" | jq -r "$DF_JQ" ;;
      node) cargo metadata --format-version 1 "$@" | node -e "$DF_NODE" ;;
      *) echo "deno_free_findings: DF_JSON_TOOL=$tool -- expected jq or node" >&2; exit 2 ;;
    esac
  ) || { echo "deno_free_findings: cargo metadata failed in $dir (above) -- run \`cargo fetch --locked\` if a crate is missing" >&2; return 2; }
}

# df__plan <tree-label> <no-deps 0|1> -- metadata records on stdin. Prints
#   crate<TAB>where<TAB>what          a crate finding
#   ERR<TAB>message                   an unreadable input (rc 2)
#   MAP<TAB>abs-prefix<TAB>label<TAB>mode   a dir (or file) to scan, mode B
#                                     (build: url + tool, comments too) or C
#   GREP<TAB>abs-dir-or-file<TAB>B|C  what to hand grep
df__plan() {
  awk -F '\t' -v tree="$1" -v nodeps="$2" -v names="$DF_DENO_CRATES" '
    BEGIN { nn = split(names, nl, " ") }
    function deno_name(n,   i, p) {
      for (i = 1; i <= nn; i++) {
        p = nl[i]
        if (substr(p, length(p), 1) == "*") { if (index(n, substr(p, 1, length(p) - 1)) == 1) return 1 }
        else if (n == p) return 1
      }
      return 0 }
    function denourl(v,   l) { l = tolower(v)
      return (l ~ /github\.com[:\/]denoland\// || l ~ /:\/\/([a-z0-9-]+\.)*deno\.(land|com)([\/:"]|$)/) }
    function dirof(p) { sub(/\/[^\/]*$/, "", p); return p }
    # rel(path, base): path below base ("" when equal), or "\001" when not below.
    function rel(p, b) { if (p == b) return ""; if (index(p, b "/") == 1) return substr(p, length(b) + 2); return "\001" }
    function slash(r) { return (r == "" ? "" : r "/") }
    # The label prefix of package dir d (name n, version v, source s).
    function label(n, v, s, d,   ls, i, root, a, r) {
      ls = tolower(s)
      if (ls ~ /^(registry|sparse)\+/) return "registry:" n "-" v "/"
      if (ls ~ /^git\+/) {
        i = index(d, "/git/checkouts/")
        if (i) {
          root = substr(d, i + 15); split(root, a, "/")
          root = substr(d, 1, i + 14) a[1] "/" a[2]
          r = a[1]; sub(/-[0-9a-f]+$/, "", r)
          gl = "git:" r "@" a[2] "/"; groot = root
          return gl slash(rel(d, root))
        }
        return "git:" n "-" v "/"
      }
      r = rel(d, ws)
      if (r != "\001") return tree slash(r)
      return "path:" n "-" v "/" }
    # The .gitmodules at the root of a git checkout (cargo fetches its
    # submodules), once per checkout, for EVERY git package -- with or
    # without a build script. Needs label() to have set gl / groot.
    function gmod() {
      if (gl != "" && !(groot in gm)) { gm[groot] = 1; print "MAP\t" groot "/.gitmodules\t" gl ".gitmodules\tC"; print "GMOD\t" groot "/.gitmodules" } }
    { sub(/\r$/, "") }
    $1 == "W" { ws = $2; next }
    $1 == "P" && tolower($4) ~ /^git\+/ { gl = ""; label($2, $3, $4, dirof($5)); gmod() }
    $1 == "P" && !nodeps {
      n = $2; v = $3; s = $4; ls = tolower(s); why = ""
      if (ls ~ /^(registry|sparse)\+/) {
        if (deno_name(n)) why = "name-list"
        na = split($9, au, "\037"); a = ""
        for (i = 1; i <= na; i++) if (tolower(au[i]) ~ /deno authors|@deno\.(land|com)/) a = a (a == "" ? "" : ", ") au[i]
        if (a != "") why = why (why == "" ? "" : ", ") "authors " a
        if (denourl($8)) why = why (why == "" ? "" : ", ") "documentation " $8
        if (denourl($7)) why = why (why == "" ? "" : ", ") "homepage " $7
        if (denourl($6)) why = why (why == "" ? "" : ", ") "repository " $6
      } else if (ls ~ /^git\+/) {
        if (ls ~ /github\.com[:\/]denoland\//) why = "source " s
      } else if (s != "") print "ERR\tlocked crate " n " " v " has a source this gate does not know (" s ") -- refusing to call it clean"
      if (why != "") print "crate\tCargo.lock\t" n " " v " (" why ")"
      next
    }
    $1 == "D" && nodeps {
      if (tolower($5) ~ /github\.com[:\/]denoland\//) print "crate\t" tree rel($6, ws) "\t" $4 " (declared git dependency " $5 ")"
      next
    }
    $1 == "B" {
      d = dirof($5); b = dirof($6); gl = ""
      lp = label($2, $3, $4, d); r = rel(b, d)
      lp = (r == "\001") ? lp "(build-dir)/" : lp slash(r)
      print "MAP\t" b "/\t" lp "\tB"; print "GREP\t" b "\tB"; gmod()
    }
  '
}

# df__rules -- MAP records, then G<TAB>grep-output lines, on stdin; prints
# findings and `allowed` records. Longest MAP prefix wins.
df__rules() {
  awk -F '\t' '
    function trim(s) { gsub(/\t/, " ", s); sub(/^[ ]+/, "", s); sub(/[ ]+$/, "", s)
      if (length(s) > 160) s = substr(s, 1, 157) "..."; return s }
    function ticks(s,   n, i) { n = 0; for (i = 1; i <= length(s); i++) if (substr(s, i, 1) == "`") n++; return n }
    # The position of a fetchable Deno origin in lowercased s, else 0.
    function fetch(s) {
      if (match(s, /github(usercontent)?\.com[:\/](repos\/)?denoland\// ) ||
          match(s, /:\/\/([a-z0-9-]+\.)*deno\.(land|com)([\/:"'\''` ]|$)/) ||
          match(s, /--repo[ \t=]+["'\'']?denoland\//) ||
          match(s, /(^|[ \t])-r[ \t]+["'\'']?denoland\//) ||
          match(s, /(^|[^a-z0-9_.-])repos\/denoland\//) ||
          match(s, /clone[ \t]+["'\'']?denoland\//) ||
          match(s, /["'\''=]denoland\/[a-z0-9_.-]+(["'\''`; \t]|$)/)) return RSTART
      return 0 }
    # deno in shell command position. A shell named by path is one too
    # (/bin/sh -c, C:\Windows\System32\cmd.exe /c, /usr/bin/env deno: a / or
    # \ may precede the command word), and the command after sh -c / cmd /c
    # may open with a quote (sh -c '\''deno ...'\'', cmd /c "deno.exe" ...).
    function shellcmd(s) {
      return (s ~ /(^[ \t]*|[|;&({`)][ \t]*|(^|[ \t;|&({`)\/\\"'\''])(exec|command|which|type|env|xargs|sudo|nice|nohup|time|if|elif|while|until|then|do|else|!|npx|bunx|get-command|-v|(ba|z|da|k)?sh(\.[Ee][Xx][Ee])?["'\'']?[ \t]+-[a-z]*c|[Cc][Mm][Dd](\.[Ee][Xx][Ee])?["'\'']?[ \t]+\/[CcKk])[ \t]+)(["'\''][ \t]*)?([A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'\''[^'\'']*'\''|[^ \t"'\'']*)[ \t]+)*deno(\.([Ee][Xx][Ee]|[Cc][Mm][Dd]|[Bb][Aa][Tt]|[Pp][Ss]1))?([ \t;|&)`"'\'']|$)/) }
    # rslits(t) -- the contents of the Rust string literals on line t, each
    # followed by \001: "..." with its escapes undone (\" is ", \\ is \, \n
    # is ; -- a command separator to a shell), r"..", r#".."# (and b/c
    # prefixed) taken as written; a char literal '\''"'\'' opens no string; a
    # literal still open at the end of the line runs to it.
    function rslits(t,   n, i, j, k, c, d, h, u, o) {
      n = length(t); i = 1; o = ""
      while (i <= n) {
        c = substr(t, i, 1)
        if (c == "r" && (i == 1 || substr(t, i - 1, 1) !~ /[A-Za-z0-9_]/ || (substr(t, i - 1, 1) ~ /[bc]/ && (i == 2 || substr(t, i - 2, 1) !~ /[A-Za-z0-9_]/)))) {
          j = i + 1; h = ""
          while (substr(t, j, 1) == "#") { h = h "#"; j++ }
          if (substr(t, j, 1) == "\"") {
            k = index(substr(t, j + 1), "\"" h)
            if (!k) { o = o substr(t, j + 1) "\001"; break }
            o = o substr(t, j + 1, k - 1) "\001"; i = j + k + length(h) + 1; continue
          }
        }
        if (c == "'\''") {
          if (substr(t, i + 1, 1) == "\\" && substr(t, i + 3, 1) == "'\''") { i += 4; continue }
          if (substr(t, i + 2, 1) == "'\''") { i += 3; continue }
        }
        if (c == "\"") {
          j = i + 1; u = ""
          while (j <= n) {
            d = substr(t, j, 1)
            if (d == "\\") { d = substr(t, j + 1, 1); u = u (d == "n" ? ";" : d); j += 2; continue }
            if (d == "\"") break
            u = u d; j++
          }
          o = o u "\001"; i = j + 1; continue
        }
        i++
      }
      return o }
    $1 == "MAP" { nm++; mp[nm] = $2; ml[nm] = $3; mm[nm] = $4; next }
    $1 != "G" { next }
    {
      g = substr($0, 3); sub(/\r$/, "", g); best = 0
      for (i = 1; i <= nm; i++) if (index(g, mp[i]) == 1 && (!best || length(mp[i]) > length(mp[best]))) best = i
      if (!best) next
      rest = substr(g, length(mp[best]) + 1)
      if (!match(rest, /:[0-9]+:/)) next
      where = ml[best] substr(rest, 1, RSTART - 1) ":" substr(rest, RSTART + 1, RLENGTH - 2)
      text = substr(rest, RSTART + RLENGTH); low = tolower(text); mode = mm[best]
      if (index(low, "deno-free: allow")) { print "allowed\t" where "\t" trim(text); next }
      f = tolower(where); sub(/^.*\//, "", f); rs = (f ~ /\.rs:/)
      # Comment line? By the file kind; a leading closed /* .. */ is skipped.
      c = low
      if (f ~ /\.(rs|c|cc|h|js|mjs|cjs|ts|mts):/) { while (c ~ /^[ \t]*\/\*/ && index(c, "*/")) c = substr(c, index(c, "*/") + 2)
        com = (c ~ /^[ \t]*(\/\/|\/\*|\*)/); rec = (c ~ /^[ \t]*\/\/+[!\/]?    /) }
      else if (f ~ /\.(bat|cmd):/) { com = (c ~ /^[ \t]*(@?rem([ \t]|$)|::)/); rec = 0 }
      else { com = (c ~ /^[ \t]*[#;]/); rec = (c ~ /^[ \t]*[#;]+    /) }
      p = fetch(low)
      if (p && !com) print "url\t" where "\t" trim(text)
      else if (p && (rec || ticks(substr(low, 1, p - 1)) % 2 == 1)) print "url\t" where "\t" trim(text) " [command in a comment]"
      if (mode == "C" || (mode == "S" && com)) next
      if (rs) lit = (text ~ /"([^"]*[\/\\])?deno(\.([Ee][Xx][Ee]|[Cc][Mm][Dd]|[Bb][Aa][Tt]|[Pp][Ss]1))?("|[ \t][^"]*")/)
      else lit = (text ~ /(["'\''`]|["'\''`][^"'\''`]*\/|["'\''`][^"'\''`]*\\)deno(\.([Ee][Xx][Ee]|[Cc][Mm][Dd]|[Bb][Aa][Tt]|[Pp][Ss]1))?(["'\''` \t])/)
      # .rs: no shell line, but a string literal can be one (sh -c / cmd /c;
      # a raw_arg("/c ...") carries the cmd switch in the string).
      if (rs && !lit) { nl = split(rslits(text), ls, "\001")
        for (k = 1; k <= nl && !lit; k++) { u = ls[k]; sub(/^[ \t]*\/[CcKk][ \t]+/, "", u); lit = shellcmd(u) } }
      if (lit || (!rs && shellcmd(text))) print "tool\t" where "\truns deno: " trim(text)
    }
  '
}

# df__gitconfig <dir> <label-prefix> -- [url] insteadOf headers and
# [submodule] urls in <dir>'s git config(s) that point at denoland. Returns 2
# when <dir>/.git exists but git cannot resolve its config.
df__gitconfig() {
  local dir="$1" pfx="$2" common gd f
  [ -e "$dir/.git" ] || return 0
  common="$(git -C "$dir" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" \
    && gd="$(git -C "$dir" rev-parse --path-format=absolute --git-dir 2>/dev/null)" \
    || { echo "deno_free_findings: $dir/.git exists but git cannot resolve its config" >&2; return 2; }
  for f in "$common/config" "$gd/config.worktree"; do
    [ -f "$f" ] || continue
    tr -d '\r' < "$f" | awk -v where="$pfx.git/${f##*/}" '
      /^[ \t]*[#;]/ { next }
      /^[ \t]*\[/ { s = tolower($0); u = (s ~ /^[ \t]*\[url[ \t]/); m = (s ~ /^[ \t]*\[submodule[ \t]/)
        if (u && s ~ /github\.com[:\/]denoland\/|:\/\/([a-z0-9-]+\.)*deno\.(land|com)/) { t = $0; sub(/^[ \t]+/, "", t); print "url\t" where ":" NR "\t" t }
        next }
      m && tolower($0) ~ /^[ \t]*url[ \t]*=.*(github\.com[:\/]denoland\/|:\/\/([a-z0-9-]+\.)*deno\.(land|com))/ {
        t = $0; sub(/^[ \t]+/, "", t); print "url\t" where ":" NR "\t" t }'
  done
}

# df__configs <dir> -- every .cargo/config[.toml] and .gitmodules under <dir>,
# absolute, one per line.
df__configs() {
  find "$1" \( -name target -o -name node_modules -o -name .git \) -prune -o -type f \
    \( -name .gitmodules -o -path '*/.cargo/config.toml' -o -path '*/.cargo/config' \) -print
}

# df__grep <grep args...> -- `grep -nHI -i -e deno` with the args, each line
# prefixed "G<TAB>"; no match is fine, a grep error is rc 2.
df__grep() {
  local out st
  out="$(grep -nHIi -e deno "$@")"; st=$?
  [ "$st" -le 1 ] || { echo "deno_free_findings: grep failed on $*" >&2; return 2; }
  [ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/G	/'
  return 0
}

deno_free_findings() {
  local root="${1:-}" v8co="${2:-}" rc=0 recs plan maps hits out f gitc label tab
  tab="$(printf '\t')"
  [ -n "$root" ] || { echo "deno_free_findings: repo root required" >&2; return 2; }
  [ -f "$root/Cargo.lock" ] || { echo "deno_free_findings: no Cargo.lock in $root" >&2; return 2; }
  if [ -n "$v8co" ] && [ ! -d "$v8co" ]; then
    echo "deno_free_findings: oam_v8 checkout $v8co is not a directory" >&2; return 2
  fi
  root="$(cd "$root" && pwd)" || return 2
  [ -z "$v8co" ] || v8co="$(cd "$v8co" && pwd)" || return 2

  # The graph, from cargo: crate findings, and the build-script dirs to scan.
  recs="$(df__metadata "$root" --locked)" || return 2
  plan="$(printf '%s\n' "$recs" | df__plan "" 0)" || return 2
  if [ -n "$v8co" ]; then
    recs="$(df__metadata "$v8co" --no-deps)" || return 2
    plan="$plan
$(printf '%s\n' "$recs" | df__plan "oam_v8:" 1)" || return 2
  fi
  if printf '%s\n' "$plan" | grep -q '^ERR	'; then
    printf '%s\n' "$plan" | sed -n 's/^ERR	/deno_free_findings: /p' >&2; rc=2
  fi

  # What the text scan reads, and how each path maps back to a label. The
  # repo and oam_v8 paths use the same (pwd) spelling for MAP and grep.
  maps="$(printf '%s\n' "$plan" | awk -F '\t' '$1 == "MAP"')"
  maps="$maps
MAP	$root/scripts/	scripts/	S"
  hits="$(
    set -- --include='*.rs' --include='*.sh' --include='*.bash' --include='*.py' \
      --include='*.ps1' --include='*.psm1' --include='*.bat' --include='*.cmd' \
      --exclude-dir=target --exclude-dir=.git --exclude-dir=node_modules -r --
    n=$#
    while IFS="$tab" read -r k p _; do
      [ "$k" = GREP ] && [ -d "$p" ] && set -- "$@" "$p"
    done <<EOF
$plan
EOF
    if [ $# -gt "$n" ]; then df__grep "$@" || exit 2; fi
    if [ -d "$root/scripts" ]; then
      df__grep -r --exclude-dir=fixtures --exclude='test-*.sh' --exclude=deno-free.sh \
        --exclude='*.md' --exclude='*.txt' --exclude='LICENSE*' --exclude='NOTICE*' \
        --exclude='CHANGELOG*' -- "$root/scripts" || exit 2
    fi
    # Config files: the repo's and oam_v8's, and each git checkout's root
    # .gitmodules (MAPped by df__plan).
    set --
    while IFS="$tab" read -r k p; do
      [ "$k" = GMOD ] && [ -f "$p" ] && set -- "$@" "$p"
    done <<EOF
$plan
EOF
    for f in "$root" $v8co; do
      while IFS= read -r p; do [ -n "$p" ] && set -- "$@" "$p"; done <<EOF
$(df__configs "$f")
EOF
    done
    if [ $# -gt 0 ]; then df__grep -- "$@" || exit 2; fi
  )" || rc=2
  for f in "$root" $v8co; do
    if [ "$f" = "$root" ]; then label=""; else label="oam_v8:"; fi
    maps="$maps
$(df__configs "$f" | awk -v r="$f/" -v l="$label" '{ print "MAP\t" $0 "\t" l substr($0, length(r) + 1) "\tC" }')"
  done
  gitc="$(df__gitconfig "$root" "")" || rc=2
  if [ -n "$v8co" ]; then
    gitc="$gitc
$(df__gitconfig "$v8co" "oam_v8:")" || rc=2
  fi

  out="$(
    { printf '%s\n' "$plan" | awk -F '\t' '$1 == "crate"'
      { printf '%s\n' "$maps"; printf '%s\n' "$hits"; } | df__rules
      printf '%s\n' "$gitc"
    } | sed '/^$/d' | LC_ALL=C sort -u
  )"
  # Marker-exempted lines: visible on every run, never counted.
  printf '%s\n' "$out" | awk -F '\t' '$1 == "allowed" { print "deno_free_findings: allowed by marker: " $2 "\t" $3 }' >&2
  out="$(printf '%s\n' "$out" | awk -F '\t' '$1 != "allowed"')"
  [ -n "$out" ] && printf '%s\n' "$out"
  [ "$rc" = 2 ] && return 2
  [ -n "$out" ] && return 1
  return 0
}

deno_free_mode() {
  local root="${1:-}" f vals
  f="$root/deno-free.mode"
  [ -f "$f" ] || { echo "deno_free_mode: no $f -- the gate's mode is committed there (report or enforce)" >&2; return 2; }
  # tr, not sed 's/\r$//': BSD sed (the mac leg) reads \r as a plain r.
  vals="$(tr -d '\r' < "$f" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' -e '/^#/d' -e '/^$/d')" \
    || { echo "deno_free_mode: cannot read $f" >&2; return 2; }
  case "$vals" in
    report|enforce) printf '%s\n' "$vals"; return 0 ;;
    *"
"*) echo "deno_free_mode: $f holds more than one mode -- exactly one of report, enforce" >&2; return 2 ;;
    *) echo "deno_free_mode: $f says '$vals' -- expected report or enforce" >&2; return 2 ;;
  esac
}

deno_free_gate() {
  local mode="${1:-}" out rc count line
  case "$mode" in
    report|enforce) ;;
    *) echo "deno_free_gate: unknown mode '$mode' -- expected report or enforce" >&2; return 2 ;;
  esac
  shift
  out="$(deno_free_findings "$@")"; rc=$?
  count=0
  [ -n "$out" ] && count="$(printf '%s\n' "$out" | wc -l | tr -d ' ')"
  if [ "$mode" = report ]; then
    if [ -n "$out" ]; then
      while IFS= read -r line; do df__warn "deno-free: $line"; done <<EOF
$out
EOF
    fi
    if [ "$rc" = 2 ]; then
      df__warn "deno-free (report): $count Deno dependenc$( [ "$count" = 1 ] && echo y || echo ies) found, and an input could not be read (above) -- the count is incomplete"
    elif [ "$count" = 0 ]; then
      df__ok "deno-free (report): no Deno dependency left -- deno-free.mode can flip to enforce"
    else
      df__warn "deno-free (report): $count Deno dependenc$( [ "$count" = 1 ] && echo "y remains" || echo "ies remain") (report mode, not gating)"
    fi
    return 0
  fi
  case "$rc" in
    0) df__ok "deno-free (enforce): no Deno dependency in the build graph"; return 0 ;;
    1) printf '%s\n' "$out" | sed 's/^/  deno-free: /' >&2
       echo "deno_free_gate: $count Deno dependenc$( [ "$count" = 1 ] && echo y || echo ies) in the build graph (enforce)" >&2
       return 1 ;;
    *) [ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/  deno-free: /' >&2
       echo "deno_free_gate: an input could not be read (above) -- NOT a clean result" >&2
       return 2 ;;
  esac
}
