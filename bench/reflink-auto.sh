#!/bin/bash
# The default macOS flow end to end on this repository (debug profile), with nothing but init,
# workspace add and cargo: how fast the builds are, how much disk they take over time, and how long
# the maintenance daemon takes to bring the workspaces to "one copy".
#   bench/reflink-auto.sh default|daemon-off|reuse-off [workdir]
# default:    everything default (the daemon dedups and warms the base).
# daemon-off: aivs.auto.dedup = aivs.auto.warm = false (as before the daemon: nothing shared after
#             the fact, no warm base).
# reuse-off:  aivs.cargo.reuse = false (no dependency reuse, so no warm; the daemon still dedups).
# Flow: the main checkout of REV (default 7dbe92f) is built once (a clone of it per mode, mtimes
# kept, so its target/ is fresh); jj aivs init; jj workspace add a1 a2 a3;
#   B  cargo build in a1, a2, a3 at once (cloned target/: should be a no-op);
#   C  at once: a1 and a2 make the same dependency change (a serde_json feature, rebuilds jj-lib and
#      jj-cli) and build, a3 runs cargo clean and builds from scratch (a fresh checkout);
#   D  one small edit of the aivs crate in each, cargo build (a1 and a2 at once, then a3);
#   wait until the daemon reports caught up (not in daemon-off);
#   E  a new workspace a4: cargo clean and build (what a fresh workspace costs once warm is done).
# Disk is sampled with df every 2 s (other activity on the volume adds noise). Runs
# target/release/aivs as `jj` (nothing installed); cargo works offline from ~/.cargo.
set -uo pipefail
mode=$1
SRC=$(cd "$(dirname "$0")/.." && pwd)
REV=${REV:-7dbe92f}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$SRC" && cargo build --release -q) || exit 1
B=${2:-/tmp/aivs-bench-auto}; mkdir -p "$B"; B=$(cd "$B" && pwd -P)
now() { python3 -c 'import time; print(time.time())'; }
el() { python3 -c "print(round($(now)-$1,1))"; }
load() { sysctl -n vm.loadavg | awk '{print $2}'; }
freek() { df -k "$B" | awk 'NR==2{print $4}'; }
# The built main checkout, once (shared by the modes; each mode clones it).
SEED=$B/seed
if [ ! -f "$SEED/.built" ]; then
  rm -rf "$SEED"; git clone -q "$SRC" "$SEED" && (cd "$SEED" && git checkout -q "$REV") || exit 1
  t0=$(now); (cd "$SEED" && cargo build --offline -q) || exit 1
  echo "seed: main checkout built in $(el $t0) s"; touch "$SEED/.built"
fi
W=$B/$mode; rm -rf "$W"; mkdir -p "$W/bin"
ln -s "$SRC/target/release/aivs" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
unset RUSTC_WRAPPER CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR AIVS_RUSTC_DEBUG
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n' > "$JJ_CONFIG"
cp -c -R -p "$SEED" "$W/repo" && rm -f "$W/repo/.built"
R=$W/repo; H=$R/.jj/aivs; WS=$H/workspaces; LOG=$W/bench.log
say() { echo "$mode: $*" | tee -a "$LOG"; }
# df sampler: elapsed s, free KiB, load, KiB held in the dedup quarantine (replaced files waiting for
# their grace period, from maint.json)
qkib() { python3 -c "import json; print(json.load(open('$H/maint.json')).get('quarantine_bytes', 0) // 1024)" 2>/dev/null || echo 0; }
T0=$(now)
( while :; do echo "$(el $T0) $(freek) $(load) $(qkib)" >> "$W/df.txt"; sleep 2; done ) & sampler=$!
trap 'kill $sampler 2>/dev/null' EXIT
mark() { echo "$(el $T0) $(freek) $(load) $(qkib) # $*" >> "$W/df.txt"; }
f_start=$(freek)
usage() { echo "+$(( (f_start - $(freek)) / 1024 )) MiB"; }
cd "$R"
n=$(cargo build --offline 2>&1 | grep -c Compiling); say "main checkout: cargo build compiles $n (fresh clone of the built seed)"
jj git init --colocate >/dev/null 2>&1
case $mode in
  daemon-off) jj config set --repo aivs.auto.dedup false; jj config set --repo aivs.auto.warm false ;;
  reuse-off) jj config set --repo aivs.cargo.reuse false ;;
  default) ;;
  *) echo "mode?"; exit 2 ;;
esac
say "load average $(load) at start; $(sysctl -n hw.ncpu) CPUs"
t0=$(now); jj aivs init > "$W/init.log" 2>&1; say "jj aivs init: $(el $t0) s, disk $(usage)"; mark init
t0=$(now); for w in a1 a2 a3; do jj workspace add $w >/dev/null 2>&1; done; say "jj workspace add a1 a2 a3: $(el $t0) s, disk $(usage)"; mark adds
build() { # <ws> <label> [setup...]: time a cargo build in a workspace, log how many packages compiled
  local w=$1 label=$2 t
  t=$(now); (cd "$WS/$w" && cargo build --offline > "$W/$w-$label.log" 2>&1); local rc=$?
  echo "$w $label: $(grep -c Compiling "$W/$w-$label.log") compiled, $(el $t) s$( [ $rc = 0 ] || echo ' FAILED')" >> "$W/builds.txt"
}
: > "$W/builds.txt"
t0=$(now); build a1 B & p1=$!; build a2 B & p2=$!; build a3 B & p3=$!; wait $p1 $p2 $p3; say "B (first build, 3 at once): $(el $t0) s, disk $(usage)"; mark B
for w in a1 a2; do
  sed -i '' 's/^serde_json = "1.0.157"$/serde_json = { version = "1.0.157", features = ["arbitrary_precision"] }/' "$WS/$w/Cargo.toml"
done
(cd "$WS/a3" && cargo clean -q)
t0=$(now); build a1 C-depchange & p1=$!; build a2 C-depchange & p2=$!; build a3 C-clean & p3=$!; wait $p1 $p2 $p3; say "C (a1, a2 dependency change; a3 from clean; at once): $(el $t0) s, disk $(usage)"; mark C
for w in a1 a2 a3; do
  sed -i '' 's/^pub fn human(b: u64) -> String {$/pub fn human(b: u64) -> String {\n    std::hint::black_box(7u64);/' "$WS/$w/src/ops.rs"
done
t0=$(now); build a1 D-edit & p1=$!; build a2 D-edit & p2=$!; wait $p1 $p2; build a3 D-edit; say "D (one edit each; a1, a2 at once, then a3): $(el $t0) s, disk $(usage)"; mark D
t_builds=$(now)
cat "$W/builds.txt" | sed "s/^/$mode:   /" | tee -a "$LOG"
st() { python3 -c "import json; d=json.load(open('$H/maint.json')); print($1)" 2>/dev/null; }
if [ "$mode" != daemon-off ]; then
  say "daemon: $(jj aivs status 2>/dev/null | grep '^daemon:' | cut -c1-300)"
  t0=$(now); since=$(python3 -c "print(int($t_builds*1000)+1500)")
  while :; do
    [ "$(st 'd["caught_up"] and (d["caught_up_since_ms"] or 0) > '"$since")" = True ] && break
    [ "$(python3 -c "print(int($(now)-$t0))")" -gt 2400 ] && { say "NOT caught up after 40 min"; break; }
    sleep 2
  done
  mark caught-up
  say "daemon caught up $(el $t0) s after the last build; disk $(usage); replaced $(st 'd["totals"]["replaced"]') files, reclaimed ~$(st 'round(d["totals"]["bytes_reclaimed"]/2**20)') MiB (estimate); warm: $(st 'd["warms"].get("main", {})')"
  dp=$(st 'd["pid"]'); say "daemon CPU time so far: $(ps -o time= -p $dp | tr -d ' ') (its own; the warm cargo build is a child: see warm-main.log)"
  say "dedup quarantine: peak $(awk '$4 > m {m = $4} END {print int(m/1024)}' "$W/df.txt") MiB held (replaced files in their grace period), now $(( $(qkib) / 1024 )) MiB; swapped back $(st 'd["totals"].get("swapped_back", 0)'), restored $(st 'd["totals"].get("quarantine_restored", 0)'), deleted $(st 'd["totals"].get("quarantine_deleted", 0)'), conflicts $(st 'd["totals"].get("quarantine_conflicts", 0)')"
fi
python3 -I "$SRC/bench/unshared.py" "$R" "$H" | sed "s/^/$mode: /" | tee -a "$LOG"
jj workspace add a4 >/dev/null 2>&1; (cd "$WS/a4" && cargo clean -q)
t0=$(now); build a4 E-clean; say "E (new workspace a4 from clean): $(tail -1 $W/builds.txt), disk $(usage)"; mark E
for w in a1 a2 a3 a4; do
  cd "$WS/$w"; n=$(cargo build --offline 2>&1 | grep -c Compiling)
  say "$w afterwards: rebuild compiles $n, binary $(./target/debug/aivs --version >/dev/null 2>&1 && echo runs || echo FAILS), jj st: $(jj st | grep -c '^[MAD] ') changes, git status: $(git status --porcelain | wc -l | tr -d ' ') lines"
done
cd "$R"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
kill $sampler 2>/dev/null
say "df samples (elapsed s, free KiB, load, quarantine KiB) in $W/df.txt; logs in $W"
