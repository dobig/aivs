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
git init -q && echo 'fn main() {}' > src/main.rs && echo hello > README && printf '/target/\n/node_modules/\n' > .gitignore
echo built > target/out.bin
# A pnpm `file:` package: its source hard-linked into node_modules/.pnpm (ignored).
mkdir -p modules/m node_modules/.pnpm/m/node_modules/m && echo 'export const v = 1' > modules/m/index.js
ln modules/m/index.js node_modules/.pnpm/m/node_modules/m/index.js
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
check "in-tree hard links stay one file in a workspace (pnpm file: packages)" "[ \"\$(stat -f %i $WS/a1/modules/m/index.js)\" = \"\$(stat -f %i $WS/a1/node_modules/.pnpm/m/node_modules/m/index.js)\" ] && [ \"\$(stat -f %i $WS/a1/modules/m/index.js)\" != \"\$(stat -f %i modules/m/index.js)\" ]"
check "editing the module source updates the injected copy, only in that workspace" "echo 'export const v = 2' >> $WS/a1/modules/m/index.js && grep -q 'v = 2' $WS/a1/node_modules/.pnpm/m/node_modules/m/index.js && ! grep -q 'v = 2' modules/m/index.js && ! grep -q 'v = 2' $WS/a2/node_modules/.pnpm/m/node_modules/m/index.js && git -C $WS/a1 checkout -q modules/m/index.js"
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
# A large untracked file in the checkout: jj leaves it out of the snapshot and warns, but not on
# `workspace add`, where it reads as a problem of the new workspace. The snapshot is unchanged.
head -c 3000000 /dev/zero > big.bin; echo n > small.txt
check "add doesn't warn about the checkout's large files" "jj workspace add big1 > $W/big.out 2>&1 && grep -q 'Created aivs workspace' $W/big.out && ! grep -Eq 'Refused|big.bin|max-new-file-size' $W/big.out"
check "nor does add --count" "jj workspace add big --count 2 --start 2 > $W/big.out 2>&1 && grep -q big3 $W/big.out && ! grep -Eq 'Refused|big.bin|max-new-file-size' $W/big.out"
check "add still snapshots the checkout, without the large file" "jj --ignore-working-copy file list | grep -qx small.txt && ! jj --ignore-working-copy file list | grep -q big.bin"
check "jj st in the checkout still warns" "jj st 2>&1 | grep -q 'Refused to snapshot' && jj st 2>&1 | grep -q max-new-file-size"
jj workspace forget big1 big2 big3 >/dev/null 2>&1; rm big.bin small.txt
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

# ---- Default layout: the home next to the repository, no `.jj`/`.git` in any workspace path
# (Tailwind v4's scanner stops honouring .gitignore below one: 2M files scanned instead of 2k).
check "home is <repo>.aivs, recorded as aivs.home-layout = sibling" "[ -d $W/repo.aivs/bases ] && [ -f $W/repo.aivs/.aivs-home ] && [ \"\$(jj config get aivs.home-layout)\" = sibling ] && [ ! -e .jj/aivs ]"
check "no workspace path has a .jj or .git component" "jj workspace add p1 >/dev/null 2>&1 && p=\$(jj workspace root --name p1) && [ \"\$p\" = $WS/p1 ] && ! echo \"\$p\" | tr / '\\n' | grep -qx -e .jj -e .git"
check "the cargo config is above the workspaces only, not in the repository's parent" "[ -f $WS/.cargo/config.toml ] && [ ! -e $W/.cargo ] && [ ! -e $R/.cargo ]"
check "jj aivs status names the home" "jj aivs status | grep -q $W/repo.aivs"
# A repository set up before (home in .jj/aivs, no aivs.home-layout) keeps it.
L=$W/legacy; mkdir -p "$L" && (cd "$L" && git init -q && echo a > a && git add a && git -c user.name=t -c user.email=t@t commit -qm a && jj git init --colocate >/dev/null 2>&1 && mkdir -p .jj/aivs)
check "an existing .jj/aivs home is kept (no silent move)" "(cd $L && jj aivs init --backend reflink >/dev/null 2>&1 && [ -d .jj/aivs/bases/main.tree ] && [ ! -e $W/legacy.aivs ] && jj workspace add l1 >/dev/null 2>&1 && [ -d .jj/aivs/workspaces/l1 ])"
# The sibling can't be created: a clear error that names --home.
U=$W/ro/repo; mkdir -p "$U" && (cd "$U" && git init -q && echo a > a && git add a && git -c user.name=t -c user.email=t@t commit -qm a && jj git init --colocate >/dev/null 2>&1); chmod 555 "$W/ro"
check "unwritable parent: init fails and suggests --home" "(cd $U && ! jj aivs init --backend reflink 2> $W/ro.err) && grep -q 'Cannot create the aivs home' $W/ro.err && grep -q -- '--home' $W/ro.err"
check "--home elsewhere on the volume works" "(cd $U && jj aivs init --backend reflink --home $W/ro-home >/dev/null 2>&1 && jj workspace add r1 >/dev/null 2>&1 && [ -d $W/ro-home/workspaces/r1 ])"
chmod 755 "$W/ro"
# Optional: Tailwind's oxide scanner on a workspace (AIVS_TEST_OXIDE=<dir of an installed
# @tailwindcss/oxide package>; nothing is installed): it must honour .gitignore there.
if [ -n "${AIVS_TEST_OXIDE:-}" ] && command -v node >/dev/null; then
  mkdir -p "$WS/p1/ignored" && for i in $(seq 200); do echo "<div class=\"p-$i\">" > "$WS/p1/ignored/f$i.html"; done; echo /ignored/ >> "$WS/p1/.gitignore"
  cat > "$W/scan.mjs" <<'EOF'
import { createRequire } from 'node:module';
const req = createRequire(process.argv[2] + '/package.json');
const { Scanner } = req(process.argv[2]);
const s = new Scanner({ sources: [{ base: process.argv[3], pattern: '**/*', negated: false }] });
s.scan(); console.log(s.files.length);
EOF
  check "oxide scanner honours .gitignore in a workspace" "[ \"\$(node $W/scan.mjs $AIVS_TEST_OXIDE $WS/p1)\" -lt 50 ]"
fi

echo "reflink backend: $pass passed, $fail failed"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
