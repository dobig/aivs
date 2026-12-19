#!/bin/bash
# The maintenance daemon with a big workspace (field test of a 260k-file pnpm monorepo, macOS):
# removing a subtree of 250k indexed files must take seconds, not hours (the index used to scan all
# its keys for every vanished path); a SIGTERM must stop the daemon within about a second, also in
# the middle of that work; deleting the aivs home must stop it within seconds; `jj workspace
# forget` of the big workspace must return at once (trash.rs) without an event storm for the
# daemon; and the status must show a running pass's progress.
#   tests/reflink-daemon-scale.sh [workdir]      (workdir on APFS; N=250000 files by default)
#   AIVS_BIN=<aivs binary>                       test that binary instead of building target/release/aivs
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-scale.XXXXXX)}
N=${N:-250000}
export PATH=$HOME/.cargo/bin:$PATH
BIN=${AIVS_BIN:-$here/target/release/aivs}
[ -n "${AIVS_BIN:-}" ] || (cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$BIN" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[aivs.dedup]\nquiet-period = 2\n[aivs.auto]\nwarm = false\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
ms() { python3 -c 'import time; print(int(time.time()*1000))'; }
R=$W/repo; H=$R.aivs; WS=$H/workspaces; ST=$H/maint.json
st() { python3 -c "import json,sys; d=json.load(open('$ST')); print($1)" 2>/dev/null; }
dpid() { st 'd["pid"] if d["state"] != "stopped" else 0'; }
alive() { local p; p=$(dpid); [ -n "$p" ] && [ "$p" != 0 ] && kill -0 "$p" 2>/dev/null; }
# Wait (at most $2 s) until the daemon has indexed $1 files or fewer/more ($3: le or ge) and nothing is pending.
wait_indexed() {
  local t=0
  while [ $t -lt $(( $2 * 5 )) ]; do
    if [ "$(st "d['pending'] == 0 and d['files_indexed'] $3 $1 and d['state'] == 'watching'")" = True ]; then return 0; fi
    sleep 0.2; t=$((t+1))
  done
  echo "timeout: $(st '(d["state"], d["pending"], d["files_indexed"])')"; return 1
}
# $N clones (clonefile: no data blocks) of one 8 KiB file under $1/big: one size group, one cluster.
mkbig() {
  python3 -I - "$1" "$N" <<'EOF'
import ctypes, os, sys
libc = ctypes.CDLL(None, use_errno=True)
d, n = sys.argv[1], int(sys.argv[2])
os.makedirs(d + "/big", exist_ok=True)
src = d + "/big/seed"
with open(src, "wb") as f:
    f.write(os.urandom(8192))
for i in range(n - 1):
    sub = "%s/big/d%03d" % (d, i // 1000)
    if i % 1000 == 0:
        os.makedirs(sub, exist_ok=True)
    if libc.clonefile(src.encode(), ("%s/f%d" % (sub, i)).encode(), 0) != 0:
        sys.exit("clonefile: errno %d" % ctypes.get_errno())
EOF
}
mkdir -p "$R/src" && cd "$R"
git init -q && echo 'x' > src/a.txt && head -c 8192 /dev/urandom > src/blob.bin
git add -A && git -c user.name=t -c user.email=t@t commit -qm init
jj git init --colocate >/dev/null 2>&1
check "init and add" "jj aivs init && jj workspace add a1"
check "the daemon runs" "sleep 1 && alive"
base=$(st 'd["files_indexed"]')

t0=$(ms); mkbig "$WS/a1"; echo "made $N clones in $(( $(ms) - t0 )) ms"
check "$N new files indexed" "wait_indexed $((base + N - 10)) 300 '>='"
echo "indexed: $(st 'd["files_indexed"]') files, pending $(st 'd["pending"]')"

# ---- Remove the whole subtree: one range removal.
t0=$(ms); rm -rf "$WS/a1/big"; t1=$(ms)
check "250k-file subtree removed from the index within 20 s of the rm" "wait_indexed $((base + 10)) 25 '<='"
t2=$(ms); echo "rm -rf took $((t1 - t0)) ms; the daemon dropped the subtree $((t2 - t1)) ms after it (quiet period 2 s)"
check "the daemon is idle afterwards (CPU < 20 %)" "sleep 3 && [ \"\$(ps -o %cpu= -p \$(dpid) | awk '{print int(\$1)}')\" -lt 20 ]"

# ---- SIGTERM in the middle of a storm of 250k vanished paths: stops within ~1 s.
mkbig "$WS/a1"
check "indexed again" "wait_indexed $((base + N - 10)) 300 '>='"
p=$(dpid)
rm -rf "$WS/a1/big" & rmpid=$!
sleep 1.5
t0=$(ms); kill -TERM "$p"
for i in $(seq 100); do kill -0 "$p" 2>/dev/null || break; sleep 0.05; done; t1=$(ms)
check "SIGTERM during the removal storm: exited within 1.5 s ($((t1 - t0)) ms)" "! kill -0 $p 2>/dev/null && [ $((t1 - t0)) -lt 1500 ]"
wait $rmpid
check "status says stopped by a signal" "[ \"\$(st 'd[\"stop_reason\"]')\" = signal ]"
check "the next jj command starts it again" "jj st >/dev/null 2>&1 && sleep 1 && alive"

# ---- Progress in the status during a long pass, and `jj workspace forget` of a big workspace.
mkbig "$WS/a1"
check "indexed again (2)" "wait_indexed $((base + N - 10)) 300 '>='"
jj workspace add a2 >/dev/null 2>&1
kill -TERM "$(dpid)"; for i in $(seq 50); do alive || break; sleep 0.1; done
jj st >/dev/null 2>&1   # restarts it: the initial full pass over ~3x$N files
seen=0
for i in $(seq 100); do
  [ "$(st 'd["progress"] is not None and d["progress"]["files_scanned"] > 0')" = True ] && { seen=1; break; }
  sleep 0.1
done
check "maint.json shows the running full pass's progress (files scanned)" "[ $seen = 1 ]"
check "jj aivs status shows it" "[ $seen = 1 ] && jj aivs status | grep -Eq 'pass running|caught up|watching|replaced'"
check "full pass done" "wait_indexed $((base + N - 10)) 300 '>='"
t0=$(ms); jj workspace forget a1 >/dev/null 2>&1; t1=$(ms)
check "forget of a $N-file workspace returns in under 3 s ($((t1 - t0)) ms)" "[ ! -e $WS/a1 ] && [ $((t1 - t0)) -lt 3000 ]"
check "the git worktree metadata is gone at once" "! git worktree list | grep -q $WS/a1"
check "the trash is emptied in the background" "for i in \$(seq 300); do [ ! -e $H/trash ] && break; sleep 0.2; done; [ ! -e $H/trash ]"
check "the daemon dropped a1 without a storm (index back, nothing pending)" "wait_indexed $((base + 10)) 30 '<='"
check "and is idle (CPU < 20 %)" "sleep 3 && [ \"\$(ps -o %cpu= -p \$(dpid) | awk '{print int(\$1)}')\" -lt 20 ]"

# ---- A trash left behind by a crash is emptied by the next daemon start.
mkdir -p "$H/trash/leftover.1.2/x" && echo y > "$H/trash/leftover.1.2/x/f"
kill -TERM "$(dpid)"; for i in $(seq 50); do alive || break; sleep 0.1; done
jj st >/dev/null 2>&1
check "leftover trash emptied after a daemon restart" "for i in \$(seq 100); do [ ! -e $H/trash ] && break; sleep 0.1; done; [ ! -e $H/trash ]"

# ---- Deleting the home stops the daemon within seconds of the rm.
p=$(dpid)
rm -rf "$H"; t0=$(ms)
for i in $(seq 100); do kill -0 "$p" 2>/dev/null || break; sleep 0.1; done; t1=$(ms)
check "aivs home deleted: the daemon exited within 5 s ($((t1 - t0)) ms)" "! kill -0 $p 2>/dev/null && [ $((t1 - t0)) -lt 5000 ]"

echo "reflink daemon scale: $pass passed, $fail failed"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
