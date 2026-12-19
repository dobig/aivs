#!/bin/bash
# The jj-dist flow with the reflink backend (`jj aivs init --backend reflink`): APFS on macOS,
# btrfs/XFS/bcachefs on Linux. Runs target/release/aivs as `jj` (nothing is installed).
#   tests/reflink-backend.sh [workdir]     (workdir must be on a reflink-capable filesystem)
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-reflink.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$here/target/release/aivs" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
R=$W/repo; WS=$R.aivs/workspaces
mkdir -p "$R/src" "$R/target" && cd "$R"
git init -q && echo 'fn main() {}' > src/main.rs && echo hello > README && echo /target/ > .gitignore
echo built > target/out.bin
git add -A && git -c user.name=t -c user.email=t@t commit -qm init
jj git init --colocate >/dev/null 2>&1
touch -t 202001010000 target/out.bin

check "init --backend reflink" "jj aivs init --backend reflink"
check "backend recorded" "[ \"\$(jj config get aivs.backend)\" = reflink ]"
check "base is a clone" "[ -f ../repo.aivs/bases/main.tree/target/out.bin ]"
check "workspace add" "jj workspace add a1 && jj workspace add a2"
check "files + build outputs present" "[ -f $WS/a1/README ] && [ -f $WS/a1/target/out.bin ]"
check "mtime preserved" "[ \"\$(stat -f %m $WS/a1/target/out.bin 2>/dev/null || stat -c %Y $WS/a1/target/out.bin)\" = \"\$(stat -f %m target/out.bin 2>/dev/null || stat -c %Y target/out.bin)\" ]"
check "working copy type aivs" "[ \"\$(cat $WS/a1/.jj/working_copy/type)\" = aivs ]"
check "aivs.json backend" "grep -q '\"backend\": \"reflink\"' $WS/a1/.jj/working_copy/aivs.json"
check "jj st clean after add" "(cd $WS/a1 && jj st | grep -q 'no changes')"
check "git status clean after add" "[ -z \"\$(cd $WS/a1 && git status --porcelain)\" ]"
check "git worktree listed" "git worktree list | grep -q $WS/a1"
check "workspace run (cwd)" "[ \"\$(jj workspace run a1 -- pwd -P)\" = $WS/a1 ]"
jj workspace run a1 -- sh -c 'echo x >> README; echo new > src/lib.rs; rm target/out.bin' >/dev/null
check "st sees edits" "(cd $WS/a1 && jj st | grep -q 'M README' && jj st | grep -q 'A src/lib.rs')"
check "ignored delete not tracked" "! (cd $WS/a1 && jj st | grep -q out.bin)"
check "a2 isolated" "[ \"\$(cat $WS/a2/README)\" = hello ] && [ -f $WS/a2/target/out.bin ] && [ ! -e $WS/a2/src/lib.rs ]"
check "base untouched" "[ \"\$(cat ../repo.aivs/bases/main.tree/README)\" = hello ]"
check "commit" "(cd $WS/a1 && jj commit -m work)"
check "git sees the commit" "(cd $WS/a1 && git log --format=%s -1 HEAD | grep -q work)"
check "list --aivs" "jj workspace list --aivs | grep -q 'backend: reflink' && jj workspace list --aivs | grep -q 'a1 .*base main'"
check "snapshot" "jj aivs snapshot a1 built && [ -f ../repo.aivs/bases/built.tree/src/lib.rs ]"
check "add --base built" "jj workspace add a3 --base built && [ -f $WS/a3/src/lib.rs ] && (cd $WS/a3 && jj st | grep -q 'no changes')"
check "add --from" "jj workspace add a4 --from a2 && [ -f $WS/a4/README ]"
check "add --count" "jj workspace add b --count 3 && [ -d $WS/b3 ] && (cd $WS/b2 && jj st | grep -q 'no changes')"
check "verify" "jj aivs verify"
check "gc n/a" "jj aivs gc"
check "mount refused" "! jj aivs mount"
check "forget deletes clone" "jj workspace forget a2 && [ ! -e $WS/a2 ] && ! git worktree list | grep -q $WS/a2"
check "--from base removed with its workspace" "jj workspace forget a4 && [ \"\$(ls ../repo.aivs/bases | grep -c '^a2-.*tree')\" = 0 ]"
echo dirty > "$WS/b1/x"
check "remove snapshots first" "jj workspace remove b1 && [ ! -e $WS/b1 ] && jj log -r 'all()' --no-graph -T 'diff.files().map(|f| f.path()).join(\",\") ++ \"\\n\"' | grep -qx x"
check "base rm refused while used" "! jj aivs base rm built"
check "land" "(cd $WS/a3 && echo l > l.txt && jj commit -m l) && jj land a3 && [ ! -e $WS/a3 ]"
check "verify after" "jj aivs verify"

echo "reflink backend: $pass passed, $fail failed"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
