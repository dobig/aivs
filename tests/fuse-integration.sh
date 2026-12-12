#!/bin/bash
# FUSE integration tests for phase 1: stable path (incl. concurrency and cwd), Merkle-tree
# persistence, packs, gc, snapshot, import --move, cross-workspace links.
#   tests/fuse-integration.sh [workdir]        (needs /dev/fuse + fusermount3, no root)
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
A=$here/target/release/aivs
W=${1:-$(mktemp -d /tmp/aivs-it.XXXXXX)}
export AIVS_HOME=$W/home
M=$W/mnt
fails=0
ok() { echo "  ok   $*"; }
ko() { echo "  FAIL $*"; fails=$((fails+1)); }
check() { local name=$1; shift; if "$@"; then ok "$name"; else ko "$name"; fi; }
eq() { [ "$1" == "$2" ] || { echo "    expected [$2] got [$1]"; return 1; }; }
mountit() { mkdir -p $M; $A mount $M --gc-interval ${GCI:-0} >> $W/daemon.log 2>&1 & DPID=$!; until mountpoint -q $M; do sleep 0.05; done; }
umountit() { fusermount3 -u $M; while mountpoint -q $M; do sleep 0.05; done; sleep 0.2; }
wjobs() { for j in $(jobs -p); do [ "$j" != "${DPID:-}" ] && wait $j; done; }
trap 'mountpoint -q $M && fusermount3 -u $M' EXIT

(cd $here && cargo build --release -q) || exit 1
rm -rf $W/home $W/src; mkdir -p $W/src/d $W/src/.jj
echo base > $W/src/f; echo dx > $W/src/d/x; echo keep > $W/src/.jj/marker
head -c 200000 /dev/urandom > $W/src/big; ln -s f $W/src/lnk
echo "== import --move"
$A import b $W/src --move >/dev/null
check "native copy removed, .jj kept" eq "$(cd $W/src && find . | sort | tr '\n' ' ')" ". ./.jj ./.jj/marker "
mountit
$A new w1 --mnt $M --base b >/dev/null; $A new w2 --mnt $M --base b >/dev/null
check "base content via ws" eq "$(cat $M/w1/f $M/w1/d/x)" "$(printf 'base\ndx')"
cmp -s $M/w1/big $M/w2/big; check "big loose blob readable" [ $? = 0 ]
echo one > $M/w1/f; echo two > $M/w2/f; echo two-dx > $M/w2/d/x; mkdir $M/w1/only1; echo o1 > $M/w1/only1/y

echo "== stable path basics"
check "w1 sees its f" eq "$($A run w1 --mnt $M -- cat f)" one
check "w2 sees its f" eq "$($A run w2 --mnt $M -- cat f)" two
check "w2 d/x" eq "$($A run w2 --mnt $M -- cat $M/ws/d/x)" two-dx
check "getcwd is the stable path" eq "$($A run w1 --mnt $M -- /bin/pwd)" "$M/ws"
check "symlink" eq "$($A run w1 --mnt $M -- cat lnk)" one
check "unregistered caller gets ENOENT" eq "$(cat $M/ws/f 2>&1 >/dev/null | grep -c 'No such file')" 1
check "env-less descendant via session ppid chain" eq "$($A run w2 --mnt $M -- env -u AIVS_WORKSPACE sh -c 'cat f')" two
check "w2 does not see w1-only dir" eq "$($A run w2 --mnt $M -- sh -c 'test -e only1 && echo yes || echo no')" no
check "w1 sees w1-only dir" eq "$($A run w1 --mnt $M -- cat only1/y)" o1

echo "== concurrent hammer: two workspaces walking the same paths"
cat > $W/hammer.py <<'EOF'
import os, sys, time
m, want_f, want_x, n = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
bad = 0
for i in range(n):
    if open(m + "/ws/f").read().strip() != want_f: bad += 1
    if open(m + "/ws/d/x").read().strip() != want_x: bad += 1
    os.stat(m + "/ws/d")
print(bad)
EOF
$A run w1 --mnt $M -- python3 $W/hammer.py $M one dx 20000 > $W/h1 &
$A run w2 --mnt $M -- python3 $W/hammer.py $M two two-dx 20000 > $W/h2 &
wjobs
check "w1 hammer: 0 wrong reads of 40000" eq "$(cat $W/h1)" 0
check "w2 hammer: 0 wrong reads of 40000" eq "$(cat $W/h2)" 0

echo "== cwd stability while another workspace walks the same directories"
cat > $W/cwd.py <<'EOF'
import os, sys, time
m, sub, want, secs = sys.argv[1], sys.argv[2], sys.argv[3], float(sys.argv[4])
want_cwd = (m + "/ws/" + sub).rstrip("/")
os.chdir(want_cwd)
bad = n = 0
t = time.time()
while time.time() - t < secs:
    n += 1
    try:
        if os.getcwd() != want_cwd: bad += 1
        if os.readlink("/proc/self/cwd") != want_cwd: bad += 1
        if want and open("x").read().strip() != want: bad += 1
    except OSError as e:
        bad += 1
print(bad, n)
EOF
cat > $W/walk.py <<'EOF'
import os, sys, time
m, secs = sys.argv[1], float(sys.argv[2])
t = time.time()
while time.time() - t < secs:
    for p in ("/ws", "/ws/d", "/ws/d/x", "/ws/only1", "/ws/f"):
        try: os.stat(m + p)
        except OSError: pass
    try: os.listdir(m + "/ws/d")
    except OSError: pass
EOF
$A run w1 --mnt $M -- python3 $W/cwd.py $M d dx 3 > $W/c1 &
$A run w1 --mnt $M -- python3 $W/cwd.py $M "" "" 3 > $W/c0 &
$A run w2 --mnt $M -- python3 $W/walk.py $M 3 &
$A run w2 --mnt $M -- python3 $W/walk.py $M 3 &
wjobs
check "cwd=ws/d stays correct ($(cat $W/c1 | cut -d' ' -f2) checks)" eq "$(cut -d' ' -f1 $W/c1)" 0
check "cwd=ws stays correct ($(cat $W/c0 | cut -d' ' -f2) checks)" eq "$(cut -d' ' -f1 $W/c0)" 0

echo "== divergent types: dir in w1, file in w2 at the same path"
$A run w2 --mnt $M -- sh -c 'echo file2 > only1'
check "w2 creates a file where w1 has a dir" eq "$($A run w2 --mnt $M -- cat $M/ws/only1)" file2
check "w2 stat says regular file" eq "$($A run w2 --mnt $M -- stat -c %F $M/ws/only1)" "regular file"
check "w1 still sees its dir" eq "$($A run w1 --mnt $M -- cat $M/ws/only1/y)" o1
cat > $W/walkf.py <<'EOF2'
import os, sys, time
m, secs = sys.argv[1], float(sys.argv[2])
t = time.time()
while time.time() - t < secs:
    open(m + "/ws/only1").read()
EOF2
$A run w1 --mnt $M -- python3 $W/cwd.py $M only1 "" 2 > $W/c2 &
$A run w2 --mnt $M -- python3 $W/walkf.py $M 2 &
wjobs
# Known limitation (documented): when the same path is a directory in one workspace and a file in
# another, the kernel's single dentry flips between them, so a process whose cwd is that directory
# can transiently get ENOENT from getcwd(). Data access stays correct for both. Reported, not failed.
echo "  info w1 cwd inside a type-divergent dir while w2 reads its file there: $(cat $W/c2 | awk '{print $1" of "$2*2" cwd checks failed"}')"
check "w1 relative reads inside its dir still correct" eq "$($A run w1 --mnt $M -- sh -c 'cd only1 && cat y')" o1

echo "== rename and rmdir under the stable path"
$A run w1 --mnt $M -- sh -c 'mkdir -p ra/sub && echo r > ra/sub/z && ls ra >/dev/null && mv ra rb && cat rb/sub/z' > $W/r1
check "renamed dir readable at new name" eq "$(cat $W/r1)" r
check "old name gone" eq "$($A run w1 --mnt $M -- sh -c 'test -e ra && echo yes || echo no')" no
check "rename visible via per-ws path" eq "$(cat $M/w1/rb/sub/z)" r
$A run w1 --mnt $M -- sh -c 'rm -r rb && mkdir rb && echo new > rb/q'
check "recreated dir" eq "$($A run w1 --mnt $M -- cat rb/q)" new
check "w2 never saw rb" eq "$($A run w2 --mnt $M -- sh -c 'ls rb 2>/dev/null | wc -l')" 0

echo "== workspace switch on exec (same pid)"
check "nested aivs run switches workspace" eq "$($A run w1 --mnt $M -- sh -c "cat $M/ws/f; exec $A run w2 --mnt $M -- cat $M/ws/f" | tr '\n' ' ')" "one two "

echo "== hard links: within a workspace and across workspaces"
$A run w1 --mnt $M -- sh -c 'echo hl > h1 && ln h1 h2 && echo more >> h2'
check "hardlink shares writes" eq "$(cat $M/w1/h1 | tr '\n' ' ')" "hl more "
ln $M/w1/f $M/w2/from-w1 2>$W/lnerr; check "cross-workspace link succeeds" [ $? = 0 ]
check "cross link content" eq "$(cat $M/w2/from-w1)" one
check "cross link keeps mtime" eq "$(stat -c %Y $M/w2/from-w1)" "$(stat -c %Y $M/w1/f)"
check "readonly file refuses writes" sh -c "chmod 444 $M/w1/h1; ! (echo x >> $M/w1/h1) 2>/dev/null"

echo "== snapshot workspace -> base, new ws from it"
$A snapshot w1 snap1 --mnt $M >/dev/null
$A new w3 --mnt $M --base snap1 >/dev/null
check "w3 sees w1's edits" eq "$(cat $M/w3/f $M/w3/only1/y | tr '\n' ' ')" "one o1 "

echo "== persistence across remount"
sz1=$($A du --mnt $M | grep -E '^w2 ' )
umountit; mountit
check "w2 content after remount" eq "$(cat $M/w2/f $M/w2/d/x $M/w2/only1 | tr '\n' ' ')" "two two-dx file2 "
check "hardlink restored after remount" eq "$(stat -c %h $M/w1/h1)" 2
check "big file after remount" cmp -s $M/w1/big $M/w3/big

echo "== gc"
for i in $(seq 1 20); do head -c 100000 /dev/urandom > $M/w2/junk$i; head -c 3000 /dev/urandom > $M/w2/small$i; done
python3 -c "import os,sys; os.setxattr(sys.argv[1], 'user.aivs.flush', b'1')" $M; rm -f $M/w2/junk* $M/w2/small*
$A gc --mnt $M --full >/dev/null
$A verify --mnt $M > $W/verify.txt; vr=$?
check "verify passes" [ $vr = 0 ]
check "no garbage after gc" grep -q "unreferenced (garbage) 0 objects" $W/verify.txt
check "no 4 KiB rounding for small objects (packed)" grep -q "packed in" $W/verify.txt

echo "== auto gc"
umountit; GCI=2 mountit
for i in $(seq 1 10); do head -c 100000 /dev/urandom > $M/w2/junk$i; done
python3 -c "import os,sys; os.setxattr(sys.argv[1], 'user.aivs.flush', b'1')" $M; rm -f $M/w2/junk*
sleep 7
$A verify --mnt $M > $W/verify2.txt
check "auto gc reclaimed garbage" grep -q "unreferenced (garbage) 0 objects" $W/verify2.txt
umountit
grep -E "objects:|on disk|INVARIANT|garbage|dangling" $W/verify2.txt
echo "fails: $fails"
[ -z "${KEEP:-}" ] && rm -rf $W
exit $fails
