#!/bin/bash
# Where new workspaces start, what `jj land` refuses, and what `jj aivs overlap` reports, with a
# main checkout that has uncommitted changes (field test: jj didn't apply `.gitattributes eol=crlf`,
# so a fresh clone showed gradlew.bat modified; every workspace forked from that `default@` and
# `jj land` put the diff on main).
#   tests/reflink-fork.sh [workdir]     (reflink filesystem: APFS on macOS)
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-fork.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
BIN=${AIVS_BIN:-$here/target/release/aivs}
[ -n "${AIVS_BIN:-}" ] || (cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$BIN" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[aivs.auto]\ndedup = false\nwarm = false\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
R=$W/repo; H=$R.aivs; WS=$H/workspaces
mkdir -p "$R/src" && cd "$R"
git init -q -b main && printf 'echo hi\r\n' > gradlew.bat && echo one > src/a.txt && echo shared > src/s.txt && echo t > src/t.txt
git add -A && git -c user.name=t -c user.email=t@t commit -qm init
jj git init --colocate >/dev/null 2>&1
jj bookmark track main@git >/dev/null 2>&1 || true
# The main checkout's uncommitted change (as the CRLF checkout artifact was).
printf 'echo hi\n' > gradlew.bat
committed=$(jj log -r @- --no-graph -T commit_id 2>/dev/null)

check "init warns that workspaces start from @-" "jj aivs init 2> $W/init.err && grep -q 'start from its parent' $W/init.err"
check "the base records the fork point" "[ \"\$(cat $H/bases/main.fork)\" = $committed ]"
check "workspace add a1" "jj workspace add a1"
check "a1 starts from the committed parent, not the dirty @" "[ \"\$(cd $WS/a1 && jj log -r @- --no-graph -T commit_id)\" = $committed ]"
check "a1 has the committed file, not the main checkout's change" "cmp -s $WS/a1/gradlew.bat <(git show HEAD:gradlew.bat)"
check "jj st in a1: no changes" "(cd $WS/a1 && jj st | grep -q 'no changes')"
check "git status in a1: clean" "[ -z \"\$(cd $WS/a1 && git status --porcelain)\" ]"
check "--count: same" "jj workspace add b --count 2 && cmp -s $WS/b1/gradlew.bat <(git show HEAD:gradlew.bat) && (cd $WS/b2 && jj st | grep -q 'no changes') && [ -z \"\$(cd $WS/b2 && git status --porcelain)\" ]"
check "the main checkout keeps its change" "grep -qv \$'\\r' gradlew.bat && jj diff --name-only | grep -qx gradlew.bat"
dflt=$(jj log -r @ --no-graph -T commit_id)
check "-r keeps working: a2 on top of the dirty @" "jj workspace add a2 -r $dflt && [ \"\$(cd $WS/a2 && jj log -r @- --no-graph -T commit_id)\" = $dflt ] && ! grep -q \$'\\r' $WS/a2/gradlew.bat"

# ---- land: a1's own work lands; a2 (on top of default@) is refused.
(cd "$WS/a1" && echo two > src/a.txt && jj commit -m a1 >/dev/null 2>&1)
check "land a1" "jj land a1 --json > $W/l1.json && grep -q '\"landed\":true' $W/l1.json"
check "trunk has a1's change and not the main checkout's" "[ \"\$(jj file show -r main src/a.txt)\" = two ] && jj file show -r main gradlew.bat | grep -q \$'\\r'"
(cd "$WS/a2" && echo x > src/x.txt && jj commit -m a2 >/dev/null 2>&1)
before=$(jj log -r main --no-graph -T commit_id)
AIVS_AGENT=1 jj land a2 > $W/l2.json 2> $W/l2.err; rc=$?
check "land a2 refused: exit 1, land_includes_working_copy" "[ $rc = 1 ] && grep -q '\"code\":\"land_includes_working_copy\"' $W/l2.err"
check "the error names default@ and suggests a rebase" "grep -q 'workspace default' $W/l2.err && grep -q 'suggested_command\":\"jj rebase -s ' $W/l2.err"
check "nothing changed: trunk and a2 kept" "[ \"\$(jj log -r main --no-graph -T commit_id)\" = $before ] && [ -d $WS/a2 ]"
sug=$(python3 -c "import json,sys; print(json.loads(open('$W/l2.err').read())['error']['suggested_command'])")
check "the suggested command lands a2 without default@'s change" "(cd $WS/a2 && eval \"\$sug\") && jj file show -r main src/x.txt | grep -qx x && jj file show -r main gradlew.bat | grep -q \$'\\r'"
jj workspace add a3 -r "$dflt" >/dev/null 2>&1
(cd "$WS/a3" && echo y > src/y.txt && jj commit -m a3 >/dev/null 2>&1)
check "--allow-working-copies lands it anyway" "jj land a3 --allow-working-copies && jj file show -r main src/y.txt | grep -qx y"
jj workspace forget b1 b2 >/dev/null 2>&1

# ---- overlap: inherited changes are not overlaps; real ones are; landed work counts.
jj workspace add o1 -r "$(jj log -r @ --no-graph -T commit_id)" >/dev/null 2>&1
jj workspace add o2 -r "$(jj log -r @ --no-graph -T commit_id)" >/dev/null 2>&1
check "o1, o2 both inherit default@'s gradlew.bat: not an overlap" "! jj aivs overlap --ws o1 --json | grep -q gradlew"
(cd "$WS/o1" && echo o1 > src/s.txt && jj st >/dev/null 2>&1); (cd "$WS/o2" && echo o2 > src/s.txt && jj st >/dev/null 2>&1)
check "a file both change is an overlap" "jj aivs overlap --ws o1 --json | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.exit(0 if [o[\"path\"] for o in d[\"overlaps\"]] == [\"src/s.txt\"] else 1)'"
check "reflink wording: no 'daemon not running'" "jj aivs overlap > $W/ov.txt 2>&1; ! grep -q 'daemon not running' $W/ov.txt && grep -q 'reflink backend' $W/ov.txt"
check "json: live_supported false" "jj aivs overlap --json | grep -q '\"live_supported\":false'"
jj workspace add w5 >/dev/null 2>&1; jj workspace add w6 >/dev/null 2>&1
(cd "$WS/w5" && echo w5 > src/t.txt && jj commit -m w5 >/dev/null 2>&1)
(cd "$WS/w6" && echo w6 > src/t.txt && jj commit -m w6 >/dev/null 2>&1)
check "land w5" "jj land w5"
jj aivs overlap --ws w6 --json > $W/ov6.json 2>&1; check "overlap --ws w6 reports the file trunk changed since w6 forked (kind trunk)" "jj aivs overlap --ws w6 --json | python3 -c 'import json,sys; d=json.load(sys.stdin); o=[x for x in d[\"overlaps\"] if x[\"path\"]==\"src/t.txt\"]; sys.exit(0 if o and {\"name\": \"main\", \"kind\": \"trunk\"} in o[0][\"workspaces\"] and d[\"workspace_changes\"][\"trunk_changed\"] == [\"src/t.txt\"] else 1)'"
check "human output too" "jj aivs overlap --ws w6 | grep -q 'src/t.txt.*main (trunk)'"
check "--exit-code: 1" "! jj aivs overlap --ws w6 --exit-code"
check "and land w6 does conflict there" "AIVS_AGENT=1 jj land w6 2>&1 | grep -q 'land_conflict'"

echo "reflink fork: $pass passed, $fail failed"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
