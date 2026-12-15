#!/bin/bash
# End-to-end: N concurrent no-terminal "agents" on one git-colocated repo, each doing
#   jj workspace add -> edit files (some overlapping) -> jj describe -m -> jj aivs overlap -> jj land
# with no human input: stdin is /dev/null, there is no controlling terminal, every jj call has a
# timeout. An agent whose land conflicts rebases, resolves the shared file itself and lands again.
# Then a scale check: `jj aivs overlap` with SCALE (default 1000) workspaces.
#
#   bench/agents-e2e.sh [workdir]        AGENTS=6 SCALE=1000 AIVS_BIN=target/release/aivs
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-e2e.XXXXXX)}
AGENTS=${AGENTS:-6}
SCALE=${SCALE:-1000}
AIVS_BIN=${AIVS_BIN:-$here/target/release/aivs}
T=${CMD_TIMEOUT:-60}

mountpoint -q "$W/repo/.jj/aivs/mnt" 2>/dev/null && fusermount3 -u "$W/repo/.jj/aivs/mnt"
rm -rf "$W"; mkdir -p "$W/bin" "$W/config/jj" "$W/logs"
ln -s "$AIVS_BIN" "$W/bin/jj"
cat > "$W/config/jj/config.toml" <<'EOF'
[user]
name = "Agent"
email = "agent@example.com"
[ui]
color = "never"
EOF
export PATH="$W/bin:$PATH" XDG_CONFIG_HOME="$W/config" JJ_CONFIG="$W/config/jj/config.toml"
unset AIVS_AGENT AIVS_HOME AIVS_MNT AIVS_WORKSPACE AIVS_MODE JJ_EDITOR
R="$W/repo"
fail=0
say() { echo "$@"; }
ok() { say "  ok   $1"; }
bad() { say "  FAIL $1"; fail=$((fail + 1)); }
# Milliseconds on the boot clock (never steps backwards, unlike `date` when NTP adjusts the clock).
ms() { awk '{printf "%d", $1 * 1000}' /proc/uptime; }

# ---------------------------------------------------------------- the project
say "== setup: small JS project, git-colocated, aivs enabled (work dir $W)"
mkdir -p "$R/src" "$R/test"
cd "$R" || exit 1
git init -q -b main
cat > package.json <<'EOF'
{ "name": "demo", "version": "1.0.0", "type": "module", "scripts": { "test": "sh test/run.sh" } }
EOF
cat > src/util.js <<'EOF'
export function clamp(x, lo, hi) {
  return Math.min(hi, Math.max(lo, x));
}

export function sum(xs) {
  return xs.reduce((a, b) => a + b, 0);
}

export function mean(xs) {
  return xs.length ? sum(xs) / xs.length : 0;
}
EOF
printf '// one line per feature, sorted\n' > src/registry.js
cat > test/run.sh <<'EOF'
#!/bin/sh
# The registry must list exactly the feature files, sorted, and nothing may contain conflict markers.
set -e
want=$(ls src | grep '^feature_' | sort | sed "s/.*/export * from '.\/&';/")
have=$(grep '^export' src/registry.js || true)
[ "$want" = "$have" ] || { echo "registry mismatch"; exit 1; }
! grep -rl '^<<<<<<<\|^>>>>>>>\|^%%%%%%%' src >/dev/null
EOF
printf 'node_modules/\ndist/\n' > .gitignore
mkdir -p node_modules/leftpad && echo "module.exports = 1" > node_modules/leftpad/index.js
git add -A && git -c user.name=Agent -c user.email=agent@example.com commit -qm "initial project"
jj git init --colocate >/dev/null 2>&1 </dev/null || { echo "jj git init failed"; exit 1; }
jj aivs init </dev/null >"$W/logs/init.log" 2>&1 || { cat "$W/logs/init.log"; exit 1; }
trunk0=$(jj log --no-graph -r main -T commit_id </dev/null)

# ---------------------------------------------------------------- one agent
cat > "$W/agent.sh" <<'AGENT'
#!/bin/bash
# agent.sh <i>: one agent's whole session; prints "name overlaps=.. land_tries=.. <cmd>=<ms> ..." on success.
set -uo pipefail
i=$1; n=agent-$i; T=$CMD_T
ms() { awk '{printf "%d", $1 * 1000}' /proc/uptime; }
J() { # run jj with a timeout; record its time; exit 124 = hang
  local t0 t1 rc; t0=$(ms)
  timeout "$T" jj "$@" </dev/null; rc=$?
  local k=$1; [ "$k" = aivs ] && k="aivs-$2"
  t1=$(ms); echo "$k=$((t1 - t0))" >> "$WORK/logs/$n.times"   # a file: calls in $(...) count too
  [ $rc -eq 124 ] && { echo "HANG: jj $*" >&2; exit 124; }
  return $rc
}
J workspace add "$n" -r main -R "$REPO" >/dev/null 2>&1 || { echo "workspace add failed" >&2; exit 2; }
cd "$REPO/.jj/aivs/mnt/$n" || exit 2
# Work: a feature file of its own, the shared registry (every agent: conflicts on land), and for
# agents 0 and 1 also util.js (different lines: an overlap that merges cleanly).
printf 'export function feature%s() {\n  return %s;\n}\n' "$i" "$i" > "src/feature_$i.js"
echo "export * from './feature_$i.js';" >> src/registry.js
case $i in
  0) sed -i 's/return Math.min(hi, Math.max(lo, x));/return x < lo ? lo : x > hi ? hi : x;/' src/util.js ;;
  1) sed -i 's/return xs.length ? sum(xs) \/ xs.length : 0;/return xs.length === 0 ? 0 : sum(xs) \/ xs.length;/' src/util.js ;;
esac
mkdir -p dist && echo "build $i" > dist/out.js        # ignored build output
J describe -m "agent $i: add feature $i" >/dev/null 2>&1 || { echo "describe failed" >&2; exit 2; }
ov=$(J aivs overlap --ws "$n" --json 2>/dev/null) || { echo "overlap failed" >&2; exit 2; }
count=$(printf '%s' "$ov" | python3 -c 'import json,sys; print(json.load(sys.stdin)["count"])')
tries=0
while :; do
  tries=$((tries + 1))
  out=$(J land --json 2>"$WORK/logs/$n.land.err"); rc=$?
  [ $rc -eq 0 ] && break
  [ $rc -eq 124 ] && exit 124
  code=$(python3 -c 'import json,sys; print(json.loads(open(sys.argv[1]).read().strip().splitlines()[-1])["error"]["code"])' "$WORK/logs/$n.land.err" 2>/dev/null)
  [ "$code" = land_conflict ] && [ $tries -lt 15 ] || { echo "land failed rc=$rc code=$code" >&2; cat "$WORK/logs/$n.land.err" >&2; exit 3; }
  # Resolve like an agent would: rebase on the new main, regenerate the registry, land again.
  J rebase -b @ -d main >/dev/null 2>&1 || { echo "rebase failed" >&2; exit 3; }
  { printf '// one line per feature, sorted\n'; ls src | grep '^feature_' | sort | sed "s/.*/export * from '.\/&';/"; } > src/registry.js
  J st >/dev/null 2>&1
done
echo "$n overlaps=$count land_tries=$tries $(tr '\n' ' ' < "$WORK/logs/$n.times")"
AGENT
chmod +x "$W/agent.sh"

# ---------------------------------------------------------------- run the agents
say "== $AGENTS agents at once (no terminal, stdin closed, ${T}s timeout per jj call)"
t0=$(ms)
pids=()
for i in $(seq 0 $((AGENTS - 1))); do
  REPO=$R WORK=$W CMD_T=$T setsid timeout 600 "$W/agent.sh" "$i" </dev/null >"$W/logs/agent-$i.out" 2>"$W/logs/agent-$i.err" &
  pids+=($!)
done
rcs=()
for p in "${pids[@]}"; do wait "$p"; rcs+=($?); done
wall=$(( $(ms) - t0 ))
hangs=0; failed=0
for i in $(seq 0 $((AGENTS - 1))); do
  case ${rcs[$i]} in 0) ;; 124) hangs=$((hangs + 1)) ;; *) failed=$((failed + 1)) ;; esac
  say "    agent-$i rc=${rcs[$i]} $(cat "$W/logs/agent-$i.out") $(tr '\n' ' ' < "$W/logs/agent-$i.err" | cut -c1-300)"
done
[ $hangs -eq 0 ] && ok "no agent hung (no timeout hit)" || bad "$hangs agent(s) hung"
[ $failed -eq 0 ] && ok "every agent finished on its own (zero human input)" || bad "$failed agent(s) failed"
say "    wall clock for all $AGENTS agents: ${wall} ms"

# ---------------------------------------------------------------- final state
say "== final trunk"
cd "$R"
files=$(jj file list -r main </dev/null)
miss=0; for i in $(seq 0 $((AGENTS - 1))); do grep -qx "src/feature_$i.js" <<<"$files" || miss=$((miss + 1)); done
[ $miss -eq 0 ] && ok "main has all $AGENTS feature files" || bad "main misses $miss feature file(s)"
reg=$(jj file show -r main src/registry.js </dev/null)
[ "$(grep -c '^export' <<<"$reg")" -eq "$AGENTS" ] && ok "registry lists all $AGENTS features exactly once" || bad "registry: $reg"
u=$(jj file show -r main src/util.js </dev/null)
grep -q 'x < lo ? lo' <<<"$u" && grep -q 'xs.length === 0' <<<"$u" && ok "both util.js edits (agents 0 and 1) merged" || bad "util.js: $u"
n=$(jj log --no-graph -r "$trunk0..main" -T 'commit_id ++ "\n"' </dev/null | grep -c .)
[ "$n" -eq "$AGENTS" ] && ok "linear history: $AGENTS commits on top of the initial main" || bad "$n commits between initial main and main"
[ -z "$(jj log --no-graph -r '::main & (conflicts() | divergent())' -T 'commit_id' </dev/null)" ] && ok "no conflicted or divergent commits in main" || bad "conflicted/divergent commits in main"
rm -rf "$W/check" && git worktree add -q --detach "$W/check" main >/dev/null 2>&1 && (cd "$W/check" && sh test/run.sh) && ok "project test passes on main (test/run.sh)" || bad "project test fails on main"
git worktree remove --force "$W/check" >/dev/null 2>&1
[ "$(git rev-parse main)" = "$(jj log --no-graph -r main -T commit_id </dev/null)" ] && ok "git branch main == jj main" || bad "git main differs"
[ -z "$(git status --porcelain)" ] && ok "git status clean in the main checkout" || bad "git status: $(git status --porcelain)"
left=$(jj workspace list -T 'name ++ "\n"' </dev/null | grep -c '^agent-')
[ "$left" -eq 0 ] && ok "all agent workspaces removed" || bad "$left agent workspaces left"
nd=$(pgrep -fc "__aivs-daemon $R/.jj/aivs ")
nm=$(awk -v m="$R/.jj/aivs/mnt" '$2 == m' /proc/mounts | wc -l)
[ "$nd" -eq 1 ] && [ "$nm" -eq 1 ] && ok "one aivs daemon, one mount (agents started it concurrently)" || bad "$nd daemons, $nm mounts"
[ "$(git worktree list | wc -l)" -eq 1 ] && ok "git worktree list: only the main checkout" || bad "$(git worktree list)"

# timings per command
python3 - "$W"/logs/agent-*.times <<'EOF'
import sys, collections, statistics
t = collections.defaultdict(list)
for f in sys.argv[1:]:
    for w in open(f).read().split():
        if "=" in w and w.split("=")[1].isdigit():
            k, v = w.split("="); t[k].append(int(v))
for k, v in t.items():
    print(f"    jj {k:10s} n={len(v):3d}  median {statistics.median(v):6.0f} ms  max {max(v):6d} ms")
EOF

# ---------------------------------------------------------------- overlap at scale
if [ "$SCALE" -gt 0 ]; then
  say "== overlap with $SCALE workspaces"
  t1=$(ms)
  jj workspace add s --count "$SCALE" </dev/null >"$W/logs/scale-add.log" 2>&1 || { bad "workspace add --count $SCALE: $(tail -3 "$W/logs/scale-add.log")"; }
  say "    jj workspace add s --count $SCALE (on the aivs base): $(( $(ms) - t1 )) ms"
  M="$R/.jj/aivs/mnt"
  for k in 1 2 3; do echo "edit $k" >> "$M/s$k/src/util.js"; done   # live (unsnapshotted) edits
  echo "edit" >> "$M/s4/package.json"
  (cd "$M/s5" && echo "x" > src/new5.js && jj describe -m "s5 work" </dev/null >/dev/null 2>&1)
  (cd "$M/s6" && echo "y" > src/new5.js && jj describe -m "s6 work" </dev/null >/dev/null 2>&1)
  for run in cold warm; do
    t1=$(ms); out=$(jj aivs overlap --json </dev/null); el=$(( $(ms) - t1 ))
    summary=$(printf '%s' "$out" | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["workspaces_scanned"], d["count"], {o["path"]: sorted(w["name"] for w in o["workspaces"]) for o in d["overlaps"]}, d["stats"])')
    say "    jj aivs overlap ($run): $el ms; scanned / overlaps / found / stats: $summary"
  done
  grep -q "'src/util.js': \['s1', 's2', 's3'\]" <<<"$summary" && grep -q "'src/new5.js': \['s5', 's6'\]" <<<"$summary" \
    && ok "overlap at $SCALE workspaces finds util.js (s1,s2,s3 live) and new5.js (s5,s6 committed)" || bad "overlap result: $summary"
  t1=$(ms); out=$(cd "$M/s2" && AIVS_OVERLAP_WARNING=1 jj st </dev/null 2>&1); el=$(( $(ms) - t1 ))
  grep -q "also being changed in" <<<"$out" && ok "jj st warning in s2 with $SCALE workspaces (${el} ms)" || bad "no warning: $out"
  t1=$(ms); (cd "$M/s2" && jj st </dev/null >/dev/null 2>&1); say "    jj st without the warning: $(( $(ms) - t1 )) ms"
fi

mountpoint -q "$R/.jj/aivs/mnt" && fusermount3 -u "$R/.jj/aivs/mnt"
say ""
[ $fail -eq 0 ] && say "PASS (work dir $W)" || say "$fail check(s) FAILED (work dir $W)"
[ $fail -eq 0 ] && [ -z "${KEEP:-}" ] && rm -rf "$W"
exit $((fail > 0))
