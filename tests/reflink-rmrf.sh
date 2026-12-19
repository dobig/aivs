#!/bin/bash
# `rm -rf` of a directory holding a repository and its aivs home while the maintenance daemon runs
# must succeed at the first try: the daemon must never write into a home or repository that is
# being deleted (no new status file, no recreated directory, also not on its exit path), and it
# must exit soon after (docs/jj-dist.md §12, "Stop").
#   tests/reflink-rmrf.sh [workdir] [rounds]   (workdir on APFS; rounds default 20)
#   AIVS_BIN=<aivs binary>                     test that binary instead of building target/release/aivs
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-rmrf.XXXXXX)}
N=${2:-20}
export PATH=$HOME/.cargo/bin:$PATH
BIN=${AIVS_BIN:-$here/target/release/aivs}
[ -n "${AIVS_BIN:-}" ] || (cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$BIN" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
# A short quiet period makes the daemon busy (status writes on every change) while rm runs.
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[aivs.dedup]\nquiet-period = 0.2\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
for i in $(seq 1 "$N"); do
  P=$W/round$i; R=$P/repo; H=$R.aivs
  mkdir -p "$R"
  (cd "$R" && git init -q && for d in a b c; do mkdir -p $d; for f in 1 2 3 4 5 6 7 8; do head -c 300000 /dev/urandom > $d/f$f.bin; done; done \
    && git add -A && git -c user.name=t -c user.email=t@t commit -qm init && jj git init --colocate >/dev/null 2>&1 \
    && jj aivs init >/dev/null 2>&1 && jj workspace add a1 >/dev/null 2>&1)
  # Daemon up (it holds its lock and wrote its status), then some writes for it to look at.
  t=0; while ! pgrep -f "__aivs-maint --home $H " >/dev/null && [ $t -lt 50 ]; do sleep 0.1; t=$((t+1)); done
  t=0; while ! grep -qs '"state": "\(watching\|scanning\)"' "$H/maint.json" && [ $t -lt 50 ]; do sleep 0.1; t=$((t+1)); done
  cp -R "$R/a" "$H/workspaces/a1/a-copy" 2>/dev/null; cp -R "$R/b" "$R/b-copy"
  sleep "0.$((RANDOM % 10))"
  err=$(rm -rf "$P" 2>&1); rc=$?
  check "round $i: rm -rf succeeded at the first try (rc $rc: $err)" "[ $rc = 0 ] && [ ! -e '$P' ]"
  t=0; while pgrep -f "__aivs-(maint|trash) --home $H" >/dev/null && [ $t -lt 50 ]; do sleep 0.1; t=$((t+1)); done
  check "round $i: no aivs process for the deleted home after 5 s" "! pgrep -f '__aivs-(maint|trash) --home $H'"
  check "round $i: nothing recreated" "[ ! -e '$P' ]"
  pkill -f "__aivs-(maint|trash) --home $H" 2>/dev/null; rm -rf "$P"
done
rm -rf "$W"
echo "reflink-rmrf: $pass passed, $fail failed"
[ $fail = 0 ]
