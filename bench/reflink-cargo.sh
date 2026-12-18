#!/bin/bash
# Two reflink workspaces of this repository building with cargo (debug profile), macOS/APFS.
#   bench/reflink-cargo.sh clean|depchange off|remap|reuse|warm|workspaces [workdir]
# clean:     no target/ in the base; `cargo build` in a1, then in a2; then `jj aivs dedup`.
# depchange: target/ built in the main checkout first; both workspaces make the same dependency
#            change (a serde_json feature), build, make one member edit, build; then dedup.
# Modes: off = aivs.cargo.remap-paths false (the PR #3 baseline), remap = aivs.cargo.reuse false,
# reuse = default (trusted donors only, none warm: like remap), warm = default after `jj aivs warm`
# (the base's dependencies built once, before the workspaces), workspaces =
# aivs.cargo.reuse-from-workspaces true (every workspace a donor; the default before trusted
# donors). Runs target/release/aivs as `jj` (nothing installed). REV (default 7dbe92f) is
# the commit of this repository that gets built. Disk numbers are `df` deltas (other activity on the
# volume adds noise).
set -uo pipefail
scenario=$1 mode=$2
SRC=$(cd "$(dirname "$0")/.." && pwd)
REV=${REV:-7dbe92f}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$SRC" && cargo build --release -q) || exit 1
W=${3:-/tmp/aivs-bench-cargo}/$scenario-$mode; rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$SRC/target/release/aivs" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n' > "$JJ_CONFIG"
git clone -q "$SRC" "$W/repo" && cd "$W/repo" && git checkout -q "$REV" || exit 1
now() { python3 -c 'import time; print(time.time())'; }
el() { python3 -c "print(round($(now)-$1,1))"; }
freek() { sync; sleep 1; df -k "$W" | awk 'NR==2{print $4}'; }
say() { echo "$scenario/$mode: $*"; }
if [ "$scenario" = depchange ]; then t0=$(now); cargo build -q; say "base build in the main checkout $(el $t0) s"; fi
jj git init --colocate >/dev/null 2>&1; jj aivs init --backend reflink >/dev/null
case $mode in
  off) jj config set --repo aivs.cargo.remap-paths false ;;
  remap) jj config set --repo aivs.cargo.reuse false ;;
  workspaces) jj config set --repo aivs.cargo.reuse-from-workspaces true ;;
  warm) t0=$(now); f=$(freek); n=$(jj aivs warm -- --offline 2>&1 | grep -c Compiling); say "jj aivs warm: $n packages compiled, $(el $t0) s, disk +$(( (f - $(freek))/1024 )) MiB ($(du -sk .jj/aivs/bases/main.warm | awk '{print int($1/1024)}') MiB in main.warm by du)" ;;
esac
jj workspace add a1 >/dev/null 2>&1; jj workspace add a2 >/dev/null 2>&1
WS=$W/repo/.jj/aivs/workspaces
f0=$(freek)
build() { local w=$1 what=$2; cd "$WS/$w"; t0=$(now); n=$(cargo build --offline 2>&1 | grep -c Compiling); f=$(freek); say "$w $what: $n packages compiled, $(el $t0) s, disk +$(( (f0 - f)/1024 )) MiB since the workspaces were made"; }
if [ "$scenario" = clean ]; then
  build a1 "clean build"; build a2 "clean build"
else
  build a1 "first build"; build a2 "first build"
  for w in a1 a2; do
    sed -i '' 's/^serde_json = "1.0.157"$/serde_json = { version = "1.0.157", features = ["arbitrary_precision"] }/' "$WS/$w/Cargo.toml"
    build $w "dependency change"
  done
  for w in a1 a2; do
    sed -i '' 's/^pub fn human(b: u64) -> String {$/pub fn human(b: u64) -> String {\n    std::hint::black_box(7u64);/' "$WS/$w/src/ops.rs"
    build $w "member edit"
  done
fi
cd "$W/repo"; f1=$(freek); t0=$(now)
r=$(jj aivs dedup --quiet-period 0 --include-busy 2>&1 | grep -E '^Replaced' | head -1); t=$(el $t0); f2=$(freek)
say "dedup: ${r:-nothing replaced} ($t s); df reclaimed $(( (f2 - f1)/1024 )) MiB; net for both workspaces +$(( (f0 - f2)/1024 )) MiB"
for w in a1 a2; do
  cd "$WS/$w"; n=$(cargo build --offline 2>&1 | grep -c Compiling)
  say "$w afterwards: rebuild compiles $n, binary $(./target/debug/aivs --version >/dev/null 2>&1 && echo runs || echo FAILS), jj st: $(jj st | grep -c '^[MAD] ') changes, git status: $(git status --porcelain | wc -l | tr -d ' ') lines"
done
[ -z "${KEEP:-}" ] && rm -rf "$W"
