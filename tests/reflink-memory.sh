#!/bin/bash
# The maintenance daemon's memory follows the files that exist, not the changes there ever were
# (macOS): live heap allocations (vmmap; not RSS, which drops when macOS swaps the daemon out, and
# not dependent on load) after rounds of adding and forgetting a workspace, and of creating,
# growing and deleting files in one, with a rescan far away.
#   tests/reflink-memory.sh [workdir]   (workdir on APFS)
#   AIVS_BIN=<aivs binary>              test that binary instead of building target/release/aivs
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-memory.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
BIN=${AIVS_BIN:-$here/target/release/aivs}
[ -n "${AIVS_BIN:-}" ] || (cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$BIN" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[aivs.dedup]\nquiet-period = 1\ngrace = 0\n[aivs.auto]\nwarm = false\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
N=3000; R=$W/repo; H=$R.aivs; WS=$H/workspaces; ST=$H/maint.json
st() { python3 -c "import json; d=json.load(open('$ST')); print($1)" 2>/dev/null; }
# Until the daemon has caught up with exactly $1 files indexed, twice 1 s apart (at most 180 s).
settled() {
  local t=0 ok=0
  while [ $t -lt 180 ]; do
    if [ "$(st "d['caught_up'] and d['files_indexed'] == $1")" = True ]; then ok=$((ok+1)); else ok=0; fi
    [ $ok -ge 2 ] && return 0
    sleep 1; t=$((t+1))
  done
  echo "timeout: $(st '(d["caught_up"], d["pending"], d["retry"], d["files_indexed"])'), wanted $1"; return 1
}
allocs() { vmmap --summary "$(st 'd["pid"]')" 2>/dev/null | awk '/^DefaultMallocZone/ { print $6 }'; }
# $2 different files under $1, few sizes: every one has to be hashed. With "grow": append to them.
files() {
  python3 -I - "$1" "$2" "${3:-}" <<'PY'
import os, sys
d, n, grow = sys.argv[1], int(sys.argv[2]), sys.argv[3]
for i in range(n):
    p = "%s/d%02d/some-module-file-%d.js" % (d, i // 100, i)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "ab" if grow else "wb") as f:
        f.write(os.urandom(100 + i if grow else 5000 + i % 20))
PY
}
mkdir -p "$R" && cd "$R" && git init -q && echo x > a && echo /gen/ > .gitignore
git add -A && git -c user.name=t -c user.email=t@t commit -qm init && jj git init --colocate >/dev/null 2>&1
files "$R/gen" $N
check "init and add" "jj aivs init && jj workspace add a"
FULL=$((3 * N))
check "caught up" "settled $FULL"

for r in 1 2 3 4; do
  check "round $r: workspace added" "jj workspace add x$r && settled $((FULL + N))"
  check "round $r: workspace forgotten" "jj workspace forget x$r && settled $FULL"
  A[$r]=$(allocs)
done
echo "live allocations after add+forget: ${A[*]}"
check "the rounds hashed the files (the hash cache was in use)" "[ \$(st 'd[\"totals\"][\"hashed_bytes\"]') -gt $((N * 5000 * 5)) ]"
check "add+forget $N files: nothing left behind" "[ -n \"${A[1]}\" ] && [ ${A[4]:-0} -gt 0 ] && [ $((${A[4]:-0} - ${A[1]:-0})) -lt $((N / 2)) ]"

for r in 1 2 3 4; do
  files "$WS/a/more" $N; check "round $r: created" "settled $((FULL + N))"
  files "$WS/a/more" $N grow; sleep 2; check "round $r: grown" "settled $((FULL + N))"
  rm -rf "$WS/a/more"; check "round $r: deleted" "settled $FULL"
  B[$r]=$(allocs)
done
echo "live allocations after create+grow+delete: ${B[*]}"
check "create, grow, delete $N files: nothing left behind" "[ -n \"${B[1]}\" ] && [ ${B[4]:-0} -gt 0 ] && [ $((${B[4]:-0} - ${B[1]:-0})) -lt $((N / 2)) ]"
echo "full passes: $(st 'd["totals"]["full_passes"]') (1, or more if FSEvents dropped events)"

p=$(st 'd["pid"]'); [ -n "$p" ] && kill -TERM "$p"
for i in $(seq 50); do kill -0 "$p" 2>/dev/null || break; sleep 0.2; done
echo "reflink-memory: $pass passed, $fail failed"
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
