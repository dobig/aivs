#!/bin/bash
# Several reflink workspaces building with cargo at the same time (docs/jj-dist.md §12): the
# rustc wrapper's path remapping and dependency reuse under concurrency.
# Runs target/release/aivs as `jj` (nothing is installed), with a temporary CARGO_HOME whose
# crates.io is a vendored directory (serde + derive, serde_json, itoa, ...) plus local git
# dependencies; no network.
#   tests/reflink-cargo-concurrent.sh [workdir]        (workdir on APFS)
# Environment:
#   ITER=n      iterations of each scenario (default 2)        NWS=n   workspaces per round (default 6)
#   STRESS=1    ITER=5 NWS=8                                    KEEP=1  keep the workdir
#   ONLY="1 2"  run only these scenarios (the reference and the final checks always run)
#   VENDOR=dir  vendored crates (default: made once with `cargo vendor --offline` from the
#               ~/.cargo registry cache into $TMPDIR/aivs-cargo-vendor, then reused)
# Scenarios:
#   1 clean builds: NWS new workspaces start `cargo build` at once (round 1: no donors; later rounds:
#     the previous round's workspaces are donors). All succeed, binaries print the expected line,
#     a rebuild is a no-op, `cargo test` passes, and every dependency rlib/rmeta/dylib is
#     byte-identical to a reference repository built with aivs.cargo.reuse = false.
#   2 different dependency states at once: a dependency feature, a git branch (another version), a
#     [patch] to a path dependency, an option_env! in a dependency, and a build-script env var.
#     Each round rotates the states; every workspace must behave and match the reference for its
#     own state (never another workspace's).
#   3 donor churn: a donor cleans and rebuilds (with other states) while new workspaces build and
#     may reuse from it; another donor is `jj workspace forget`-ten mid-build.
#   4 one workspace, `cargo build`, `cargo test --no-run` and `cargo check` at once (cargo's lock).
#   5 `jj aivs dedup` passes in a loop and `jj aivs dedup --watch` while workspaces build.
#   6 builds interrupted (SIGINT to the process group, like Ctrl-C) at random moments, then rebuilt.
#   7 trusted donors only (the default): `jj aivs warm` builds the base; NWS new workspaces in
#     rotating states build at once while the base is warmed again; they reuse from the warm base
#     only, never from a workspace (one built in several states stays around).
# Scenarios 1-6 run with aivs.cargo.reuse-from-workspaces = true (every workspace is a donor).
# Every workspace also builds odep, a git dependency that embeds its OUT_DIR (env!) and reads a
# file there at run time: it must never be reused, and every binary must name its own OUT_DIR.
# Afterwards every wrapper record (.aivs-rustc-*.json) and dedup-index.json must parse, list
# outputs that exist as recorded, and no temporary file may be left. AIVS_RUSTC_DEBUG=1 logs must
# show reuse in scenarios 1 (rounds 2+) and 2-6 (not vacuously passing by compiling).
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-cargo-cc.XXXXXX)}
if [ -n "${STRESS:-}" ]; then ITER=${ITER:-5}; NWS=${NWS:-8}; fi
ITER=${ITER:-2}; NWS=${NWS:-6}; ONLY=${ONLY:-"1 2 3 4 5 6 7"}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$here" && cargo build --release -q) || exit 1
T0=$SECONDS

# Vendored crates.io dependencies (cached between runs).
VENDOR=${VENDOR:-${TMPDIR:-/tmp}/aivs-cargo-vendor}
if [ ! -f "$VENDOR/.complete" ]; then
  v=$(mktemp -d /tmp/aivs-vendor-src.XXXXXX); mkdir -p "$v/src"; echo 'fn main() {}' > "$v/src/main.rs"
  printf '[package]\nname = "v"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nserde = { version = "1", features = ["derive"] }\nserde_json = "1"\nitoa = "1"\nmemchr = "2"\n' > "$v/Cargo.toml"
  rm -rf "$VENDOR"
  if ! (cd "$v" && CARGO_NET_OFFLINE=true cargo vendor --offline -q "$VENDOR" >/dev/null); then
    echo "cannot vendor serde/serde_json/itoa/memchr from the ~/.cargo registry cache (offline); set VENDOR=<dir>"; exit 1
  fi
  touch "$VENDOR/.complete"; rm -rf "$v"
fi

rm -rf "$W"; mkdir -p "$W/bin" "$W/logs" "$W/man"; W=$(cd "$W" && pwd -P)
ln -s "$here/target/release/aivs" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0 CARGO_HOME=$W/cargo-home AIVS_RUSTC_DEBUG=1
unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_INCREMENTAL DEP_VAL DEP_MODE
export CARGO_TERM_COLOR=never
# The maintenance daemon is off here: the scenarios warm and dedup explicitly (tests/reflink-auto.sh covers it).
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[aivs.auto]\ndedup = false\nwarm = false\n' > "$JJ_CONFIG"
mkdir -p "$CARGO_HOME"
printf '[source.crates-io]\nreplace-with = "vendored"\n[source.vendored]\ndirectory = "%s"\n' "$VENDOR" > "$CARGO_HOME/config.toml"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
note() { echo "  [$((SECONDS - T0))s] $*"; }
gitc() { git -c user.name=t -c user.email=t@t "$@"; }
echo "reflink cargo concurrent: ITER=$ITER NWS=$NWS scenarios: $ONLY; load: $(sysctl -n vm.loadavg 2>/dev/null)"

# ---------------------------------------------------------------- the project
# dep (git, branch main and v2): a build script generating code from DEP_MODE, an option_env!
# on DEP_VAL, a feature `loud`. mid (git) depends on dep and reports what it sees of it.
D=$W/dep; mkdir -p "$D/src"
cat > "$D/build.rs" <<'EOF'
fn main() {
    println!("cargo:rerun-if-env-changed=DEP_MODE");
    let m = std::env::var("DEP_MODE").unwrap_or_else(|_| "plain".into());
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/gen.rs"), format!("pub fn mode() -> &'static str {{ \"{m}\" }}\n")).unwrap();
}
EOF
deplib() {
  cat <<EOF
include!(concat!(env!("OUT_DIR"), "/gen.rs"));
pub fn val() -> &'static str { option_env!("DEP_VAL").unwrap_or("none") }
pub fn ver() -> &'static str { "$1" }
pub fn loud() -> bool { cfg!(feature = "loud") }
pub fn big(n: u64) -> u64 { (0..n).map(|i| i * 3 + 1).sum() }
EOF
}
printf '[package]\nname = "dep"\nversion = "0.1.0"\nedition = "2021"\n[features]\nloud = []\n' > "$D/Cargo.toml"
deplib 1 > "$D/src/lib.rs"
(cd "$D" && git init -q -b main && gitc add -A && gitc commit -qm dep1 && git checkout -q -b v2 \
  && sed -i '' 's/^version = "0.1.0"/version = "0.2.0"/' Cargo.toml && deplib 2 > src/lib.rs && gitc commit -qam dep2 && git checkout -q main)
M=$W/mid; mkdir -p "$M/src"
printf '[package]\nname = "mid"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\ndep = { git = "file://%s", branch = "main" }\nitoa = "1"\n' "$D" > "$M/Cargo.toml"
cat > "$M/src/lib.rs" <<'EOF'
pub fn describe() -> String {
    let mut b = itoa::Buffer::new();
    format!("{}/{}/{}/{}/{}", dep::ver(), dep::mode(), dep::val(), dep::loud(), b.format(dep::big(5)))
}
EOF
(cd "$M" && git init -q -b main && gitc add -A && gitc commit -qm mid)
# odep (git): embeds its OUT_DIR, and a cargo:rustc-env path to a file there that it reads at run time.
O=$W/odep; mkdir -p "$O/src"
printf '[package]\nname = "odep"\nversion = "0.1.0"\nedition = "2021"\n' > "$O/Cargo.toml"
cat > "$O/build.rs" <<'EOF'
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/data.txt"), "odep-data").unwrap();
    println!("cargo:rustc-env=DATA_FILE={out}/data.txt");
}
EOF
cat > "$O/src/lib.rs" <<'EOF'
pub fn out_dir() -> &'static str { env!("OUT_DIR") }
pub fn data() -> String { std::fs::read_to_string(env!("DATA_FILE")).unwrap_or_else(|e| format!("ERR {e}")) }
EOF
(cd "$O" && git init -q -b main && gitc add -A && gitc commit -qm odep)

R=$W/repo; mkdir -p "$R/src" "$R/pdep/src"; cd "$R"
# State 5 patches dep with this path crate (local to each workspace).
printf '[package]\nname = "dep"\nversion = "0.1.0"\nedition = "2021"\n[features]\nloud = []\n' > pdep/Cargo.toml
cat > pdep/src/lib.rs <<'EOF'
pub fn mode() -> &'static str { "pmode" }
pub fn val() -> &'static str { "pval" }
pub fn ver() -> &'static str { "p" }
pub fn loud() -> bool { cfg!(feature = "loud") }
pub fn big(n: u64) -> u64 { n }
EOF
cat > src/main.rs <<'EOF'
use serde::{Deserialize, Serialize};
#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct P { n: u64, s: String, v: Vec<u32> }
fn line() -> String {
    let p = P { n: dep::big(4), s: dep::mode().to_string(), v: vec![1, 2] };
    let j = serde_json::to_string(&p).unwrap();
    assert_eq!(serde_json::from_str::<P>(&j).unwrap(), p);
    // odep's OUT_DIR must be in this workspace (the app's own manifest dir), its file readable.
    let od = if odep::out_dir().starts_with(env!("CARGO_MANIFEST_DIR")) && odep::data() == "odep-data" {
        "ok".to_string()
    } else {
        format!("BAD({} {})", odep::out_dir(), odep::data())
    };
    format!("ver={} mode={} val={} loud={} mid=[{}] json={j} odep={od}", dep::ver(), dep::mode(), dep::val(), dep::loud(), mid::describe())
}
fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        return println!("app {}", env!("CARGO_PKG_VERSION"));
    }
    println!("{}", line());
}
#[test]
fn json_roundtrip() { assert!(line().contains("json={")); }
EOF
# Cargo.toml for state $1: 0 base, 1 dep feature loud, 2 DEP_VAL=x (option_env!), 3 DEP_MODE=fancy
# (build script), 4 dep from branch v2 (another version), 5 [patch] dep with ./pdep.
NSTATES=6
manifest_for() {
  local d="dep = { git = \"file://$D\", branch = \"main\" }"
  case $1 in
    1) d="dep = { git = \"file://$D\", branch = \"main\", features = [\"loud\"] }" ;;
    4) d="dep = { git = \"file://$D\", branch = \"v2\" }" ;;
  esac
  printf '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n%s\nmid = { git = "file://%s" }\nodep = { git = "file://%s" }\nserde = { version = "1", features = ["derive"] }\nserde_json = "1"\n' "$d" "$M" "$O"
  [ "$1" = 5 ] && printf '\n[patch."file://%s"]\ndep = { path = "pdep" }\n' "$D"
  return 0
}
state_env() { case $1 in 2) echo DEP_VAL=x ;; 3) echo DEP_MODE=fancy ;; esac; }
expect() {
  local ver=1 mode=plain val=none loud=false mver=1 mmode=plain mval=none big=22 mbig=35
  case $1 in
    1) loud=true ;;
    2) val=x mval=x ;;
    3) mode=fancy mmode=fancy ;;
    4) ver=2 ;;
    5) ver=p mode=pmode val=pval mver=p mmode=pmode mval=pval big=4 mbig=5 ;;
  esac
  echo "ver=$ver mode=$mode val=$val loud=$loud mid=[$mver/$mmode/$mval/$loud/$mbig] json={\"n\":$big,\"s\":\"$mode\",\"v\":[1,2]} odep=ok"
}
manifest_for 0 > Cargo.toml
echo /target/ > .gitignore
cargo generate-lockfile -q || exit 1
git init -q && gitc add -A && gitc commit -qm init
jj git init --colocate >/dev/null 2>&1
check "init" "jj aivs init --backend reflink"
check "scenarios 1-6: reuse from workspaces (opt-in)" "jj config set --repo aivs.cargo.reuse-from-workspaces true"

# The reference: another repository (same commit) with aivs.cargo.reuse = false (remap only), one
# workspace per state, built at the same time (concurrent remap-only builds).
REF=$W/ref; git clone -q "$R" "$REF" && cd "$REF" && jj git init --colocate >/dev/null 2>&1
check "reference repo: reuse off" "jj aivs init --backend reflink && jj config set --repo aivs.cargo.reuse false"
RWS=$REF.aivs/workspaces; WS=$R.aivs/workspaces

set_state() { local dir=$1 s=$2; manifest_for "$s" > "$dir/Cargo.toml.new"
  if cmp -s "$dir/Cargo.toml.new" "$dir/Cargo.toml"; then rm "$dir/Cargo.toml.new"; else mv "$dir/Cargo.toml.new" "$dir/Cargo.toml"; fi; }
# cg <dir> <state> <log> <cargo args...>
cg() { local dir=$1 s=$2 log=$3; shift 3; (cd "$dir" && env $(state_env "$s") CARGO_NET_OFFLINE=true cargo "$@" > "$log" 2>&1); }
runapp() { (cd "$1" && env $(state_env "$2") ./target/debug/app); }
# Dependency libraries, as `shasum` lines relative to target/debug/build. Not the app and not
# ./pdep: local packages are built incrementally, whose object names (in the rlib) vary per build.
# Not odep: it embeds its workspace's OUT_DIR (the binaries check it instead).
libsums() { (cd "$1/target/debug/build" && for u in */*/out; do
  case $u in app/*|odep/*) continue ;; esac; grep -q 'pdep/src/lib.rs' "$u"/*.d 2>/dev/null && continue
  find "$u" -type f \( -name '*.rlib' -o -name '*.rmeta' -o -name '*.dylib' \); done | sort | xargs shasum -a 256); }
matches_ref() { (cd "$1/target/debug/build" && shasum -a 256 -c --quiet "$W/man/$2") ; }
stagger() { sleep "0.$((RANDOM % 4))$((RANDOM % 10))"; }

# par <log-prefix> <fn> <ws-dir:state>... : run "<fn> <dir> <state> <log>" for each at once.
# Sets $par_failed to the dirs whose command failed.
par() {
  local pre=$1 fn=$2; shift 2
  local pids=() items=("$@") i
  for i in "${items[@]}"; do
    local d=${i%:*} s=${i##*:}
    ( stagger; $fn "$d" "$s" "$pre.$(basename "$d").log" ) & pids+=($!)
  done
  par_failed=""
  for i in "${!pids[@]}"; do wait "${pids[$i]}" || par_failed="$par_failed $(basename "${items[$i]%:*}")"; done
  [ -z "$par_failed" ]
}
build() { cg "$1" "$2" "$3" build; }
rebuild_noop() { cg "$1" "$2" "$3" build && ! grep -q Compiling "$3"; }
ctest() { cg "$1" "$2" "$3" test -q && grep -q '1 passed' "$3"; }
behaves() { [ "$(runapp "$1" "$2")" = "$(expect "$2")" ] && [ "$(cd "$1" && ./target/debug/app --version)" = "app 0.1.0" ]; }
matches() { matches_ref "$1" "$2" > "$3" 2>&1; }
# verify <label> <dir:state>... : builds already done; check behaviour, references, no-op rebuild, tests.
verify() {
  local label=$1; shift
  local bad="" i
  for i in "$@"; do behaves "${i%:*}" "${i##*:}" || bad="$bad $(basename "${i%:*}")"; done
  check "$label: binaries print the expected line for their state${bad:+ (wrong:$bad)}" "[ -z '$bad' ]"
  bad=""
  for i in "$@"; do matches_ref "${i%:*}" "${i##*:}" > "$L.$(basename "${i%:*}").cmp" 2>&1 || bad="$bad $(basename "${i%:*}")"; done
  check "$label: dependency libraries byte-identical to the reference${bad:+ (differ:$bad)}" "[ -z '$bad' ]"
  par "$L.nop" rebuild_noop "$@"; check "$label: cargo build again is a no-op everywhere${par_failed:+ (rebuilt:$par_failed)}" "[ -z '$par_failed' ]"
  par "$L.test" ctest "$@"; check "$label: cargo test passes everywhere${par_failed:+ (failed:$par_failed)}" "[ -z '$par_failed' ]"
}
reused() { cat "$@" 2>/dev/null | grep -c ': reused from ' ; }
addws() { (cd "$R" && for n in "$@"; do jj workspace add "$n" >/dev/null 2>&1 || exit 1; done); }
forget() { (cd "$R" && jj workspace forget "$@" >/dev/null 2>&1); }

cd "$R"
refitems=(); for s in $(seq 0 $((NSTATES-1))); do
  (cd "$REF" && jj workspace add "r$s" >/dev/null 2>&1); set_state "$RWS/r$s" "$s"; refitems+=("$RWS/r$s:$s")
done
L=$W/logs/ref
# Fetch the v2 branch once (file:// git, no network); every build after this runs offline.
check "fetch dependencies of every state" "for s in \$(seq 0 $((NSTATES-1))); do cd $RWS/r\$s && cargo fetch -q || exit 1; done"
check "reference: wrapper is remap-only" "grep -q '__aivs-rustc .* remap \"' $RWS/.cargo/aivs-rustc"
t=$SECONDS; par "$L.build" build "${refitems[@]}"
check "reference: $NSTATES states build at once (remap only)${par_failed:+ (failed:$par_failed)}" "[ -z '$par_failed' ]"
note "reference builds: $((SECONDS - t)) s"
for s in $(seq 0 $((NSTATES-1))); do libsums "$RWS/r$s" > "$W/man/$s"; done
bad=""; for i in "${refitems[@]}"; do behaves "${i%:*}" "${i##*:}" || bad="$bad ${i##*:}"; done
check "reference: binaries print the expected line per state${bad:+ (wrong states:$bad)}" "[ -z '$bad' ]"
check "reference: states differ in their libraries" "! cmp -s $W/man/0 $W/man/1 && ! cmp -s $W/man/0 $W/man/2 && ! cmp -s $W/man/0 $W/man/5 && [ \$(wc -l < $W/man/0) -ge 10 ]"
check "reference: no reuse (off)" "[ \$(reused $L.build.*) = 0 ]"

on() { case " $ONLY " in *" $1 "*) return 0 ;; esac; return 1; }
live=()   # workspaces currently in the repo (forgotten between scenarios to bound disk use)

# ---------------------------------------------------------------- 1: clean builds at once
if on 1; then
  echo "scenario 1: $NWS clean builds at once, $ITER rounds"; t=$SECONDS; prev=(); rr=0
  for it in $(seq 1 "$ITER"); do
    names=(); items=(); for j in $(seq 1 "$NWS"); do names+=("s1r$it-$j"); items+=("$WS/s1r$it-$j:0"); done
    addws "${names[@]}" || { check "round $it: workspace add" false; continue; }
    L=$W/logs/s1r$it
    par "$L.build" build "${items[@]}"; check "1/$it: $NWS clean builds at once succeed${par_failed:+ (failed:$par_failed)}" "[ -z '$par_failed' ]"
    verify "1/$it" "${items[@]}"
    n=$(reused $L.build.*); note "round $it: $n units reused"
    [ "$it" -gt 1 ] && rr=$((rr + n))
    [ ${#prev[@]} -gt 0 ] && forget "${prev[@]}"
    prev=("${names[@]}")
  done
  live+=("${prev[@]}")
  [ "$ITER" -gt 1 ] && check "1: rounds 2+ reused dependency units from donors ($rr)" "[ $rr -gt 0 ]"
  note "scenario 1: $((SECONDS - t)) s"
fi

# ---------------------------------------------------------------- 2: different dependency states at once
if on 2; then
  echo "scenario 2: $NWS workspaces in $NSTATES dependency states, $ITER rounds"; t=$SECONDS; rr=0
  names=(); for j in $(seq 1 "$NWS"); do names+=("s2-$j"); done
  addws "${names[@]}" || check "2: workspace add" false
  for it in $(seq 1 "$ITER"); do
    items=(); for j in $(seq 1 "$NWS"); do s=$(( (j + it) % NSTATES )); set_state "$WS/s2-$j" $s; items+=("$WS/s2-$j:$s"); done
    L=$W/logs/s2r$it
    par "$L.build" build "${items[@]}"; check "2/$it: builds in mixed states succeed${par_failed:+ (failed:$par_failed)}" "[ -z '$par_failed' ]"
    verify "2/$it" "${items[@]}"
    n=$(reused $L.build.*); rr=$((rr + n)); note "round $it: $n units reused"
  done
  check "2: dependency units were reused across workspaces ($rr)" "[ $rr -gt 0 ]"
  live+=("${names[@]}")
  note "scenario 2: $((SECONDS - t)) s"
fi

# ---------------------------------------------------------------- 3: donor churn and forget
churn() { # <dir> <unused> <log>: clean and rebuild dependencies in other states
  local d=$1 log=$3 s
  for s in 3 1 0; do
    (cd "$d" && CARGO_NET_OFFLINE=true cargo clean -q -p dep -p mid -p serde_json -p serde -p itoa) >> "$log" 2>&1 || return 1
    set_state "$d" $s; cg "$d" $s "$log.$s" build || return 1
  done
}
if on 3; then
  echo "scenario 3: donor churn and forget during $((NWS - 2)) builds, $ITER rounds"; t=$SECONDS
  rr=0; rf=0
  for it in $(seq 1 "$ITER"); do
    # The churning donor and the one that gets forgotten are the only donors.
    [ ${#live[@]} -gt 0 ] && forget "${live[@]}"; live=()
    L=$W/logs/s3r$it; dn=s3d$it; fn=s3f$it
    names=(); items=(); for j in $(seq 1 $((NWS - 2))); do names+=("s3r$it-$j"); items+=("$WS/s3r$it-$j:0"); done
    addws "$dn" "$fn" "${names[@]}" || check "3/$it: workspace add" false
    par "$L.donor" build "$WS/$dn:0" "$WS/$fn:0"
    check "3/$it: donors built" "[ -z '$par_failed' ]"
    ( churn "$WS/$dn" 0 "$L.churn.log" ) & cpid=$!
    ( sleep "$((RANDOM % 2)).$((RANDOM % 10))"; forget "$fn" ) & fpid=$!
    par "$L.build" build "${items[@]}"; check "3/$it: builds during donor churn and forget succeed${par_failed:+ (failed:$par_failed)}" "[ -z '$par_failed' ]"
    wait $cpid; crc=$?; wait $fpid; frc=$?
    check "3/$it: donor churn (clean -p, rebuild in states 3, 1, 0) succeeded" "[ $crc = 0 ]"
    check "3/$it: forget of a donor during the builds succeeded" "[ $frc = 0 ] && [ ! -d $WS/$fn ]"
    verify "3/$it" "${items[@]}" "$WS/$dn:0"
    n=$(reused $L.build.*); rr=$((rr + n)); m=$(cat $L.build.* | grep -c "reused from .*/$fn\$"); rf=$((rf + m))
    note "round $it: $n units reused ($m from the forgotten donor; fallbacks: $(cat $L.build.* | grep -c 'reuse of .* failed'))"
    forget "$dn" "${names[@]:1}"; live=("${names[0]}")
  done
  check "3: units were reused during churn ($rr)" "[ $rr -gt 0 ]"
  note "scenario 3: $((SECONDS - t)) s ($rf units came from a donor that was then forgotten)"
fi

# ---------------------------------------------------------------- 4: one workspace, several cargo commands
c_build() { cg "$1" "$2" "$3" build; }
c_test() { cg "$1" "$2" "$3" test --no-run; }
c_check() { cg "$1" "$2" "$3" check; }
if on 4; then
  echo "scenario 4: cargo build + test --no-run + check at once in one workspace (x2), $ITER rounds"; t=$SECONDS; rr=0
  for it in $(seq 1 "$ITER"); do
    L=$W/logs/s4r$it; a=s4r$it-a; b=s4r$it-b
    addws "$a" "$b" || check "4/$it: workspace add" false
    s=$((it % 2 ? 0 : 3))   # also with a build-script env state
    pids=(); for w in $a $b; do for c in c_build c_test c_check; do
      ( stagger; $c "$WS/$w" $s "$L.$w.$c.log" ) & pids+=($!)
    done; done
    ok=0; for p in "${pids[@]}"; do wait "$p" && ok=$((ok+1)); done
    check "4/$it: 6 concurrent cargo commands (3 per workspace) succeed ($ok/6)" "[ $ok = 6 ]"
    check "4/$it: test binaries were built" "[ -n \"\$(find $WS/$a/target/debug/build/app -name 'app-*' -type f -perm +111)\" ] && [ -n \"\$(find $WS/$b/target/debug/build/app -name 'app-*' -type f -perm +111)\" ]"
    check "4/$it: no wrapper errors (odep is never recorded)" "! grep -h 'aivs-rustc: cannot\\|not recorded' $L.*.log | grep -v 'odep-[0-9a-f]*: not recorded: output .* contains the workspace path'"
    verify "4/$it" "$WS/$a:$s" "$WS/$b:$s"
    n=$(reused $L.*.log); rr=$((rr + n)); note "round $it: $n units reused"
    [ ${#live[@]} -gt 0 ] && forget "${live[@]}"; live=("$a" "$b")
  done
  check "4: units were reused ($rr)" "[ $rr -gt 0 ]"
  note "scenario 4: $((SECONDS - t)) s"
fi

# ---------------------------------------------------------------- 5: dedup while building
if on 5; then
  echo "scenario 5: jj aivs dedup (loop) and dedup --watch during builds, $ITER rounds"; t=$SECONDS; rr=0
  [ ${#live[@]} -gt 0 ] && forget "${live[@]}"; live=()
  names=(); for j in $(seq 1 "$NWS"); do names+=("s5-$j"); done
  addws "${names[@]}" || check "5: workspace add" false
  (cd "$R" && exec jj aivs dedup --watch --quiet-period 1 --min-size 1 > "$W/logs/s5.watch.log" 2>&1) & wpid=$!
  for it in $(seq 1 "$ITER"); do
    L=$W/logs/s5r$it
    items=(); for j in $(seq 1 "$NWS"); do s=$(( (j * 2 + it) % NSTATES )); set_state "$WS/s5-$j" $s; items+=("$WS/s5-$j:$s"); done
    rm -f "$W/stop"
    ( cd "$R"; k=0; while [ ! -e "$W/stop" ]; do k=$((k+1)); jj aivs dedup --quiet-period 0 --include-busy --min-size 1 >> "$L.dedup.log" 2>&1 || echo "dedup pass $k failed" >> "$L.dedup.err"; done ) & dpid=$!
    par "$L.build" build "${items[@]}"; touch "$W/stop"; wait $dpid
    check "5/$it: builds during dedup succeed${par_failed:+ (failed:$par_failed)}" "[ -z '$par_failed' ]"
    check "5/$it: dedup passes ran and did not fail" "grep -q Replaced $L.dedup.log && [ ! -s $L.dedup.err ]"
    note "round $it: $(grep -c Replaced $L.dedup.log) dedup passes, $(grep -h '^Replaced' $L.dedup.log | awk '{s+=$2} END {print s+0}') files replaced; $(reused $L.build.*) units reused"
    rr=$((rr + $(reused $L.build.*)))
    verify "5/$it" "${items[@]}"
  done
  kill -INT $wpid; wait $wpid
  check "5: dedup --watch ran and stopped cleanly" "grep -q stopped $W/logs/s5.watch.log"
  check "5: units were reused ($rr)" "[ $rr -gt 0 ]"
  # A final full pass, then everything still builds as a no-op and behaves.
  check "5: final dedup pass" "cd $R && jj aivs dedup --quiet-period 0 --include-busy --min-size 1 > $W/logs/s5.final.log 2>&1"
  L=$W/logs/s5final; verify "5/after dedup" "${items[@]}"
  live=("${names[@]}")
  note "scenario 5: $((SECONDS - t)) s"
fi

# ---------------------------------------------------------------- 6: interrupted builds
# Ctrl-C (SIGINT to the build's process group: cargo, the wrapper, rustc) at a random moment while
# workspaces build and reuse, then build again: correct, and nothing half-written is reused.
# (Background jobs start with SIGINT ignored, which exec keeps: the launcher restores it.)
sigbuild() { # <dir> <state> <log>: build in a new process group, SIGINT it after a random delay
  (cd "$1" && exec env $(state_env "$2") CARGO_NET_OFFLINE=true python3 -I -c 'import os,sys,signal; os.setsid(); signal.signal(signal.SIGINT, signal.SIG_DFL); os.execvp(sys.argv[1], sys.argv[1:])' cargo build > "$3" 2>&1) & local p=$!
  sleep "$((RANDOM % 3)).$((RANDOM % 10))$((RANDOM % 10))"; kill -INT -- "-$p" 2>/dev/null; wait $p
  return 0
}
if on 6; then
  echo "scenario 6: builds interrupted at random moments, then rebuilt, $ITER rounds"; t=$SECONDS; rr=0
  for it in $(seq 1 "$ITER"); do
    L=$W/logs/s6r$it
    names=(); items=(); for j in $(seq 1 "$NWS"); do names+=("s6r$it-$j"); s=$(( (j + it) % NSTATES )); items+=("$WS/s6r$it-$j:$s"); done
    addws "${names[@]}" || check "6/$it: workspace add" false
    for i in "${items[@]}"; do set_state "${i%:*}" "${i##*:}"; done
    par "$L.int1" sigbuild "${items[@]}"
    par "$L.int2" sigbuild "${items[@]}"
    n=0; for f in "$L".int*; do grep -q Finished "$f" || n=$((n+1)); done
    par "$L.build" build "${items[@]}"; check "6/$it: rebuilds after interrupted builds succeed${par_failed:+ (failed:$par_failed)}" "[ -z '$par_failed' ]"
    verify "6/$it" "${items[@]}"
    m=$(( $(reused $L.int*) + $(reused $L.build.*) )); rr=$((rr + m))
    note "round $it: $n of $((2 * NWS)) builds interrupted; $m units reused"
    [ ${#live[@]} -gt 0 ] && forget "${live[@]}"; live=("${names[@]}")
  done
  check "6: units were reused ($rr)" "[ $rr -gt 0 ]"
  note "scenario 6: $((SECONDS - t)) s"
fi

# ---------------------------------------------------------------- 7: trusted donors only (default)
if on 7; then
  echo "scenario 7: default trust (warm base only): $NWS workspaces at once while the base is warmed again, $ITER rounds"; t=$SECONDS; rr=0
  [ ${#live[@]} -gt 0 ] && forget "${live[@]}"; live=()
  # An untrusted donor that holds the units of two states: it must never be used now.
  addws s7donor && for s in 1 0; do set_state "$WS/s7donor" $s; cg "$WS/s7donor" $s "$W/logs/s7donor.$s.log" build; done
  check "7: opt-in off (default trust)" "cd $R && jj config set --repo aivs.cargo.reuse-from-workspaces false && jj workspace add s7x >/dev/null 2>&1 && grep -q 'remap,reuse \"' $WS/.cargo/aivs-rustc"
  check "7: jj aivs warm" "cd $R && CARGO_NET_OFFLINE=true jj aivs warm > $W/logs/s7.warm.log 2>&1"
  check "7: odep not in the warm base" "! ls $R.aivs/bases/main.warm/target/debug/build/odep/*/out/.aivs-rustc-odep-*"
  for it in $(seq 1 "$ITER"); do
    L=$W/logs/s7r$it
    names=(); items=(); for j in $(seq 1 "$NWS"); do names+=("s7r$it-$j"); s=$(( (j + it) % NSTATES )); items+=("$WS/s7r$it-$j:$s"); done
    addws "${names[@]}" || check "7/$it: workspace add" false
    for i in "${items[@]}"; do set_state "${i%:*}" "${i##*:}"; done
    ( cd "$R" && CARGO_NET_OFFLINE=true jj aivs warm > "$L.warm.log" 2>&1 ) & wpid=$!
    par "$L.build" build "${items[@]}"; check "7/$it: builds while the base is warmed again succeed${par_failed:+ (failed:$par_failed)}" "[ -z '$par_failed' ]"
    wait $wpid; wrc=$?; check "7/$it: the concurrent warm succeeded" "[ $wrc = 0 ] && grep -q 'Warmed base main' $L.warm.log"
    verify "7/$it" "${items[@]}"
    n=$(cat $L.build.* | grep -c ': reused from .*/bases/main.warm (trusted)$'); rr=$((rr + n))
    check "7/$it: nothing reused from a workspace or an untrusted base" "! cat $L.build.* | grep ': reused from ' | grep -v '/bases/main.warm (trusted)\$'"
    note "round $it: $n units reused from the warm base"
    [ ${#live[@]} -gt 0 ] && forget "${live[@]}"; live=("${names[@]}")
  done
  check "7: units were reused from the warm base ($rr)" "[ $rr -gt 0 ]"
  forget s7donor s7x
  note "scenario 7: $((SECONDS - t)) s"
fi

# ---------------------------------------------------------------- records and leftovers
cat > "$W/records.py" <<'EOF'
import json, os, sys
bad = []; n = 0
for root in sys.argv[1:]:
    for d, dirs, files in os.walk(root):
        # <home>/trash: forgotten workspaces, being deleted while this runs.
        dirs[:] = [x for x in dirs if x not in ('.jj', '.git') and not (x == 'trash' and d == sys.argv[1])]
        for f in files:
            p = os.path.join(d, f)
            if f.startswith('.aivs-tmp.') or f.startswith('.aivs-dedup.') or (f.startswith('.aivs-rustc-') and '.tmp.' in f):
                bad.append('leftover temporary file ' + p); continue
            if f.startswith('.aivs-rustc-') and f.endswith('.json') or f == 'dedup-index.json':
                n += 1
                try:
                    j = json.load(open(p))
                except Exception as e:
                    bad.append('torn/unparsable %s: %s' % (p, e)); continue
                if f == 'dedup-index.json': continue
                for k in ('key', 'inputs', 'env_deps', 'outputs', 'stderr', 'dep_info'):
                    if k not in j: bad.append('%s: no %s' % (p, k))
                for o in j.get('outputs', []):
                    q = os.path.join(d, o['name'])
                    try:
                        st = os.stat(q)
                    except OSError:
                        bad.append('%s: output %s missing' % (p, o['name'])); continue
                    if st.st_size != o['size'] or st.st_mtime_ns != o['mtime_ns']:
                        bad.append('%s: output %s changed after it was recorded' % (p, o['name']))
print('%d records' % n)
for b in bad: print(b)
sys.exit(1 if bad else 0)
EOF
check "records: every .aivs-rustc-*.json and dedup-index.json parses, outputs as recorded, no temporary files" "python3 -I $W/records.py $R.aivs $RWS > $W/logs/records.txt 2>&1"
cat "$W/logs/records.txt" | head -20
check "verify" "cd $R && jj aivs verify"
check "main checkout clean" "cd $R && jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"

echo "reflink cargo concurrent: $pass passed, $fail failed ($((SECONDS - T0)) s; load: $(sysctl -n vm.loadavg 2>/dev/null))"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
if [ $fail != 0 ]; then echo "logs: $W/logs"; elif [ -z "${KEEP:-}" ]; then rm -rf "$W"; fi
[ $fail = 0 ]
