#!/bin/bash
# `jj aivs dedup` on the reflink backend (APFS, macOS): identical files written separately in two
# workspaces end up sharing blocks. Runs target/release/aivs as `jj` (nothing is installed).
#   tests/reflink-dedup.sh [workdir]     (workdir must be on APFS; needs ~1 GB free)
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-dedup.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$here/target/release/aivs" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
# The maintenance daemon is off here: this suite checks `jj aivs dedup` itself (tests/reflink-auto.sh covers the daemon).
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[snapshot]\nmax-new-file-size = "1GiB"\n[aivs.auto]\ndedup = false\nwarm = false\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
jq_() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }
freekb() { sync; sleep 1; df -k "$W" | awk 'NR==2 {print $4}'; }
meta() { stat -f '%p %m %z %u %g' "$1"; }
R=$W/repo; H=$R/.jj/aivs; WS=$H/workspaces
mkdir -p "$R/src" "$R/target" && cd "$R"
git init -q && echo 'fn main() {}' > src/main.rs && echo /target/ > .gitignore
git add -A && git -c user.name=t -c user.email=t@t commit -qm init
jj git init --colocate >/dev/null 2>&1
check "init --backend reflink" "jj aivs init --backend reflink"
check "workspace add a1 a2" "jj workspace add a1 && jj workspace add a2"

# Two agents produce the same 192 MiB build artifact and the same 64 MiB tracked edit.
head -c $((192<<20)) /dev/urandom > "$W/artifact"
head -c $((64<<20)) /dev/urandom > "$W/edit"
for w in a1 a2; do
  mkdir -p "$WS/$w/target/release/deps"
  cp "$W/artifact" "$WS/$w/target/release/deps/libbig.rlib"
  touch -t 202001020304.05 "$WS/$w/target/release/deps/libbig.rlib"   # cargo compares mtimes
  cp "$W/edit" "$WS/$w/data.bin"
done
chmod 751 "$WS/a2/target/release/deps/libbig.rlib"
xattr -w user.aivs.test kept "$WS/a2/data.bin"
head -c 3000 /dev/urandom > "$W/small"   # below the 4 KiB default minimum; cp "$W/small" "$WS/a1/small.bin"; cp "$W/small" "$WS/a2/small.bin"
mkdir -p "$WS/a1/.jj/x" "$WS/a2/.jj/x"; cp "$W/edit" "$WS/a1/.jj/x/m"; cp "$W/edit" "$WS/a2/.jj/x/m"
st1=$(cd "$WS/a1" && jj st); st2=$(cd "$WS/a2" && jj st)
gs2=$(cd "$WS/a2" && git status --porcelain)
m_art=$(meta "$WS/a2/target/release/deps/libbig.rlib"); m_edit=$(meta "$WS/a2/data.bin")
ino_art=$(stat -f %i "$WS/a2/target/release/deps/libbig.rlib")
sum_art=$(shasum -a 256 < "$W/artifact")

# Quiet period (default 30 s): just written, nothing is touched.
out=$(jj aivs dedup --json)
check "quiet period: nothing replaced" "[ \"\$(echo '$out' | jq_ 'd[\"replaced\"]')\" = 0 ]"
check "quiet period: skipped" "[ \"\$(echo '$out' | jq_ 'd[\"skipped\"].get(\"quiet_period\", 0)')\" -ge 4 ]"

# Dry run: reports, changes nothing.
out=$(jj aivs dedup --dry-run --quiet-period 0 --json)
check "dry run: 2 duplicates" "[ \"\$(echo '$out' | jq_ 'd[\"duplicates\"]')\" = 2 ]"
check "dry run: reclaimable bytes" "[ \"\$(echo '$out' | jq_ 'd[\"bytes_reclaimed\"]')\" = $(((192+64)<<20)) ]"
check "dry run: nothing replaced" "[ \"\$(echo '$out' | jq_ 'd[\"replaced\"]')\" = 0 ] && [ \$(stat -f %i $WS/a2/target/release/deps/libbig.rlib) = $ino_art ]"
check "small and .jj files not candidates" "echo '$out' | jq_ 'all(\"small.bin\" not in str(g) and \"/.jj/x\" not in str(g) for g in d[\"groups\"])' | grep -qx True"

free0=$(freekb)
t0=$(python3 -c 'import time; print(time.time())')
check "dedup" "jj aivs dedup --quiet-period 0 > $W/dedup.out"
t1=$(python3 -c 'import time; print(time.time())')
# The replaced copies wait in the quarantine for the grace period (10 min): end it now.
check "replaced copies in quarantine, then deleted by a sweep with grace 0" "[ \$(ls $H/.aivs-dedup-quarantine | grep -cv journal) = 2 ] && jj aivs dedup --quiet-period 0 --grace 0 >/dev/null && [ \$(ls $H/.aivs-dedup-quarantine | grep -cv journal) = 0 ]"
free1=$(freekb)
cat "$W/dedup.out"
reclaimed=$(( (free1 - free0) / 1024 ))
echo "df: reclaimed $reclaimed MiB (expected ~256), dedup took $(python3 -c "print(round($t1-$t0,2))") s"
check "replaced 2 files" "grep -q 'Replaced 2 files' $W/dedup.out"
check "df shows >= 200 MiB reclaimed" "[ $reclaimed -ge 200 ]"
check "artifact replaced (new inode)" "[ \$(stat -f %i $WS/a2/target/release/deps/libbig.rlib) != $ino_art ]"
check "artifact content unchanged" "[ \"\$(shasum -a 256 < $WS/a2/target/release/deps/libbig.rlib)\" = \"$sum_art\" ]"
check "artifact mode/mtime/size/owner unchanged" "[ \"\$(meta $WS/a2/target/release/deps/libbig.rlib)\" = \"$m_art\" ]"
check "cargo-style mtime kept" "[ \$(stat -f %m $WS/a2/target/release/deps/libbig.rlib) = \$(date -j -f %Y%m%d%H%M.%S 202001020304.05 +%s) ]"
check "edit metadata unchanged" "[ \"\$(meta $WS/a2/data.bin)\" = \"$m_edit\" ] && cmp -s $W/edit $WS/a2/data.bin"
check "xattr kept" "[ \"\$(xattr -p user.aivs.test $WS/a2/data.bin)\" = kept ]"
check "jj st unchanged (a1)" "[ \"\$(cd $WS/a1 && jj st)\" = \"$st1\" ]"
check "jj st unchanged (a2)" "[ \"\$(cd $WS/a2 && jj st)\" = \"$st2\" ]"
check "git status unchanged" "[ \"\$(cd $WS/a2 && git status --porcelain)\" = \"$gs2\" ]"
check ".jj files untouched" "[ \$(stat -f %i $WS/a1/.jj/x/m) != \$(stat -f %i $WS/a2/.jj/x/m) ] && [ -z \"\$(grep '/.jj/x' $W/dedup.out)\" ]"
check "no temp files left" "[ -z \"\$(find $WS -name '.aivs-dedup.*')\" ]"

out=$(jj aivs dedup --quiet-period 0 --json)
check "re-run is a no-op" "[ \"\$(echo '$out' | jq_ '(d[\"duplicates\"], d[\"replaced\"], d[\"hashed_files\"])')\" = '(0, 0, 0)' ]"
check "re-run sees shared files" "[ \"\$(echo '$out' | jq_ 'd[\"already_shared\"]')\" -ge 2 ]"

# Copy-on-write: writing one copy leaves the other alone.
printf 'x' | dd of="$WS/a1/data.bin" bs=1 seek=1000 conv=notrunc 2>/dev/null
check "CoW after dedup" "cmp -s $W/edit $WS/a2/data.bin && ! cmp -s $W/edit $WS/a1/data.bin"

# Hard links are never replaced (a hard-linked file is kept and becomes the source); files open
# in some process are never replaced.
head -c $((32<<20)) /dev/urandom > "$W/hl"
cp "$W/hl" "$WS/a1/hl.bin"; ln "$WS/a1/hl.bin" "$WS/a1/hl2.bin"
cp "$W/hl" "$WS/a2/hl3.bin"; cp -c "$WS/a2/hl3.bin" "$WS/a2/hl4.bin"
ino_hl=$(stat -f %i "$WS/a1/hl.bin")
head -c $((32<<20)) /dev/urandom > "$W/op"
for f in a1/op1.bin a2/op2.bin a2/op3.bin; do cp "$W/op" "$WS/$f"; done
ino_op2=$(stat -f %i "$WS/a2/op2.bin")
(exec 3<"$WS/a1/op1.bin" 4<"$WS/a2/op2.bin"; exec sleep 20) & holder=$!
sleep 0.5
out=$(jj aivs dedup --quiet-period 0 --json)
kill $holder 2>/dev/null; wait $holder 2>/dev/null
check "hard link intact" "[ \$(stat -f %l $WS/a1/hl.bin) = 2 ] && [ \$(stat -f %i $WS/a1/hl.bin) = $ino_hl ]"
check "hard-linked file is the source" "echo '$out' | jq_ '[g[\"source\"] for g in d[\"groups\"]]' | grep -q a1/hl.bin"
check "open file skipped" "[ \"\$(echo '$out' | jq_ 'd[\"skipped\"].get(\"open\", 0)')\" = 1 ] && [ \$(stat -f %i $WS/a2/op2.bin) = $ino_op2 ]"
check "idle copy of the open file replaced" "echo '$out' | jq_ 'd[\"groups\"]' | grep -q a2/op3.bin"
rm -f "$WS"/a*/hl*.bin "$WS"/a*/op*.bin

# Busy workspace: a process with its cwd in a2 -> a2's files are only used as sources.
rm -f "$WS"/a*/hl*.bin "$WS/a2/open.bin"
cp "$W/edit" "$WS/a1/busy.bin"; cp "$W/edit" "$WS/a2/busy.bin"
(cd "$WS/a2" && exec sleep 20) & holder=$!
sleep 0.5
out=$(jj aivs dedup --quiet-period 0 --json)
check "busy workspace reported" "echo '$out' | jq_ 'd[\"busy_workspaces\"]' | grep -q a2"
check "busy workspace: replaced the idle copy" "[ \"\$(echo '$out' | jq_ 'd[\"replaced\"]')\" = 1 ] && echo '$out' | jq_ 'd[\"groups\"][0][\"replace\"]' | grep -q a1/busy.bin"
kill $holder 2>/dev/null; wait $holder 2>/dev/null
check "not busy any more: the rest" "jj aivs dedup --quiet-period 0 | grep -q 'Replaced 1 files'"

# gc runs dedup on reflink repos (and --no-dedup skips it).
cp "$W/edit" "$WS/a1/gc.bin"; cp "$W/edit" "$WS/a2/gc.bin"
check "gc --no-dedup skips" "! jj aivs gc --no-dedup | grep -q Replaced"
check "gc dedups" "jj --config aivs.dedup.quiet-period=0 aivs gc | grep -q 'Replaced [1-9]' && [ \"\$(jj aivs dedup --dry-run --quiet-period 0 --json | jq_ 'd[\"duplicates\"]')\" = 0 ]"
check "min-size option" "jj aivs dedup --min-size 1G --quiet-period 0 --json | jq_ 'd[\"candidates\"]' | grep -qx 0"

# --watch: FSEvents, per-path debounce, then dedup.
# Deterministic under load: wait for the watcher's own messages (its stream runs once it prints
# `watching`; it prints `idle` once nothing is left to do), not for fixed times.
waitfor() { local i; for i in $(seq 1 $(( $2 * 5 ))); do grep -q "$1" "$W/watch.out" && return 0; sleep 0.2; done; return 1; }
jj aivs dedup --watch --quiet-period 2 > "$W/watch.out" 2>&1 & watcher=$!
check "watch started" "waitfor watching 120"
cp "$W/edit" "$WS/a1/w.bin"; cp "$W/edit" "$WS/a2/w.bin"
waitfor 'replaced [1-9]' 180
check "watch idle afterwards" "waitfor 'idle (replaced [1-9]' 180"
# A whole new root renamed into place (as a warm build or a new workspace appears): its events name
# only the directory, yet its duplicates must be found too.
mkdir -p "$W/newroot/sub"; cp "$W/edit" "$W/newroot/sub/n.bin"; mv "$W/newroot" "$WS/a9"
shared() { python3 -I "$here/tests/shared_blocks.py" "$WS/a9" "$WS/a1" | tail -1 | grep -q 'not sharing: 0 '; }
check "watch: a new root's duplicates are shared" "for i in \$(seq 300); do shared && exit 0; sleep 0.2; done; exit 1"
kill -INT $watcher; wait $watcher
cat "$W/watch.out"
check "watch replaced the new duplicate" "grep -q 'replaced [1-9]' $W/watch.out"
check "watch stopped cleanly" "grep -q stopped $W/watch.out"
out=$(jj aivs dedup --quiet-period 0 --json)
check "after watch: nothing left" "[ \"\$(echo '$out' | jq_ 'd[\"duplicates\"]')\" = 0 ]"
check "verify" "jj aivs verify"

echo "reflink dedup: $pass passed, $fail failed"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
