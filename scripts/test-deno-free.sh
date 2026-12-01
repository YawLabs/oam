#!/bin/bash
# =============================================================================
# Tests for scripts/lib/deno-free.sh -- the deno-free gate.
# =============================================================================
# The REAL library, sourced, run against real cargo workspaces under one
# temp root removed on exit. The graph comes from the real `cargo metadata`:
# registry crates are a vendored directory source ([source] replacement, so
# Cargo.lock still says crates.io), a "denoland" git dependency is a git
# source replaced by the same vendored dir, a non-denoland git dependency is a
# local file:// repository cargo checks out into the fixture CARGO_HOME.
# CARGO_HOME is the suite's own and CARGO_NET_OFFLINE=true is exported: no
# case reads the operator's ~/.cargo or touches the network.
#
# Usage:
#   ./scripts/test-deno-free.sh       # run all, non-zero exit on any failure
#   ./scripts/test-deno-free.sh -v    # also print each passing assertion
# DF_TEST_TMP=<dir> puts the fixtures there instead of mktemp -d (it must
# not sit under a directory holding a .cargo/config -- cargo would read it).
# =============================================================================

set -uo pipefail

VERBOSE=0
case "$#:${1:-}" in
  0:) ;;
  1:-v) VERBOSE=1 ;;
  *) echo "usage: $0 [-v]" >&2; exit 2 ;;
esac

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_DIR" || { echo "cannot cd to $REPO_DIR" >&2; exit 1; }

if [ -n "${DF_TEST_TMP:-}" ]; then
  mkdir -p "$DF_TEST_TMP" && SUITE_TMP="$(cd "$DF_TEST_TMP" && pwd)" || exit 1
else
  SUITE_TMP="$(mktemp -d)" || { echo "mktemp failed" >&2; exit 1; }
fi
trap 'rm -rf "$SUITE_TMP"' EXIT

RED='\033[0;31m'; GRN='\033[0;32m'; YEL='\033[0;33m'; CYA='\033[0;36m'; NC='\033[0m'
PASS=0; FAIL=0; SKIP=0; CURRENT=""
group(){ echo -e "\n${CYA}== $* ==${NC}"; }
it(){ CURRENT="$1"; }
pass(){ PASS=$((PASS + 1)); [ "$VERBOSE" = "1" ] && echo -e "  ${GRN}ok${NC} $CURRENT"; return 0; }
fail(){ FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC} $CURRENT"; echo "       $*"; return 0; }
skip(){ SKIP=$((SKIP + 1)); echo -e "  ${YEL}SKIP${NC} $CURRENT"; echo "       $*"; return 0; }
eq(){ [ "$1" = "$2" ] && pass || fail "expected '$2', got '$1'"; }
has(){ case "$1" in *"$2"*) pass ;; *) fail "missing [$2] in: $1" ;; esac; }
hasnt(){ case "$1" in *"$2"*) fail "unexpected [$2] in: $1" ;; *) pass ;; esac; }

command -v cargo >/dev/null 2>&1 || { echo "test-deno-free: needs cargo on PATH" >&2; exit 1; }

# shellcheck source=lib/deno-free.sh
. scripts/lib/deno-free.sh

T="$(printf '\t')"
export CARGO_HOME="$SUITE_TMP/cargo" CARGO_NET_OFFLINE=true
CRATES_IO="registry+https://github.com/rust-lang/crates.io-index"
ZERO=0000000000000000000000000000000000000000000000000000000000000000

# mk <path> -- write stdin to <path>, creating its directory.
mk(){ mkdir -p "$(dirname "$1")" && cat > "$1"; }
# ws <dir> [dependency line...] -- a workspace with crate a (crates/a) whose
# [dependencies] are the given lines; crates.io is replaced by vendor/.
ws(){
  local d="$1" x; shift
  printf '[workspace]\nmembers = ["crates/a"]\nresolver = "2"\n' | mk "$d/Cargo.toml"
  { printf '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n'
    for x in "$@"; do printf '%s\n' "$x"; done; } | mk "$d/crates/a/Cargo.toml"
  : | mk "$d/crates/a/src/lib.rs"
  printf '[source.crates-io]\nreplace-with = "vend"\n\n[source.vend]\ndirectory = "vendor"\n' | mk "$d/.cargo/config.toml"
  mkdir -p "$d/vendor"
}
# vend <ws> <name> <version> [[package] line...] -- a vendored registry crate.
vend(){
  local d="$1/vendor/$2" n="$2" v="$3" x; shift 3
  { printf '[package]\nname = "%s"\nversion = "%s"\nedition = "2021"\n' "$n" "$v"
    for x in "$@"; do printf '%s\n' "$x"; done; } | mk "$d/Cargo.toml"
  : | mk "$d/src/lib.rs"
  printf '{"files":{},"package":"%s"}' "$ZERO" | mk "$d/.cargo-checksum.json"
}
# gitvend <ws> <name> -- mark a vendored crate as a replaced GIT source (no
# package checksum, as `cargo vendor` writes it).
gitvend(){ printf '{"files":{},"package":null}' > "$1/vendor/$2/.cargo-checksum.json"; }
# lock <ws> -- cargo's own Cargo.lock for it (offline).
lock(){ ( cd "$1" && cargo generate-lockfile --offline -q ) || echo "FIXTURE: generate-lockfile failed in $1" >&2; }
# run <ws> [oam_v8-checkout] -- findings (stdout + stderr), then rc=N.
run(){ deno_free_findings "$@" 2>&1; echo "rc=$?"; }
# fileurl <dir> -- a file:// URL cargo accepts for a local git repo.
fileurl(){ local p; p="$(cd "$1" && { pwd -W 2>/dev/null || pwd; })"; case "$p" in /*) echo "file://$p" ;; *) echo "file:///$p" ;; esac; }
# gitrepo <dir> -- commit everything in <dir> as a fresh repository.
gitrepo(){ ( cd "$1" && git init -q && git -c core.autocrlf=false add -A \
  && git -c user.email=t@t.invalid -c user.name=t -c core.autocrlf=false commit -qm fixture ) >/dev/null 2>&1; }

# =============================================================================
group "deno-free.sh -- a clean tree"
# =============================================================================
CL="$SUITE_TMP/clean"
ws "$CL" 'serde = "1"' 'oam_v8 = { git = "https://github.com/YawLabs/oam_v8", branch = "main" }'
vend "$CL" serde 1.0.0 'repository = "https://github.com/serde-rs/serde"' 'description = "not from denoland/x"'
printf 'fn main() {}\n' | mk "$CL/vendor/serde/build.rs"
# A YawLabs-git v8 (replaced by the vendor dir): never name-matched; its
# build.rs says denoland only in prose.
vend "$CL" oam_v8 150.0.0 'repository = "https://github.com/YawLabs/oam_v8"'
gitvend "$CL" oam_v8
mk "$CL/vendor/oam_v8/build.rs" <<'EOF'
/// upstream fell back to denoland's release; this fork has no default origin
fn main() { let base = "https://github.com/YawLabs/oam_v8/releases/download"; }
EOF
printf '[source."git+https://github.com/YawLabs/oam_v8?branch=main"]\ngit = "https://github.com/YawLabs/oam_v8"\nbranch = "main"\nreplace-with = "vend"\n' >> "$CL/.cargo/config.toml"
printf '# This mirror carries an unmodified copy of denoland/rusty_v8'"'"'s release.\n' >> "$CL/.cargo/config.toml"
mk "$CL/Cargo.lock" <<EOF
version = 4

[[package]]
name = "a"
version = "0.1.0"
dependencies = [
 "oam_v8",
 "serde",
]

[[package]]
name = "oam_v8"
version = "150.0.0"
source = "git+https://github.com/YawLabs/oam_v8?branch=main#0123456789abcdef0123456789abcdef01234567"

[[package]]
name = "serde"
version = "1.0.0"
source = "$CRATES_IO"
checksum = "$ZERO"
EOF
mk "$CL/scripts/build.sh" <<'EOF'
#!/bin/bash
# The layout follows denoland's release naming.
echo "NOTICE: includes code from denoland/rusty_v8 (MIT)" >> NOTICE
echo build
EOF
# Not in the build graph: the test suites, their fixtures, docs, the gate's
# own definition, target/.
printf 'X="https://github.com/denoland/rusty_v8"\n' | mk "$CL/scripts/test-foo.sh"
printf 'https://github.com/denoland/rusty_v8\n' | mk "$CL/scripts/fixtures/receipt.sh"
printf 'curl https://github.com/denoland/rusty_v8\n' | mk "$CL/scripts/macos/README.md"
printf 'DF_ORG="github.com/denoland/"\n' | mk "$CL/scripts/lib/deno-free.sh"
printf 'fn main(){ let _ = which("deno"); }\n' | mk "$CL/crates/a/target/debug/build/x/build.rs"
printf 'fn main() {}\n' | mk "$CL/crates/a/build.rs"

it "a clean tree: no output, rc 0 (prose, test fixtures, docs, target/ and a YawLabs-git v8 are not dependencies)"
eq "$(run "$CL")" "rc=0"

# =============================================================================
group "deno-free.sh -- every kind"
# =============================================================================
DT="$SUITE_TMP/dirty"
ws "$DT" 'serde = "1"' 'v8 = "150"' 'sneaky = "1"' 'fromgit = { git = "https://github.com/denoland/fromgit", branch = "main" }'
vend "$DT" serde 1.0.0 'repository = "https://github.com/serde-rs/serde"'
# v8 caught by NAME alone: its manifest names no denoland repository.
vend "$DT" v8 150.0.0 'repository = "https://example.invalid/v8"'
# sneaky caught by REPOSITORY alone: on no list.
vend "$DT" sneaky 1.2.3 'repository = "https://github.com/denoland/sneaky"'
mk "$DT/vendor/sneaky/build.rs" <<'EOF'
fn main() {
  let s = std::process::Command::new("deno").arg("eval").status();
}
EOF
vend "$DT" fromgit 0.1.0
gitvend "$DT" fromgit
printf '[source."git+https://github.com/denoland/fromgit?branch=main"]\ngit = "https://github.com/denoland/fromgit"\nbranch = "main"\nreplace-with = "vend"\n' >> "$DT/.cargo/config.toml"
cat >> "$DT/.cargo/config.toml" <<'EOF'
# provenance: an unmodified copy of denoland's release
[env]
MIRROR = "https://github.com/denoland/rusty_v8/releases/download"
# Re-mirror: `gh release download v1 --repo denoland/rusty_v8 --dir tmp` then copy.
EOF
{ printf 'version = 4\n\n[[package]]\nname = "a"\nversion = "0.1.0"\ndependencies = [\n "fromgit",\n "serde",\n "sneaky",\n "v8",\n]\n\n'
  printf '[[package]]\nname = "fromgit"\nversion = "0.1.0"\nsource = "git+https://github.com/denoland/fromgit?branch=main#0123456789abcdef0123456789abcdef01234567"\n\n'
  for p in serde:1.0.0 sneaky:1.2.3 v8:150.0.0; do
    printf '[[package]]\nname = "%s"\nversion = "%s"\nsource = "%s"\nchecksum = "%s"\n\n' "${p%%:*}" "${p#*:}" "$CRATES_IO" "$ZERO"
  done; } | mk "$DT/Cargo.lock"
mk "$DT/crates/a/build.rs" <<'EOF'
fn main() { let _ = std::process::Command::new("deno"); }
EOF
mk "$DT/scripts/fetch.sh" <<'EOF'
#!/bin/bash
# fetched from denoland once
curl -fsSL "https://github.com/denoland/x/releases/download/v1/a.gz"
EOF
mk "$DT/scripts/probe.mjs" <<'EOF'
// denoland wrote the original
const repo = "denoland/x";
EOF
# The oam_v8 checkout: read with --no-deps; its build.rs dir is all of it.
V8="$SUITE_TMP/dirty-v8"
mk "$V8/Cargo.toml" <<'EOF'
[package]
name = "oam_v8"
version = "150.0.0"
edition = "2021"
authors = ["the Deno authors"]

[dependencies]
dep = { git = "https://github.com/denoland/dep" }
EOF
: | mk "$V8/src/lib.rs"
mk "$V8/.gitmodules" <<'EOF'
[submodule "v8"]
	path = v8
	url = https://github.com/denoland/v8.git
[submodule "icu"]
	url = https://chromium.googlesource.com/chromium/deps/icu.git
EOF
mk "$V8/build.rs" <<'EOF'
/// upstream fell back to https://github.com/denoland/rusty_v8/releases/download
fn main() { let _ = which("deno"); }
EOF
mk "$V8/tools/fetch.py" <<'EOF'
# denoland's script, kept for history
URL = "https://github.com/denoland/y"
EOF
printf 'const B = "15.0-lkgr-denoland"; Deno.Command("deno");\n' | mk "$V8/tools/auto_update.ts"

DT_WANT="crate${T}Cargo.lock${T}fromgit 0.1.0 (source git+https://github.com/denoland/fromgit?branch=main#0123456789abcdef0123456789abcdef01234567)
crate${T}Cargo.lock${T}sneaky 1.2.3 (repository https://github.com/denoland/sneaky)
crate${T}Cargo.lock${T}v8 150.0.0 (name-list)
crate${T}oam_v8:Cargo.toml${T}dep (declared git dependency git+https://github.com/denoland/dep)
tool${T}crates/a/build.rs:1${T}runs deno: fn main() { let _ = std::process::Command::new(\"deno\"); }
tool${T}oam_v8:build.rs:2${T}runs deno: fn main() { let _ = which(\"deno\"); }
tool${T}registry:sneaky-1.2.3/build.rs:2${T}runs deno: let s = std::process::Command::new(\"deno\").arg(\"eval\").status();
url${T}.cargo/config.toml:12${T}MIRROR = \"https://github.com/denoland/rusty_v8/releases/download\"
url${T}.cargo/config.toml:13${T}# Re-mirror: \`gh release download v1 --repo denoland/rusty_v8 --dir tmp\` then copy. [command in a comment]
url${T}.cargo/config.toml:6${T}[source.\"git+https://github.com/denoland/fromgit?branch=main\"]
url${T}.cargo/config.toml:7${T}git = \"https://github.com/denoland/fromgit\"
url${T}oam_v8:.gitmodules:3${T}url = https://github.com/denoland/v8.git
url${T}oam_v8:tools/fetch.py:2${T}URL = \"https://github.com/denoland/y\"
url${T}scripts/fetch.sh:3${T}curl -fsSL \"https://github.com/denoland/x/releases/download/v1/a.gz\"
url${T}scripts/probe.mjs:2${T}const repo = \"denoland/x\";
rc=1"
DT_OUT="$(run "$DT" "$V8")"

it "every kind, exactly: crate by name, repository, git source and an oam_v8 declared git dep; url in config, scripts, oam_v8 .gitmodules and tools/*.py; tool in registry, workspace and oam_v8 build scripts"
eq "$DT_OUT" "$DT_WANT"
it "the node reducer gives the same findings as jq"
if command -v node >/dev/null 2>&1; then eq "$(DF_JSON_TOOL=node run "$DT" "$V8")" "$DT_WANT"; else skip "no node"; fi
it "... and the jq reducer as node"
if command -v jq >/dev/null 2>&1; then eq "$(DF_JSON_TOOL=jq run "$DT" "$V8")" "$DT_WANT"; else skip "no jq"; fi
it "paths are relative and stable: no fixture root, CARGO_HOME or index hash in the output"
hasnt "$DT_OUT" "$SUITE_TMP"
it "the awk is POSIX: the same findings under gawk --posix"
if command -v gawk >/dev/null 2>&1; then
  mkdir -p "$SUITE_TMP/posixbin"
  printf '#!/bin/sh\nexec gawk --posix "$@"\n' > "$SUITE_TMP/posixbin/awk"; chmod +x "$SUITE_TMP/posixbin/awk"
  eq "$(PATH="$SUITE_TMP/posixbin:$PATH" run "$DT" "$V8")" "$DT_WANT"
else skip "no gawk"; fi
it "mawk runs it too"
if command -v mawk >/dev/null 2>&1; then
  mkdir -p "$SUITE_TMP/mawkbin"
  printf '#!/bin/sh\nexec mawk "$@"\n' > "$SUITE_TMP/mawkbin/awk"; chmod +x "$SUITE_TMP/mawkbin/awk"
  eq "$(PATH="$SUITE_TMP/mawkbin:$PATH" run "$DT" "$V8")" "$DT_WANT"
else skip "no mawk"; fi
it "a CRLF checkout reads the same (Windows autocrlf)"
for f in scripts/fetch.sh scripts/probe.mjs crates/a/build.rs vendor/sneaky/build.rs .cargo/config.toml; do
  sed 's/$/\r/' "$DT/$f" > "$DT/$f.tmp" && mv "$DT/$f.tmp" "$DT/$f"
done
for f in build.rs .gitmodules tools/fetch.py; do sed 's/$/\r/' "$V8/$f" > "$V8/$f.tmp" && mv "$V8/$f.tmp" "$V8/$f"; done
eq "$(run "$DT" "$V8")" "$DT_WANT"

# =============================================================================
group "deno-free.sh -- the graph comes from cargo"
# =============================================================================
it "a Deno crate off the list is caught by homepage, documentation or authors (only the Deno author is named); the list covers fastwebsockets"
NR="$SUITE_TMP/norepo"
ws "$NR" 'denohome = "1"' 'denodoc = "1"' 'denoauth = "1"' 'fastwebsockets = "0.10"'
vend "$NR" denohome 1.0.0 'homepage = "https://github.com/denoland/denohome"'
vend "$NR" denodoc 1.0.0 'documentation = "https://deno.land/x/denodoc"'
vend "$NR" denoauth 1.0.0 'authors = ["Someone Else <s@example.invalid>", "the Deno authors"]'
vend "$NR" fastwebsockets 0.10.0
lock "$NR"
eq "$(run "$NR")" "crate${T}Cargo.lock${T}denoauth 1.0.0 (authors the Deno authors)
crate${T}Cargo.lock${T}denodoc 1.0.0 (documentation https://deno.land/x/denodoc)
crate${T}Cargo.lock${T}denohome 1.0.0 (homepage https://github.com/denoland/denohome)
crate${T}Cargo.lock${T}fastwebsockets 0.10.0 (name-list)
rc=1"

it "a crate from another (sparse) registry gets the name list and the manifest test"
AR="$SUITE_TMP/altreg"
ws "$AR" 'v8 = { version = "150", registry = "mirror" }'
printf '[registries.mirror]\nindex = "sparse+https://crates.mirror.invalid/index/"\n\n[source.mirror]\nregistry = "sparse+https://crates.mirror.invalid/index/"\nreplace-with = "vend"\n' >> "$AR/.cargo/config.toml"
vend "$AR" v8 150.0.0 'repository = "https://github.com/denoland/rusty_v8"'
lock "$AR"
eq "$(run "$AR")" "crate${T}Cargo.lock${T}v8 150.0.0 (name-list, repository https://github.com/denoland/rusty_v8)
rc=1"

it "the build script is where cargo says: build = \"...\" and build/main.rs, and the whole dir under it is scanned (no mod following needed)"
BS="$SUITE_TMP/buildpath"
ws "$BS" 'gen = "1"' 'sub = "1"'
vend "$BS" gen 1.0.0 'build = "tools/gen.rs"'
mk "$BS/vendor/gen/tools/gen.rs" <<'EOF'
#[path = "../elsewhere/dl.rs"] mod dl;
fn main() { dl::get(); }
EOF
printf 'pub fn get() { let base = "https://github.com/denoland/rusty_v8/releases"; }\n' | mk "$BS/vendor/gen/tools/helpers/dl.rs"
printf 'fn not_the_build_script() { let _ = which("deno"); }\n' | mk "$BS/vendor/gen/src/lib.rs"
vend "$BS" sub 1.0.0 'build = "build/main.rs"'
printf 'mod fetch;\nfn main() { fetch::run(); }\n' | mk "$BS/vendor/sub/build/main.rs"
printf 'pub fn run() { let d = which("deno"); }\n' | mk "$BS/vendor/sub/build/fetch.rs"
printf '#!/bin/sh\nset -e\nDENO_DIR=/tmp deno run -A x.ts\n' | mk "$BS/vendor/sub/build/get.sh"
lock "$BS"
eq "$(run "$BS")" "tool${T}registry:sub-1.0.0/build/fetch.rs:1${T}runs deno: pub fn run() { let d = which(\"deno\"); }
tool${T}registry:sub-1.0.0/build/get.sh:3${T}runs deno: DENO_DIR=/tmp deno run -A x.ts
url${T}registry:gen-1.0.0/tools/helpers/dl.rs:1${T}pub fn get() { let base = \"https://github.com/denoland/rusty_v8/releases\"; }
rc=1"

it "a non-denoland git dependency's checkout is scanned (build script tool + url, and the .gitmodules at the checkout root)"
GR="$SUITE_TMP/gitsrc/repo"
mkdir -p "$GR"
printf '[package]\nname = "gdep"\nversion = "0.1.0"\nedition = "2021"\n' | mk "$GR/Cargo.toml"
: | mk "$GR/src/lib.rs"
printf 'fn main(){ let d = which("deno"); let u = "https://github.com/denoland/rusty_v8/releases/download"; }\n' | mk "$GR/build.rs"
printf '[submodule "v8"]\n\tpath = v8\n\turl = https://github.com/denoland/v8.git\n' | mk "$GR/.gitmodules"
gitrepo "$GR"
GW="$SUITE_TMP/gitsrc/ws"
ws "$GW" "gdep = { git = \"$(fileurl "$GR")\" }"
( cd "$GW" && CARGO_NET_OFFLINE=false cargo generate-lockfile -q ) || echo "FIXTURE: git lock failed" >&2
GS_OUT="$(run "$GW")"
REV="$(cd "$GR" && git rev-parse --short=7 HEAD)"
eq "$(printf '%s\n' "$GS_OUT" | sed "s/@[0-9a-f]*\//@REV\//")" "tool${T}git:repo@REV/build.rs:1${T}runs deno: fn main(){ let d = which(\"deno\"); let u = \"https://github.com/denoland/rusty_v8/releases/download\"; }
url${T}git:repo@REV/.gitmodules:3${T}url = https://github.com/denoland/v8.git
url${T}git:repo@REV/build.rs:1${T}fn main(){ let d = which(\"deno\"); let u = \"https://github.com/denoland/rusty_v8/releases/download\"; }
rc=1"
it "... labelled by the checkout's short rev"
has "$GS_OUT" "git:repo@$REV/"
it "a git dependency WITHOUT a build script: the .gitmodules at its checkout root is still scanned (cargo fetches the submodule)"
NB="$SUITE_TMP/gitsrc/nobs"
mkdir -p "$NB"
printf '[package]\nname = "nobs"\nversion = "0.1.0"\nedition = "2021"\n' | mk "$NB/Cargo.toml"
: | mk "$NB/src/lib.rs"
printf '[submodule "v8"]\n\tpath = v8\n\turl = https://github.com/denoland/v8.git\n' | mk "$NB/.gitmodules"
gitrepo "$NB"
NW="$SUITE_TMP/gitsrc/nbws"
ws "$NW" "nobs = { git = \"$(fileurl "$NB")\" }"
( cd "$NW" && CARGO_NET_OFFLINE=false cargo generate-lockfile -q ) || echo "FIXTURE: git lock failed" >&2
eq "$(run "$NW" | sed "s/@[0-9a-f]*\//@REV\//")" "url${T}git:nobs@REV/.gitmodules:3${T}url = https://github.com/denoland/v8.git
rc=1"

it "a path dependency outside the repo is scanned and labelled path:<name>-<version>/"
PO="$SUITE_TMP/pathout"
printf '[package]\nname = "outside"\nversion = "0.2.0"\nedition = "2021"\n' | mk "$PO/outside/Cargo.toml"
: | mk "$PO/outside/src/lib.rs"
printf 'fn main(){ std::process::Command::new("C:\\\\tools\\\\deno.exe").status(); }\n' | mk "$PO/outside/build.rs"
ws "$PO/repo" 'outside = { path = "../../../outside" }'
lock "$PO/repo"
eq "$(run "$PO/repo")" "tool${T}path:outside-0.2.0/build.rs:1${T}runs deno: fn main(){ std::process::Command::new(\"C:\\\\tools\\\\deno.exe\").status(); }
rc=1"

# =============================================================================
group "deno-free.sh -- the text rules (comments, commands, attribution)"
# =============================================================================
it "build scripts: comments INCLUDED for a quoted \"deno\"; backticked prose and \"Deno ...\" messages are not commands"
BC="$SUITE_TMP/bcomment"
ws "$BC"
mk "$BC/crates/a/build.rs" <<'EOF'
fn main() {
    // Upstream used to try "deno" first.
    // (Upstream rusty_v8 tried `deno eval --allow-net` first.)
    let e = "Deno serializer: read_host_object not implemented";
    let t = "deno run x.ts";
}
EOF
lock "$BC"
eq "$(run "$BC")" "tool${T}crates/a/build.rs:2${T}runs deno: // Upstream used to try \"deno\" first.
tool${T}crates/a/build.rs:5${T}runs deno: let t = \"deno run x.ts\";
rc=1"

it ".rs build scripts: deno in command position inside a \"...\" literal (sh -c, bash -c, cmd /c, raw_arg /c) and the Windows shims (deno.cmd / .bat / .ps1 / .EXE) run deno; prose and grep -c do not"
RC="$SUITE_TMP/rsshell"
ws "$RC"
mk "$RC/crates/a/build.rs" <<'EOF'
use std::process::Command;
fn main() {
    Command::new("sh").args(["-c", "npm ci && deno task gen"]).status().unwrap();
    Command::new("bash").arg("-c").arg("exec deno run gen.ts").status().unwrap();
    Command::new("cmd").args(["/C", "npm ci & deno task gen"]).status().unwrap();
    Command::new("cmd").raw_arg("/c deno run gen.ts").status().unwrap();
    Command::new("sh").arg("-c").arg("cd x; DENO_DIR=y deno fmt").status().unwrap();
    Command::new("deno.cmd").arg("run").status().unwrap();
    Command::new("C:\\tools\\deno.BAT").status().unwrap();
    let p = "deno.ps1 run gen.ts";
    let w = "C:/bin/deno.EXE";
    let e = "the deno way; denoland wrote it";
    let g = "grep -c deno Cargo.lock";
}
EOF
mk "$RC/scripts/gen.cmd" <<'EOF'
@echo off
deno.cmd task gen
call npm ci && deno.bat run x.ts
cmd /c deno run y.ts
EOF
lock "$RC"
eq "$(run "$RC" | cut -f2 | tr '\n' ' ')" "crates/a/build.rs:10 crates/a/build.rs:11 crates/a/build.rs:3 crates/a/build.rs:4 crates/a/build.rs:5 crates/a/build.rs:6 crates/a/build.rs:7 crates/a/build.rs:8 crates/a/build.rs:9 scripts/gen.cmd:2 scripts/gen.cmd:3 scripts/gen.cmd:4 rc=1 "

it ".rs build scripts: sh -c / bash -c / cmd /c followed by a quoted or escaped-quoted command runs deno (single quotes, \\\"..\\\", raw r#\"..\"#); quoted prose does not"
RQ="$SUITE_TMP/rsquote"
ws "$RQ"
mk "$RQ/crates/a/build.rs" <<'EOF'
use std::process::Command;
fn main() {
    Command::new("sh").arg("-c").arg("sh -c 'deno run gen.ts'").status().unwrap();
    let q = "sh -c \"deno\"";
    Command::new("cmd").raw_arg("/C \"deno.exe\" run gen.ts").status().unwrap();
    Command::new("cmd").raw_arg("/c 'deno.cmd'").status().unwrap();
    let k = "zsh -lc \"cd x && deno task gen\"";
    let r = r#"bash -c "deno""#;
    let m = "say 'deno' to sh -c users, \"deno\" is a name";
    let n = "sh -c \"echo deno\"";
}
EOF
lock "$RQ"
eq "$(run "$RQ" | cut -f2 | tr '\n' ' ')" "crates/a/build.rs:3 crates/a/build.rs:4 crates/a/build.rs:5 crates/a/build.rs:6 crates/a/build.rs:7 crates/a/build.rs:8 rc=1 "

it "a path-qualified shell is command position: /bin/sh -c, quoted /bin/bash -c, a cmd.exe path /c, /usr/bin/env deno -- in .rs literals and in scripts"
PQ="$SUITE_TMP/pathshell"
ws "$PQ"
mk "$PQ/crates/a/build.rs" <<'EOF'
fn main() {
    let a = "/bin/sh -c deno run gen.ts";
    let b = "C:\\Windows\\System32\\cmd.exe /c deno run gen.ts";
    let c = "/usr/bin/env deno run gen.ts";
    let d = "C:\\WINDOWS\\system32\\CMD.EXE /C deno.exe run gen.ts";
    let e = "see /usr/share/doc/sh for deno notes";
}
EOF
mk "$PQ/scripts/gen.sh" <<'EOF'
#!/bin/bash
/bin/sh -c deno eval 1
"/bin/bash" -c deno eval 1
/usr/bin/env deno eval 1
ls /bin/sh; echo deno
EOF
mk "$PQ/scripts/gen.cmd" <<'EOF'
@echo off
C:\Windows\System32\cmd.exe /c deno run y.ts
EOF
lock "$PQ"
eq "$(run "$PQ" | cut -f2 | tr '\n' ' ')" "crates/a/build.rs:2 crates/a/build.rs:3 crates/a/build.rs:4 crates/a/build.rs:5 scripts/gen.cmd:2 scripts/gen.sh:2 scripts/gen.sh:3 scripts/gen.sh:4 rc=1 "

it "url on code lines only: a doc comment, a '*' block line are prose; code after a closing */ and a backtick span are not"
UC="$SUITE_TMP/ucomment"
ws "$UC"
mk "$UC/crates/a/build.rs" <<'EOF'
/// upstream fell back to https://github.com/denoland/rusty_v8/releases/download
/*
 * https://github.com/denoland/rusty_v8/releases
 */
/* default origin */ let u = "https://github.com/denoland/rusty_v8/releases";
// run `curl -LO https://github.com/denoland/rusty_v8/releases/x.gz` by hand
fn main() {}
EOF
lock "$UC"
eq "$(run "$UC")" "url${T}crates/a/build.rs:5${T}/* default origin */ let u = \"https://github.com/denoland/rusty_v8/releases\";
url${T}crates/a/build.rs:6${T}// run \`curl -LO https://github.com/denoland/rusty_v8/releases/x.gz\` by hand [command in a comment]
rc=1"

it "comment commands: an open span on the line and a 4-space recipe count, prose does not (a stray tick before a reference reads as a span: the conservative side)"
CC="$SUITE_TMP/ccomment"
ws "$CC"
cat >> "$CC/.cargo/config.toml" <<'EOF'
# The `v8 crate's prebuilt is https://github.com/denoland/rusty_v8/releases (a stray tick).
# The v8 crate's prebuilt comes from denoland/rusty_v8 releases, `cargo` fetches it.
# clone, `git fetch https://github.com/denoland/rusty_v8.git
# These bytes are denoland's unmodified release (https://github.com/denoland/rusty_v8).
# To re-mirror, run:
#     gh release download v150.0.0 --repo denoland/rusty_v8 -D assets
EOF
lock "$CC"
eq "$(run "$CC")" "url${T}.cargo/config.toml:11${T}#     gh release download v150.0.0 --repo denoland/rusty_v8 -D assets [command in a comment]
url${T}.cargo/config.toml:6${T}# The \`v8 crate's prebuilt is https://github.com/denoland/rusty_v8/releases (a stray tick). [command in a comment]
url${T}.cargo/config.toml:8${T}# clone, \`git fetch https://github.com/denoland/rusty_v8.git [command in a comment]
rc=1"

it "scripts/: deno in command position (line start, command -v, if/while/!, NAME=value, case ')', deno.exe) on code lines; a comment is not"
SC="$SUITE_TMP/scmd"
ws "$SC"
mk "$SC/scripts/build-v8.sh" <<'EOF'
#!/bin/bash
deno run -A tools/download.ts
D="$(command -v deno)"
if deno --version >/dev/null; then :; fi
while ! deno eval 1; do :; done
DENO_DIR=x NO_COLOR=1 deno eval 1
case "$x" in a) deno eval 1 ;; esac
& "C:\tools\deno.exe" eval 1
# upstream tried `deno eval` first; a comment is not a build path
echo "the deno way"
EOF
lock "$SC"
SC_OUT="$(run "$SC")"
eq "$(printf '%s\n' "$SC_OUT" | cut -f2 | tr '\n' ' ')" "scripts/build-v8.sh:2 scripts/build-v8.sh:3 scripts/build-v8.sh:4 scripts/build-v8.sh:5 scripts/build-v8.sh:6 scripts/build-v8.sh:7 scripts/build-v8.sh:8 rc=1 "

it "attribution is not a dependency; a marked data list is reported on stderr as allowed"
AT="$SUITE_TMP/attrib"
ws "$AT"
printf 'fn main(){ let runtimes = ["node", "deno", "bun"]; } // deno-free: allow -- a list of names\n' | mk "$AT/crates/a/build.rs"
printf '#!/bin/bash\necho "NOTICE: includes code from denoland/rusty_v8 (MIT)" >> NOTICE\n' | mk "$AT/scripts/gen-notice.sh"
printf '## 0.20.0\n- dropped the https://github.com/denoland/rusty_v8 mirror\n' | mk "$AT/scripts/CHANGELOG.md"
lock "$AT"
AT_OUT="$(run "$AT")"
case "$AT_OUT" in
  *"allowed by marker: crates/a/build.rs:1"*rc=0) hasnt "$AT_OUT" "tool${T}" ;;
  *) fail "got: $AT_OUT" ;;
esac
it "the same data list WITHOUT the marker is still a finding"
printf 'fn main(){ let runtimes = ["node", "deno", "bun"]; }\n' > "$AT/crates/a/build.rs"
has "$(run "$AT")" "tool${T}crates/a/build.rs:1${T}"

it "the repo's own .gitmodules and a nested .cargo/config.toml are scanned"
OS="$SUITE_TMP/ownsub"
ws "$OS"
printf '[submodule "vendor/rusty_v8"]\n\tpath = vendor/rusty_v8\n\turl = https://github.com/denoland/rusty_v8.git\n' | mk "$OS/.gitmodules"
printf '[env]\nRUSTY_V8_MIRROR = "https://github.com/denoland/rusty_v8/releases/download"\n' | mk "$OS/crates/a/.cargo/config.toml"
lock "$OS"
eq "$(run "$OS")" "url${T}.gitmodules:3${T}url = https://github.com/denoland/rusty_v8.git
url${T}crates/a/.cargo/config.toml:2${T}RUSTY_V8_MIRROR = \"https://github.com/denoland/rusty_v8/releases/download\"
rc=1"

# =============================================================================
group "deno-free.sh -- build-time code beyond build scripts"
# =============================================================================
it "a build-dependency's library (a repo path crate), what IT depends on, and a proc-macro are scanned like build scripts; run-time and dev-only crates are not"
BT="$SUITE_TMP/buildtime"
ws "$BT" 'rt = "1"' 'pm = "1"'
printf '\n[build-dependencies]\nhelper = { path = "../helper" }\n\n[dev-dependencies]\ntdev = "1"\n' >> "$BT/crates/a/Cargo.toml"
printf 'fn main() { helper::run(); }\n' | mk "$BT/crates/a/build.rs"
printf '[package]\nname = "helper"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\ninner = "1"\n' | mk "$BT/crates/helper/Cargo.toml"
printf 'pub fn run() { std::process::Command::new("deno").arg("https://deno.land/x/gen.ts").status().unwrap(); }\n' | mk "$BT/crates/helper/src/lib.rs"
vend "$BT" inner 1.0.0
printf 'pub const U: &str = "https://deno.land/x/gen.ts";\n' > "$BT/vendor/inner/src/lib.rs"
vend "$BT" pm 1.0.0 '[lib]' 'proc-macro = true'
printf 'pub fn expand() { std::process::Command::new("deno").status().unwrap(); }\n' > "$BT/vendor/pm/src/lib.rs"
vend "$BT" rt 1.0.0
printf 'pub fn at_run_time() { std::process::Command::new("deno").status().unwrap(); }\n' > "$BT/vendor/rt/src/lib.rs"
vend "$BT" tdev 1.0.0
printf 'pub fn in_tests() { std::process::Command::new("deno").status().unwrap(); }\n' > "$BT/vendor/tdev/src/lib.rs"
lock "$BT"
BT_WANT="tool${T}crates/helper/src/lib.rs:1
tool${T}registry:pm-1.0.0/src/lib.rs:1
url${T}crates/helper/src/lib.rs:1
url${T}registry:inner-1.0.0/src/lib.rs:1
rc=1"
eq "$(run "$BT" | cut -f1,2)" "$BT_WANT"
it "... the same with the node reducer"
if command -v node >/dev/null 2>&1; then eq "$(DF_JSON_TOOL=node run "$BT" | cut -f1,2)" "$BT_WANT"; else skip "no node"; fi
it "... and with jq"
if command -v jq >/dev/null 2>&1; then eq "$(DF_JSON_TOOL=jq run "$BT" | cut -f1,2)" "$BT_WANT"; else skip "no jq"; fi

it ".rs: deno on a line inside a multi-line literal or after a \\ continuation runs deno, as does the program name in any case; help text, and code after a stray quote in a comment or a char literal, do not"
ML="$SUITE_TMP/multiline"
ws "$ML"
mk "$ML/crates/a/build.rs" <<'EOF'
use std::process::Command;
fn main() {
    Command::new("sh").arg("-c").arg("echo hi
deno run x.ts").status().unwrap();
    Command::new("sh").arg("-c").arg("echo hi; \
        deno run y.ts").status().unwrap();
    let r = r#"set -e
cd x && deno task gen"#;
    let help = "usage:
after `run` (the `deno run --flag` shape)
or (deno run) in prose";
    let deno = 1;
    // a stray " quote in a comment
    let q = '"';
    let y = 2 +
        deno;
    Command::new("Deno").status().unwrap();
    Command::new("C:\\tools\\DENO.EXE").status().unwrap();
    let e = "Deno serializer: not implemented";
}
EOF
lock "$ML"
ML_WANT="crates/a/build.rs:17 crates/a/build.rs:18 crates/a/build.rs:4 crates/a/build.rs:6 crates/a/build.rs:8 rc=1 "
eq "$(run "$ML" | cut -f2 | tr '\n' ' ')" "$ML_WANT"
it "... the same in a CRLF checkout"
sed 's/$/\r/' "$ML/crates/a/build.rs" > "$ML/crates/a/build.rs.tmp" && mv "$ML/crates/a/build.rs.tmp" "$ML/crates/a/build.rs"
eq "$(run "$ML" | cut -f2 | tr '\n' ' ')" "$ML_WANT"

# =============================================================================
group "deno-free.sh -- git config"
# =============================================================================
it "a git insteadOf that rewrites to denoland is a finding; a remote pointing at denoland is not"
GC="$SUITE_TMP/gitcfg"
ws "$GC"
lock "$GC"
gitrepo "$GC"
git -C "$GC" remote add upstream https://github.com/denoland/rusty_v8
git -C "$GC" config url."https://github.com/denoland/".insteadOf https://mirror.invalid/
GC_OUT="$(run "$GC")"
case "$GC_OUT" in
  "url${T}.git/config:"*"${T}[url \"https://github.com/denoland/\"]
rc=1") pass ;;
  *) fail "got: $GC_OUT" ;;
esac
it "a git worktree (.git is a file): the shared config is read"
git -C "$GC" worktree add -q "$SUITE_TMP/gitcfg-wt" >/dev/null 2>&1
has "$(run "$SUITE_TMP/gitcfg-wt")" "url${T}.git/config:"
it "a .git file that leads nowhere is rc 2, not a silent skip"
WN="$SUITE_TMP/wtnowhere"
ws "$WN"; lock "$WN"
printf 'gitdir: %s/no-such-gitdir\n' "$SUITE_TMP" > "$WN/.git"
case "$(run "$WN")" in *rc=2) pass ;; *) fail "got: $(run "$WN")" ;; esac

# =============================================================================
group "deno-free.sh -- unreadable inputs fail closed (rc 2)"
# =============================================================================
it "a locked crate cargo cannot read (no vendored copy) is rc 2, with cargo's reason"
MS="$SUITE_TMP/missing"
ws "$MS" 'ghost = "0.0.1"'
vend "$MS" ghost 0.0.1
lock "$MS"
mv "$MS/vendor/ghost" "$MS/ghost-moved"
MS_ERR="$(deno_free_findings "$MS" 2>&1 >/dev/null)"; MS_RC=$?
case "$MS_RC:$MS_ERR" in 2:*ghost*"cargo metadata failed"*) pass ;; *) fail "rc=$MS_RC err=$MS_ERR" ;; esac
it "a lock that is out of date (--locked) is rc 2"
ST="$SUITE_TMP/stale"
ws "$ST"; lock "$ST"
printf 'serde = "1"\n' >> "$ST/crates/a/Cargo.toml"; vend "$ST" serde 1.0.0
deno_free_findings "$ST" >/dev/null 2>&1; eq "$?" "2"
it "no Cargo.lock is rc 2"
mkdir -p "$SUITE_TMP/nolock"
deno_free_findings "$SUITE_TMP/nolock" >/dev/null 2>&1; eq "$?" "2"
it "an oam_v8 checkout that is not a directory is rc 2"
deno_free_findings "$CL" "$SUITE_TMP/no-such-checkout" >/dev/null 2>&1; eq "$?" "2"
it "an oam_v8 checkout cargo cannot read is rc 2"
mkdir -p "$SUITE_TMP/not-a-crate"
deno_free_findings "$CL" "$SUITE_TMP/not-a-crate" >/dev/null 2>&1; eq "$?" "2"
it "no repo root argument is rc 2"
deno_free_findings >/dev/null 2>&1; eq "$?" "2"
it "an unknown JSON reducer is rc 2"
DF_JSON_TOOL=bogus deno_free_findings "$CL" >/dev/null 2>&1; eq "$?" "2"

# =============================================================================
group "deno-free.sh -- the committed mode file"
# =============================================================================
MD="$SUITE_TMP/mode"; mkdir -p "$MD"
mode_of(){ printf "$1" > "$MD/deno-free.mode"; deno_free_mode "$MD" 2>/dev/null; echo "rc=$?"; }
it "report"
eq "$(mode_of 'report\n')" "report
rc=0"
it "enforce"
eq "$(mode_of 'enforce\n')" "enforce
rc=0"
it "comments, blank lines, CRLF and surrounding space are tolerated"
eq "$(mode_of '# a comment line\r\n\r\n  enforce \r\n')" "enforce
rc=0"
it "an unknown mode is an error, not a default (fail closed)"
eq "$(mode_of 'enforcing\n')" "rc=2"
it "two modes is an error"
eq "$(mode_of 'report\nenforce\n')" "rc=2"
it "an empty mode file is an error"
eq "$(mode_of '# nothing\n')" "rc=2"
it "a missing mode file is an error"
rm -f "$MD/deno-free.mode"; deno_free_mode "$MD" >/dev/null 2>&1; eq "$?" "2"
it "the committed deno-free.mode parses"
if [ -f "$REPO_DIR/deno-free.mode" ]; then deno_free_mode "$REPO_DIR" >/dev/null; eq "$?" "0"; else skip "no deno-free.mode in $REPO_DIR"; fi

# =============================================================================
group "deno-free.sh -- the gate"
# =============================================================================
it "report never fails: findings print as warn lines with a count, rc 0"
G_ERR="$(deno_free_gate report "$DT" "$V8" 2>&1 >/dev/null)"; G_RC=$?
case "$G_RC:$G_ERR" in
  0:*"[warn] deno-free: crate${T}Cargo.lock${T}v8 150.0.0"*"15 Deno dependencies remain"*) pass ;;
  *) fail "rc=$G_RC err=$G_ERR" ;;
esac
it "report on an unreadable input still returns 0, and says the count is incomplete"
G_ERR="$(deno_free_gate report "$MS" 2>&1 >/dev/null)"; G_RC=$?
case "$G_RC:$G_ERR" in 0:*incomplete*) pass ;; *) fail "rc=$G_RC err=$G_ERR" ;; esac
it "report on a clean tree prints the ok line naming the flip"
G_OUT="$(deno_free_gate report "$CL" 2>/dev/null)"; G_RC=$?
case "$G_RC:$G_OUT" in 0:*"can flip to enforce"*) pass ;; *) fail "rc=$G_RC out=$G_OUT" ;; esac
it "enforce fails on findings (rc 1)"
deno_free_gate enforce "$DT" "$V8" >/dev/null 2>&1; eq "$?" "1"
it "enforce on an unreadable input is rc 2, not a pass"
deno_free_gate enforce "$MS" >/dev/null 2>&1; eq "$?" "2"
it "enforce on a clean tree passes"
deno_free_gate enforce "$CL" >/dev/null 2>&1; eq "$?" "0"
it "an unknown gate mode is rc 2, before any scan"
deno_free_gate warn "$CL" >/dev/null 2>&1; eq "$?" "2"
it "the caller's warn() is used when it defines one"
warn(){ echo "CALLER-WARN $*" >&2; }
G_ERR="$(deno_free_gate report "$DT" 2>&1 >/dev/null)"
unset -f warn
case "$G_ERR" in *"CALLER-WARN deno-free: "*) pass ;; *) fail "got: $G_ERR" ;; esac

echo
if [ "$FAIL" -eq 0 ]; then
  echo -e "${GRN}deno-free: $PASS passed, $SKIP skipped${NC}"; exit 0
fi
echo -e "${RED}deno-free: $FAIL failed, $PASS passed, $SKIP skipped${NC}"; exit 1
