#!/bin/bash
# The maintenance daemon is a launchd job (docs/jj-dist.md §12, "Started by launchd"): it survives a
# harness that kills everything its agent session started (tests/agent_session.py), has none of the
# session's environment, and leaves no job behind. Also: the fallback when launchd can't, concurrent
# starts, restart on a settings or binary change, SIGKILL, rm -rf, odd paths.
#   tests/reflink-launchd.sh [workdir]   (workdir on APFS)
#   AIVS_BIN=<aivs binary>               test that binary instead of building target/release/aivs
#   ONLY_SESSION=1                       only the first part (an aivs that spawns the daemon fails it)
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-launchd.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
BIN=${AIVS_BIN:-$here/target/release/aivs}
[ -n "${AIVS_BIN:-}" ] || (cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
cp -c "$BIN" "$W/bin/aivs" 2>/dev/null || cp "$BIN" "$W/bin/aivs"; ln -s aivs "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
unset AIVS_LAUNCHCTL AIVS_DEDUP_TEST_HOOK
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
DOM=user/$(id -u)
st() { python3 -c "import json,sys; d=json.load(open(sys.argv[1])); print($1)" "$H/maint.json" 2>/dev/null; }
dpid() { st 'd["pid"] if d["state"] != "stopped" else 0'; }
alive() { local p; p=$(dpid); [ -n "$p" ] && [ "$p" != 0 ] && kill -0 "$p" 2>/dev/null; }
job() { st 'd.get("launchd") or ""'; }
loaded() { launchctl print "$1" >/dev/null 2>&1; }
gone() { local i; for i in $(seq 60); do loaded "$1" || return 0; sleep 0.05; done; return 1; }
died() { local i; for i in $(seq 100); do kill -0 "$1" 2>/dev/null || return 0; sleep 0.05; done; return 1; }
envof() { ps -Eww -p "$1" -o command=; }
# Every pid whose arguments name a home below $W, whatever the home is called.
ndaemons() { pgrep -f -- "__aivs-maint --home $H --mnt" | wc -l | tr -d ' '; }
JOBS=()
mk() { # mk <dir>: a repository with aivs set up; sets R, H, J. The daemon runs afterwards.
  R=$1/repo; H=$R.aivs; mkdir -p "$R"; cd "$R" || exit 1
  git init -q; echo hi > f; git add f; git -c user.name=t -c user.email=t@t commit -qm init
  jj git init --colocate >/dev/null 2>&1
  "${@:2}" jj aivs init > "$W/init.log" 2>&1
  J=$(job); [ -n "$J" ] && JOBS+=("$J")
}

# ---- A session that kills everything it started.
marker=AIVS_TEST_SESSION=$(uuidgen); secret=$(uuidgen)
mk "$W/s1" env ANTHROPIC_AUTH_TOKEN="$secret" CARGO_REGISTRY_TOKEN="$secret" python3 "$here/tests/agent_session.py" "$marker" /bin/sh -c '"$@"; r=$?; sleep 1; exit $r' sh
p=$(dpid)
echo "session cleanup: $(grep '^killed' "$W/init.log" | tr '\n' ' ')(daemon $p)"
check "the daemon survives the session's cleanup" "[ -n '$p' ] && kill -0 $p && ! grep -qx 'killed $p' $W/init.log"
check "same daemon for the next command" "jj st && [ \"\$(dpid)\" = '$p' ] && [ \"\$(ndaemons)\" = 1 ]"
check "its parent is launchd" "[ \"\$(ps -o ppid= -p $p | tr -d ' ')\" = 1 ]"
check "its environment: HOME and PATH, not the marker or the secret" "envof $p | grep -q ' HOME=$HOME' && envof $p | grep -q ' PATH=$W/bin:' && ! envof $p | grep -q -e '${marker#*=}' -e $secret -e T3CODE -e ANTHROPIC -e CLAUDE_"
if [ -z "${ONLY_SESSION:-}" ]; then
check "it is a job in $DOM, and maint.json names it" "[[ '$J' == $DOM/io.github.dobig.aivs-maint.* ]] && launchctl print '$J' | grep -q 'pid = $p\$'"
check "no secret in the job, no plist left, log clean" "! launchctl print '$J' | grep -q -e $secret -e '${marker#*=}' && [ ! -e '$H/maint.plist' ] && ! grep -rq $secret '$H'"
check "background priority" "[ \"\$(ps -o nice= -p $p | tr -d ' ')\" = 19 ] && [ \"\$(ps -o pri= -p $p | tr -d ' ')\" -le 4 ]"

# ---- Stop, restart, replace: one job at a time, none after the exit.
kill -TERM "$p"
check "SIGTERM: it stops and its job is gone" "died $p && gone '$J' && [ \"\$(st 'd[\"state\"]')\" = stopped ]"
for i in $(seq 8); do jj st >/dev/null 2>&1 & done; wait
check "8 simultaneous starts: one daemon, same label" "alive && [ \"\$(ndaemons)\" = 1 ] && [ \"\$(job)\" = '$J' ]"
p=$(dpid); jj config set --repo aivs.dedup.quiet-period 7
check "a settings change replaces it" "jj st && alive && [ \"\$(dpid)\" != $p ] && [ \"\$(ndaemons)\" = 1 ] && loaded '$J' && ! grep -q 'launchd did not start' '$H/maint.log'"
p=$(dpid); cp "$W/bin/aivs" "$W/bin/new" && mv "$W/bin/new" "$W/bin/aivs"
check "a new binary replaces it" "jj st && alive && [ \"\$(dpid)\" != $p ] && [ \"\$(ndaemons)\" = 1 ] && loaded '$J'"
p=$(dpid); kill -KILL "$p"; died "$p"
check "SIGKILL leaves a dead job; the next command replaces it" "loaded '$J' && jj st && alive && [ \"\$(dpid)\" != $p ] && launchctl print '$J' | grep -q \"pid = \$(dpid)\\\$\" && ! grep -q 'launchd did not start' '$H/maint.log'"
p=$(dpid); launchctl bootout "$J"
check "launchctl bootout stops it cleanly; the next command starts it" "died $p && grep -q 'maintenance daemon stopped: signal' '$H/maint.log' && jj st && alive"
p=$(dpid); jj config set --repo aivs.enabled false
check "aivs.enabled = false: stopped, no job" "jj st && died $p && gone '$J' && jj st && ! alive && ! loaded '$J'"
jj config set --repo aivs.enabled true

# ---- launchd missing, refusing, hanging: the command starts the daemon itself.
printf '#!/bin/sh\nexec sleep 60\n' > "$W/hang"; chmod +x "$W/hang"
for l in "$W/missing" /usr/bin/false "$W/hang"; do
  : > "$H/maint.log"
  check "launchctl = ${l##*/}: spawned instead, logged once, same clean environment" "AIVS_LAUNCHCTL=$l ANTHROPIC_AUTH_TOKEN=$secret jj st && alive && [ -z \"\$(job)\" ] && [ \"\$(grep -c 'launchd did not start the maintenance daemon' '$H/maint.log')\" = 1 ] && ! envof \$(dpid) | grep -q $secret && ! loaded '$J' && sleep 0.2 && [ \"\$(ps -o ppid= -p \$(dpid) | tr -d ' ')\" = 1 ]"
  p=$(dpid); kill -TERM "$p"; died "$p"
done
: > "$H/maint.log"; chmod 000 "$H/workspaces" # stands for macOS refusing launchd's child what the terminal may read
check "the job can't read the workspaces: it exits, spawned instead, no job left" "jj st && [ \"\$(grep -c 'launchd did not start the maintenance daemon (it exited at once)' '$H/maint.log')\" = 1 ] && ! loaded '$J'"
chmod 755 "$H/workspaces"; p=$(dpid); kill -TERM "$p" 2>/dev/null; died "$p"
check "launchd works again: a job again" "jj st && alive && [ \"\$(job)\" = '$J' ]"

# ---- rm -rf of repository and home; a killed daemon whose home is deleted.
p=$(dpid); cd "$W"
check "rm -rf: daemon and job gone, nothing recreated" "rm -rf $W/s1 && died $p && gone '$J' && [ ! -e $W/s1 ]"
mk "$W/s2"; p=$(dpid); J2=$J; kill -KILL "$p"; died "$p"; cd "$W"; rm -rf "$W/s2"
check "killed, then deleted: a dead job stays for now" "loaded '$J2'"

# ---- Odd paths (and this daemon's start removes the dead job above).
mk "$W/a b/é & <日本>'s"; p=$(dpid)
check "a home with spaces, quotes, markup and non-ASCII characters" "alive && [ -n '$J' ] && [ '$J' != '$J2' ] && launchctl print '$J' | grep -q 'pid = $p\$'"
check "the dead job of a deleted home is removed by another home's daemon" "gone '$J2'"
kill -KILL "$p"; died "$p"; cd "$W"; rm -rf "$W/a b"; J3=$J
mk "$W/s4"; check "also with an odd path" "gone '$J3'"
p=$(dpid); kill -TERM "$p"; died "$p"
check "no job of this test is left" "for j in \"\${JOBS[@]}\"; do gone \"\$j\" || exit 1; done"
fi
cd /
[ -n "${p:-}" ] && kill -0 "$p" 2>/dev/null && [ -n "${ONLY_SESSION:-}" ] && { kill -TERM "$(dpid)" 2>/dev/null; died "$(dpid)"; }
H=$W; pkill -f -- "__aivs-maint --home $W/" 2>/dev/null
for j in ${JOBS[@]+"${JOBS[@]}"}; do launchctl bootout "$j" 2>/dev/null; done
echo "reflink-launchd: $pass passed, $fail failed"
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
