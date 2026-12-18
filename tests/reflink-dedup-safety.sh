#!/bin/bash
# Dedup safety (macOS, APFS): a replaced file is never lost, whatever a process does in the window of
# a replacement (docs/jj-dist.md §12, "Safety"). Safeguard 1 (post-swap holder and content check) and
# safeguard 2 (quarantine with grace period, journal) are driven into every window with the test
# hooks of `AIVS_DEDUP_TEST_HOOK` (src/dedup.rs `hook`), then a randomized stress oracle runs writers
# against the maintenance daemon. Runs target/release/aivs as `jj` (nothing installed, no sudo).
#   tests/reflink-dedup-safety.sh [workdir]
#   STRESS_SECS=150 STRESS_SEEDS="1 2" STRESS_WORKERS=8   the stress oracle (default ~5 min in all)
#   STRESS=1                                              longer: 600 s per seed, seeds 1-4
#   ONLY="1 2 17"                                         run only these numbered sections
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-safety.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$here/target/release/aivs" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0
unset AIVS_DEDUP_TEST_HOOK
# The daemon is off except in the sections that test it; one-shot passes are deterministic.
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[snapshot]\nmax-new-file-size = "1GiB"\n[aivs.auto]\ndedup = false\nwarm = false\n' > "$JJ_CONFIG"
if [ "${STRESS:-}" = 1 ]; then STRESS_SECS=${STRESS_SECS:-600}; STRESS_SEEDS=${STRESS_SEEDS:-1 2 3 4}; fi
STRESS_SECS=${STRESS_SECS:-150}; STRESS_SEEDS=${STRESS_SEEDS:-1 2}; STRESS_WORKERS=${STRESS_WORKERS:-8}
pass=0; fail=0; skipped=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
skip() { skipped=$((skipped+1)); echo "SKIP: $1"; }
section() { SEC=$1; echo "== $1. $2"; }
want() { [ -z "${ONLY:-}" ] || [[ " $ONLY " == *" $1 "* ]]; }
PY="python3 -I $here/tests/dedup_safety.py"
waitf() { local i; for i in $(seq 1 $(( $2 * 50 ))); do [ -e "$1" ] && return 0; sleep 0.02; done; return 1; }
R=$W/repo; H=$R/.jj/aivs; WS=$H/workspaces; Q=$H/.aivs-dedup-quarantine; HK=$W/hook
mkdir -p "$R" && cd "$R"
git init -q && echo 'fn main() {}' > main.rs && git add -A && git -c user.name=t -c user.email=t@t commit -qm init
jj git init --colocate >/dev/null 2>&1
jj aivs init --backend reflink >/dev/null 2>&1 || { echo "jj aivs init failed"; exit 1; }
for w in a1 a2 a3; do jj workspace add $w >/dev/null 2>&1; done
ino() { stat -f %i "$1"; }
jd() { jj aivs dedup --quiet-period 0 "$@"; }
qfiles() { ls "$Q" 2>/dev/null | grep -cv '^journal'; }
# (Twice: a pass may replace something new, whose old file the second one deletes.)
qclean() { jd --grace 0 --json > /dev/null 2>&1; jd --grace 0 --json > /dev/null 2>&1; [ "$(qfiles)" = 0 ]; }
out() { python3 -c "import json; d=json.load(open('$W/out.json')); print($1)"; }
# A pair of identical files a1/<name>, a2/<name> (a1 is the source, a2 the one replaced).
pair() { head -c "${2:-65536}" /dev/urandom > "$W/orig"; mkdir -p "$(dirname "$WS/a1/$1")" "$(dirname "$WS/a2/$1")"; cp "$W/orig" "$WS/a1/$1"; cp "$W/orig" "$WS/a2/$1"; D=$WS/a2/$1; DINO=$(ino "$D"); }
unpair() { rm -rf "$WS/a1/$1" "$WS/a2/$1"; }
# Run `jj aivs dedup` paused at hook stage $1, do $2 there, continue. $3: more hook items; $4: args.
hooked() {
  rm -rf "$HK"; mkdir -p "$HK"
  local hv="$1=wait:$HK"; [ -n "${3:-}" ] && hv="$hv,$3"
  AIVS_DEDUP_TEST_HOOK=$hv jj aivs dedup --quiet-period 0 --json ${4:-} > "$W/out.json" 2> "$W/err.txt" & local p=$!
  if ! waitf "$HK/$1.reached" 60; then echo "hook $1 not reached: $(cat "$W/err.txt")"; kill $p; wait $p; return 1; fi
  eval "$2"
  touch "$HK/$1.go"
  wait $p
}
# A process holding $2 as $1 (dedup_safety.py hold); hgo: act; hexit: end it.
holder() { HD=$W/hd.$RANDOM$RANDOM; mkdir -p "$HD"; $PY hold "$1" "$2" "$HD" & HP=$!; waitf "$HD/ready" 20; }
hgo() { touch "$HD/go"; waitf "$HD/done" 20; }
hexit() { touch "$HD/exit"; wait $HP 2>/dev/null; }
expect() { $PY expect "$1" "$W/orig" "$W/expect"; }
same_as_expect() { cmp -s "$1" "$W/expect"; }
skipped_has() { out "d['skipped'].get('$1', 0)" | grep -qv '^0$'; }
# `source tests/reflink-dedup-safety.sh DIR` with SETUP_ONLY=1: the repository and the helpers only.
[ -n "${SETUP_ONLY:-}" ] && return 0

# ---------------------------------------------------------------- 1. writers in the window
if want 1; then section 1 "a writer opens dst in the window (after the open-file check, before the swap): safeguard 1 swaps back"
for m in rw w a t mmap; do
  pair "s1/$m.bin"
  hooked before_swap 'holder '$m' "$D"'
  check "1 $m: not replaced, reported" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && [ \"\$(out 'd[\"swapped_back\"]')\" = 1 ]"
  check "1 $m: the original inode is back at the path" "[ \$(ino '$D') = $DINO ]"
  hgo; expect $m
  check "1 $m: the write reached the path" "same_as_expect '$D'"
  hexit
  unpair "s1/$m.bin"
done
check "1: quarantine clean after the grace period" "qclean"
fi

# ---------------------------------------------------------------- 2. undetected writers
if want 2; then section 2 "a writer the holder check can't see (blind: as another user's process) writes after the swap: safeguard 2 restores it"
for m in rw a mmap; do
  pair "s2/$m.bin"
  hooked before_swap 'holder '$m' "$D"' blind
  check "2 $m: replaced (the writer was not seen)" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && [ \$(ino '$D') != $DINO ]"
  hgo; hexit; expect $m
  AIVS_DEDUP_TEST_HOOK=blind jd --grace 0 --json > "$W/out.json"
  check "2 $m: restored from quarantine at the next sweep" "same_as_expect '$D' && [ \$(ino '$D') = $DINO ] && [ \"\$(out 'd[\"sweep\"][\"restored\"]')\" = 1 ]"
  unpair "s2/$m.bin"
done
# Opened only after the holder check (the old file is already in quarantine: reachable only there).
pair s2/late.bin
hooked after_holder 'QP=$(sed -n 2p "$HK/after_holder.reached"); holder rw "$QP"'
check "2 late: replaced" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ]"
hgo; hexit; expect rw
jd --grace 600 --json > "$W/out.json"
check "2 late: a write into quarantine is restored even before the grace period ends" "same_as_expect '$D' && [ \$(ino '$D') = $DINO ]"
unpair s2/late.bin
check "2: quarantine clean" "qclean"
fi

# ---------------------------------------------------------------- 3. same-size write, mtime restored
if want 3; then section 3 "same-size overwrite with the mtime restored (futimens)"
pair s3/a.bin
hooked before_swap 'holder same "$D"' blind
check "3 after the swap: replaced (blind)" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ]"
hgo; hexit; expect same
AIVS_DEDUP_TEST_HOOK=blind jd --json > "$W/out.json"
check "3 after the swap: detected (ctime, hash) and restored" "same_as_expect '$D' && [ \$(ino '$D') = $DINO ]"
unpair s3/a.bin
# Entirely inside the window: open, write, restore the mtime, close before the holder check.
pair s3/b.bin
hooked before_swap 'holder same "$D"; hgo; hexit'
expect same
check "3 inside the window: the hash after the holder check sees it, swapped back" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && same_as_expect '$D' && [ \$(ino '$D') = $DINO ] && [ \$(stat -f %m '$D') = \$(stat -f %m '$W/orig') ]"
unpair s3/b.bin
check "3: quarantine clean" "qclean"
fi

# ---------------------------------------------------------------- 4. mappings
if want 4; then section 4 "shared writable mapping made in the window (fd closed), written later"
pair s4/a.bin
hooked before_swap 'holder mmap "$D"'
check "4: the mapping is a writer: swapped back" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && [ \$(ino '$D') = $DINO ]"
hgo; hexit; expect mmap
check "4: the mapped write is at the path" "same_as_expect '$D'"
unpair s4/a.bin
check "4: quarantine clean" "qclean"
fi

# ---------------------------------------------------------------- 5. readers
if want 5; then section 5 "read-only holders: replacement allowed, readers read the same bytes, quarantine kept while held"
pair s5/a.bin
hooked before_swap 'holder r "$D"'
check "5 reader: replaced" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ]"
hgo
check "5 reader: read the original bytes" "cmp -s '$HD/read.out' '$W/orig' && cmp -s '$D' '$W/orig'"
jd --grace 0 --json > "$W/out.json"
check "5 reader: held at the end of the grace period: extended" "[ \"\$(out 'd[\"sweep\"][\"extended\"]')\" = 1 ] && [ \"\$(qfiles)\" = 1 ] && out 'd[\"log\"]' | grep -q 'still open'"
hexit
check "5 reader: deleted once released" "qclean"
unpair s5/a.bin
pair s5/m.bin
hooked before_swap 'holder mmapr "$D"'
hgo
check "5 read-only mapping: replaced, read the same bytes" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && cmp -s '$HD/read.out' '$W/orig'"
hexit; unpair s5/m.bin
pair s5/t.log
hooked before_swap 'tail -f "$D" > "$W/tail.out" & TP=$!; sleep 0.3'
check "5 tail -f: replaced" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && cmp -s '$D' '$W/orig'"
jd --grace 0 --json > "$W/out.json"
check "5 tail -f: kept in quarantine while it runs" "[ \"\$(qfiles)\" = 1 ]"
kill $TP; wait $TP 2>/dev/null
check "5 tail -f: deleted after" "qclean"
unpair s5/t.log
# A program of our own (a copy of a platform binary such as /bin/sleep is not allowed to run).
printf '#include <unistd.h>\n#include <stdlib.h>\nint main(int c, char **v) { sleep(c > 1 ? atoi(v[1]) : 0); return 0; }\n' > "$W/sl.c"
cc -o "$W/sl" "$W/sl.c" 2>/dev/null && cp "$W/sl" "$WS/a1/sl" && cp "$W/sl" "$WS/a2/sl"; D=$WS/a2/sl
hooked before_swap '"$D" 60 & SP=$!; sleep 0.3'
check "5 running executable: replaced, still running" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && kill -0 $SP"
check "5 running executable: kept while it runs" "jd --grace 0 >/dev/null && [ \"\$(qfiles)\" = 1 ]"
kill $SP; wait $SP 2>/dev/null
check "5 running executable: runs again from the path, quarantine clean" "'$D' 0 && qclean"
rm -f "$WS/a1/sl" "$WS/a2/sl"
fi

# ---------------------------------------------------------------- 6. hard links
if want 6; then section 6 "hard link to dst created in the window"
pair s6/a.bin
hooked before_swap 'ln "$D" "$D.lnk"'
check "6: swapped back (link count changed)" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && [ \$(ino '$D') = $DINO ] && [ \$(ino '$D.lnk') = $DINO ]"
echo more >> "$D.lnk"
check "6: no divergence: path and link are one file" "cmp -s '$D' '$D.lnk'"
rm -f "$D.lnk"; unpair s6/a.bin
check "6: quarantine clean" "qclean"
fi

# ---------------------------------------------------------------- 7. metadata in the window
if want 7; then section 7 "chmod, chgrp, xattr, flags, ACL in the window: the final metadata is the user's latest"
G2=$(id -G | tr ' ' '\n' | grep -vx "$(id -g)" | head -1)
for m in chmod chgrp xattr xattrrm nodump acl; do
  pair "s7/$m.bin"
  [ $m = xattrrm ] && xattr -w user.k v "$D"
  case $m in
    chmod) act='chmod 600 "$D"'; ok='[ $(stat -f %Lp "$D") = 600 ]' ;;
    chgrp) [ -z "$G2" ] && { skip "7 chgrp: the user has only one group"; unpair "s7/$m.bin"; continue; }
           act='chgrp '$G2' "$D"'; ok='[ $(stat -f %g "$D") = '$G2' ]' ;;
    xattr) act='xattr -w user.aivs.safety latest "$D"'; ok='[ "$(xattr -p user.aivs.safety "$D")" = latest ]' ;;
    xattrrm) act='xattr -d user.k "$D"'; ok='! xattr -p user.k "$D"' ;;
    nodump) act='chflags nodump "$D"'; ok='ls -lO "$D" | grep -q nodump' ;;
    acl) act='chmod +a "everyone deny write" "$D"'; ok='ls -le "$D" | grep -q "everyone deny write"' ;;
  esac
  hooked before_swap "$act"
  check "7 $m: swapped back, the user's metadata kept" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && [ \$(ino '$D') = $DINO ] && $ok && cmp -s '$D' '$W/orig'"
  chmod -N "$D" 2>/dev/null; chflags nonodump "$D" 2>/dev/null; unpair "s7/$m.bin"
done
# Through a descriptor held from the window (blind: the holder check can't see it), after the swap.
for m in chmod xattr flags acl; do
  pair "s7/held-$m.bin"
  hooked before_swap 'holder '$m' "$D"' blind
  hgo; hexit
  # (A long quiet period: the restored file, identical to a1's, is not replaced again at once.)
  AIVS_DEDUP_TEST_HOOK=blind jj aivs dedup --quiet-period 3600 --json > "$W/out.json"
  case $m in
    chmod) ok='[ $(stat -f %Lp "$D") = 640 ]' ;;
    xattr) ok='[ "$(xattr -p user.aivs.safety "$D")" = set-by-holder ]' ;;
    flags) ok='ls -lO "$D" | grep -q nodump' ;;
    acl) ok='ls -le "$D" | grep -q "everyone deny write"' ;;
  esac
  check "7 $m through a held fd after the swap: restored with it" "[ \$(ino '$D') = $DINO ] && $ok && cmp -s '$D' '$W/orig'"
  chmod -N "$D" 2>/dev/null; chflags nonodump "$D" 2>/dev/null; unpair "s7/held-$m.bin"
done
check "7: quarantine clean" "qclean"
fi

# ---------------------------------------------------------------- 8. dst replaced in the window
if want 8; then section 8 "dst renamed away, deleted, replaced by an editor's save, a symlink or a directory in the window"
for m in mv rm save symlink dir; do
  for st in before_check before_swap; do
    pair "s8/$m-$st.bin"
    case $m in
      mv) act='mv "$D" "$D.moved"'; ok='cmp -s "$D.moved" "$W/orig" && [ $(ino "$D.moved") = '$DINO' ] && [ ! -e "$D" ]' ;;
      rm) act='rm "$D"'; ok='[ ! -e "$D" ]' ;;
      save) act='echo saved > "$D.swp"; mv "$D.swp" "$D"'; ok='[ "$(cat "$D")" = saved ]' ;;
      symlink) act='rm "$D"; ln -s /etc/hosts "$D"'; ok='[ "$(readlink "$D")" = /etc/hosts ]' ;;
      dir) act='rm "$D"; mkdir "$D"; echo inner > "$D/x"'; ok='[ "$(cat "$D/x")" = inner ]' ;;
    esac
    hooked $st "$act"
    check "8 $m at $st: the new thing is untouched, nothing replaced" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && $ok"
    check "8 $m at $st: no clone or entry left after the grace period" "qclean && [ -z \"\$(ls -A '$WS/a2/s8' | grep -v -e '^$m-' )\" ]"
    rm -rf "$D" "$D.moved"; unpair "s8/$m-$st.bin"
  done
done
fi

# ---------------------------------------------------------------- 9. parents, workspaces, bases
if want 9; then section 9 "parent directory renamed or deleted, workspace forgotten, base removed, mid-pass"
pair s9/sub/a.bin
hooked before_swap 'mv "$WS/a2/s9/sub" "$WS/a2/s9/sub2"'
check "9 parent renamed: the file was deduplicated where it now is, content intact" "cmp -s '$WS/a2/s9/sub2/a.bin' '$W/orig' && [ ! -e '$WS/a2/s9/sub' ]"
check "9 parent renamed: its quarantine entry is deleted after the grace period" "qclean"
rm -rf "$WS/a2/s9/sub2"; unpair s9/sub/a.bin
pair s9/sub/b.bin
hooked before_swap 'rm -rf "$WS/a2/s9/sub"'
check "9 parent deleted: nothing replaced, nothing left" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && [ \"\$(qfiles)\" = 0 ]"
unpair s9/sub/b.bin
head -c 65536 /dev/urandom > "$W/orig"; cp "$W/orig" "$WS/a1/s9f.bin"; cp "$W/orig" "$WS/a3/s9f.bin"
hooked after_swap '(cd "$R" && jj workspace forget a3 > "$W/forget.out" 2>&1)'
check "9 workspace forgotten mid-pass: removed" "[ ! -e '$WS/a3' ]"
check "9 workspace forgotten mid-pass: its quarantine entry goes" "qclean && [ \"\$(jj aivs dedup --recover --json | python3 -c 'import json,sys; print(len(json.load(sys.stdin)[\"entries\"]))')\" = 0 ]"
rm -f "$WS/a1/s9f.bin"
jj workspace add a3 >/dev/null 2>&1
jj aivs snapshot a1 b9 >/dev/null 2>&1
if [ -d "$H/bases/b9.tree" ]; then
  head -c 65536 /dev/urandom > "$W/orig"; cp "$W/orig" "$H/bases/b9.tree/bx.bin"; cp "$W/orig" "$WS/a1/bx.bin"; cp -c "$WS/a1/bx.bin" "$WS/a2/bx.bin"
  hooked after_swap 'jj aivs base rm b9 > "$W/baserm.out" 2>&1'
  check "9 base removed mid-pass: gone, workspaces intact" "[ ! -e '$H/bases/b9.tree' ] && cmp -s '$WS/a1/bx.bin' '$W/orig' && cmp -s '$WS/a2/bx.bin' '$W/orig'"
  check "9 base removed mid-pass: its quarantine entry goes" "qclean"
  rm -f "$WS/a1/bx.bin" "$WS/a2/bx.bin"
else
  skip "9 base removed mid-pass: jj aivs snapshot failed"
fi
fi

# ---------------------------------------------------------------- 10. conflicts
if want 10; then section 10 "both the quarantined file and dst changed: a conflict, surfaced; --recover both ways"
pair s10/c.bin
hooked before_swap 'holder rw "$D"' blind
hgo; hexit; expect rw; cp "$W/expect" "$W/expect.held"
echo "edited at the path" > "$D"
AIVS_DEDUP_TEST_HOOK=blind jd --grace 0 --json > "$W/out.json"
check "10: conflict found, nothing overwritten" "[ \"\$(out 'd[\"sweep\"][\"new_conflicts\"]')\" = 1 ] && [ \"\$(cat '$D')\" = 'edited at the path' ]"
check "10: conflict listed by jj aivs status" "jj aivs status | grep -q 'CONFLICTS' && jj aivs status | grep -q 's10/c.bin'"
check "10: and by jj workspace list --aivs" "jj workspace list --aivs | grep -q 'CONFLICTS'"
check "10: and in jj workspace list --json" "jj workspace list --json | python3 -c 'import json,sys; d=json.load(sys.stdin)[\"dedup_quarantine\"]; sys.exit(0 if d[\"conflicts\"] == 1 and d[\"attention\"][0][\"path\"].endswith(\"s10/c.bin\") else 1)'"
jj aivs dedup --recover --json > "$W/rec.json"
CID=$(python3 -c "import json; d=json.load(open('$W/rec.json')); print([e['id'] for e in d['entries'] if e['state'] == 'conflict'][0])")
CQ=$(python3 -c "import json; d=json.load(open('$W/rec.json')); print([e['quarantined'] for e in d['entries'] if e['state'] == 'conflict'][0])")
check "10: --recover lists it, the held writer's version is in quarantine" "[ -n '$CID' ] && cmp -s '$CQ' '$W/expect.held'"
check "10: sweeps never resolve a conflict by themselves" "jd --grace 0 >/dev/null && [ -e '$CQ' ] && [ \"\$(cat '$D')\" = 'edited at the path' ]"
check "10: --restore puts the quarantined version at the path" "jj aivs dedup --recover --restore $CID >/dev/null && cmp -s '$D' '$W/expect.held' && [ \"\$(cat '$CQ')\" = 'edited at the path' ]"
check "10: --restore again swaps back" "jj aivs dedup --recover --restore $CID >/dev/null && [ \"\$(cat '$D')\" = 'edited at the path' ] && cmp -s '$CQ' '$W/expect.held'"
check "10: --discard deletes the quarantined one; status clean" "jj aivs dedup --recover --discard $CID >/dev/null && [ ! -e '$CQ' ] && ! jj aivs status | grep -q CONFLICTS && [ \"\$(cat '$D')\" = 'edited at the path' ]"
unpair s10/c.bin
fi

# ---------------------------------------------------------------- 11. crashes
if want 11; then section 11 "SIGKILL at every stage, then recovery from the journal"
for st in after_clone before_check before_swap after_swap after_holder; do
  pair "s11/$st.bin"
  AIVS_DEDUP_TEST_HOOK=$st=kill jd > /dev/null 2>&1
  check "11 killed at $st: recovery leaves the right content, no junk" "jd --grace 0 >/dev/null 2>&1 && jd --grace 0 >/dev/null 2>&1 && cmp -s '$D' '$W/orig' && cmp -s '$WS/a1/s11/$st.bin' '$W/orig' && [ \"\$(qfiles)\" = 0 ] && [ \"\$(ls -A '$WS/a2/s11')\" = '$st.bin' ]"
  unpair "s11/$st.bin"
done
# A replaced file whose quarantined copy was written to (a restore is due): kill in the sweep.
for st in sweep before_restore after_restore_swap; do
  pair "s11/r-$st.bin"
  hooked before_swap 'holder rw "$D"' blind
  hgo; hexit; expect rw
  AIVS_DEDUP_TEST_HOOK=blind,$st=kill jd > /dev/null 2>&1
  AIVS_DEDUP_TEST_HOOK=blind jd > /dev/null 2>&1
  check "11 killed at $st: the write is restored exactly once" "same_as_expect '$D' && [ \$(ino '$D') = $DINO ] && ! jj aivs status | grep -q CONFLICTS"
  check "11 killed at $st: nothing left after the grace period" "qclean"
  unpair "s11/r-$st.bin"
done
pair s11/del.bin
jd > /dev/null 2>&1
AIVS_DEDUP_TEST_HOOK=before_delete=kill jd --grace 0 > /dev/null 2>&1
check "11 killed at before_delete: deleted by the next sweep" "qclean && cmp -s '$D' '$W/orig'"
unpair s11/del.bin
# The maintenance daemon itself, killed by the hook, restarted by the next jj command.
jj config set --repo aivs.auto.dedup true; jj config set --repo aivs.dedup.quiet-period 0.3; jj config set --repo aivs.dedup.grace 1
for st in before_swap after_swap after_holder; do
  pair "s11/d-$st.bin"
  AIVS_DEDUP_TEST_HOOK=$st=kill jj st >/dev/null 2>&1
  for i in $(seq 100); do pgrep -f "__aivs-maint --home $H " >/dev/null || break; sleep 0.1; done
  check "11 daemon killed at $st" "! pgrep -f '__aivs-maint --home $H ' >/dev/null"
  jj st >/dev/null 2>&1
  for i in $(seq 300); do [ "$(qfiles)" = 0 ] && [ "$(ino "$D")" != "$DINO" ] && python3 -c "import json,sys; d=json.load(open('$H/maint.json')); sys.exit(0 if d['caught_up'] else 1)" 2>/dev/null && break; sleep 0.2; done
  check "11 daemon restarted after the kill at $st: replaced, recovered, clean" "cmp -s '$D' '$W/orig' && [ \$(ino '$D') != $DINO ] && [ \"\$(qfiles)\" = 0 ]"
  unpair "s11/d-$st.bin"
done
jj config set --repo aivs.auto.dedup false; jj st >/dev/null 2>&1
fi

# ---------------------------------------------------------------- 13. disk, permissions, flags
if want 13; then section 13 "nearly full disk (APFS disk image), read-only directory, mode 0444, immutable, sticky"
IMG=$W/small.dmg; VOL=$W/vol
if hdiutil create -size 200m -fs APFS -volname aivssafety "$IMG" >/dev/null 2>&1 && hdiutil attach -nobrowse -mountpoint "$VOL" "$IMG" >/dev/null 2>&1; then
  VR=$VOL/repo; mkdir -p "$VR"
  (cd "$VR" && git init -q && echo x > x && git add -A && git -c user.name=t -c user.email=t@t commit -qm i && jj git init --colocate >/dev/null 2>&1 && jj aivs init --backend reflink >/dev/null 2>&1 && jj workspace add v1 >/dev/null 2>&1 && jj workspace add v2 >/dev/null 2>&1)
  VW=$VR/.jj/aivs/workspaces
  head -c $((20<<20)) /dev/urandom > "$VW/v1/big.bin"; cp "$VW/v1/big.bin" "$VW/v2/big.bin"; cp "$VW/v1/big.bin" "$W/orig"
  (cd "$VR" && jj aivs dedup --quiet-period 3600 >/dev/null 2>&1)   # its lock and quarantine exist now
  # Full: data blocks, then metadata (tiny files until ENOSPC).
  dd if=/dev/zero of="$VOL/fill" bs=1m 2>/dev/null
  python3 -c "
import os
n = 0
try:
    while True:
        open('$VOL/m%d' % n, 'w').close(); n += 1
except OSError: pass"
  (cd "$VR" && jj aivs dedup --quiet-period 0 --json > "$W/out.json" 2>"$W/err.txt")
  echo "   full disk: $(out 'd["replaced"], d["skipped"]' 2>/dev/null || head -c 300 "$W/err.txt")"
  check "13 full disk: not replaced (no_space), data intact, no clone left" "cmp -s '$VW/v2/big.bin' '$W/orig' && cmp -s '$VW/v1/big.bin' '$W/orig' && [ \$(ls '$VR/.jj/aivs/.aivs-dedup-quarantine' | grep -cv journal) = 0 ] && { [ ! -s '$W/out.json' ] || [ \"\$(out 'd[\"replaced\"]')\" = 0 ]; }"
  rm -f "$VOL/fill" "$VOL"/m*
  (cd "$VR" && jj aivs dedup --quiet-period 0 --grace 600 --json > "$W/out.json")
  check "13 space back: replaced" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && cmp -s '$VW/v2/big.bin' '$W/orig'"
  check "13 low disk (< 2 GiB free): grace 600 s is shortened to 60 s" "sleep 62; (cd '$VR' && jj aivs dedup --quiet-period 0 --grace 600 --json > '$W/out.json') && [ \"\$(out 'd[\"sweep\"][\"deleted\"]')\" = 1 ]"
  (cd "$VR" && jj workspace forget v1 v2 >/dev/null 2>&1)
  cd "$R"; hdiutil detach "$VOL" >/dev/null 2>&1 || hdiutil detach -force "$VOL" >/dev/null 2>&1
else
  skip "13 disk image: hdiutil create/attach failed"
fi
pair s13/ro/a.bin; chmod a-w "$WS/a2/s13/ro"
jd --json > "$W/out.json"
check "13 read-only directory: not replaced (permission), intact" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && skipped_has permission && cmp -s '$D' '$W/orig' && [ \"\$(qfiles)\" = 0 ]"
chmod u+w "$WS/a2/s13/ro"; unpair s13/ro/a.bin
pair s13/r.bin; chmod 444 "$D"
jd --json > "$W/out.json"
check "13 mode 0444: replaced, mode kept" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && [ \$(stat -f %Lp '$D') = 444 ] && cmp -s '$D' '$W/orig'"
unpair s13/r.bin
pair s13/u.bin; chflags uchg "$D"
jd --json > "$W/out.json"
check "13 immutable (uchg): skipped (flags), untouched" "[ \"\$(out 'd[\"replaced\"]')\" = 0 ] && skipped_has flags && [ \$(ino '$D') = $DINO ]"
chflags nouchg "$D"; unpair s13/u.bin
pair s13/st/a.bin; chmod +t "$WS/a2/s13/st"
jd --json > "$W/out.json"
check "13 sticky directory: replaced" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && cmp -s '$D' '$W/orig'"
unpair s13/st/a.bin
check "13: quarantine clean" "qclean"
fi

# ---------------------------------------------------------------- 14. names
if want 14; then section 14 "names: NAME_MAX, NFC/NFD, case, our own prefixes"
long=$(python3 -c "print('n' * 251 + '.bin')")
pair "s14/$long"
jd --json > "$W/out.json"
check "14 NAME_MAX name: replaced" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && cmp -s '$D' '$W/orig'"
unpair "s14/$long"
nfc=$(python3 -c "import unicodedata; print(unicodedata.normalize('NFC', 'café.bin'))")
nfd=$(python3 -c "import unicodedata; print(unicodedata.normalize('NFD', 'café.bin'))")
head -c 65536 /dev/urandom > "$W/orig"; mkdir -p "$WS/a1/s14" "$WS/a2/s14"; cp "$W/orig" "$WS/a1/s14/$nfc"; cp "$W/orig" "$WS/a2/s14/$nfd"
jd --json > "$W/out.json"
check "14 NFC/NFD: replaced, the NFD name kept as it was" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && python3 -c \"import os,sys,unicodedata; sys.exit(0 if os.listdir('$WS/a2/s14') == [unicodedata.normalize('NFD', 'caf\\\\u00e9.bin')] else 1)\" && cmp -s '$WS/a2/s14/$nfd' '$W/orig'"
rm -rf "$WS/a1/s14" "$WS/a2/s14"
pair s14/MiXed.BIN
jd --json > "$W/out.json"
check "14 case: replaced, case kept" "[ \"\$(out 'd[\"replaced\"]')\" = 1 ] && [ \"\$(ls '$WS/a2/s14')\" = MiXed.BIN ]"
unpair s14/MiXed.BIN
pair s14/.aivs-dedup.123.4
jd --grace 0 --json > "$W/out.json"; jd --grace 0 >/dev/null
check "14 a user file named like old temporary clones (.aivs-dedup.123.4): an ordinary file, never deleted" "cmp -s '$D' '$W/orig' && cmp -s '$WS/a1/s14/.aivs-dedup.123.4' '$W/orig'"
unpair s14/.aivs-dedup.123.4
pair s14/.aivs-dedup-quarantine/x.bin
jd --json > "$W/out.json"
check "14 a directory named like the quarantine inside a workspace: never entered" "[ \$(ino '$D') = $DINO ]"
unpair s14/.aivs-dedup-quarantine/x.bin
check "14: quarantine clean" "qclean"
fi

# ---------------------------------------------------------------- 15. volumes
if want 15; then section 15 "other volumes: a mount point inside a workspace, a workspace root on another volume"
IMG2=$W/v2.dmg
if hdiutil create -size 50m -fs APFS -volname aivsx "$IMG2" >/dev/null 2>&1; then
  mkdir -p "$WS/a2/mnt" "$WS/x9"
  hdiutil attach -nobrowse -mountpoint "$WS/a2/mnt" "$IMG2" >/dev/null 2>&1
  head -c 65536 /dev/urandom > "$W/orig"; cp "$W/orig" "$WS/a1/v.bin"; cp "$W/orig" "$WS/a2/mnt/v.bin"
  i0=$(ino "$WS/a2/mnt/v.bin")
  jd --json > "$W/out.json"
  check "15 mount point inside a workspace: never crossed" "[ \$(ino '$WS/a2/mnt/v.bin') = $i0 ] && cmp -s '$WS/a2/mnt/v.bin' '$W/orig'"
  hdiutil detach "$WS/a2/mnt" >/dev/null 2>&1; rmdir "$WS/a2/mnt"
  hdiutil attach -nobrowse -mountpoint "$WS/x9" "$IMG2" >/dev/null 2>&1
  cp "$W/orig" "$WS/x9/w.bin"; cp "$W/orig" "$WS/a1/w.bin"; i1=$(ino "$WS/x9/w.bin")
  jd --json > "$W/out.json"
  check "15 a root on another volume: its files are never replaced, nothing crosses volumes" "[ \$(ino '$WS/x9/w.bin') = $i1 ] && cmp -s '$WS/x9/w.bin' '$W/orig' && cmp -s '$WS/a1/w.bin' '$W/orig' && [ \"\$(qfiles)\" = 0 ]"
  echo "   other volume: skipped $(out 'd["skipped"]')"
  hdiutil detach "$WS/x9" >/dev/null 2>&1; rmdir "$WS/x9"; rm -f "$WS/a1/v.bin" "$WS/a1/w.bin"
else
  skip "15: hdiutil create failed"
fi
fi

# ---------------------------------------------------------------- 16. concurrency
if want 16; then section 16 "concurrency: daemon and manual runs racing, an FSEvents storm, git checkout, jj snapshots, editor saves"
jj config set --repo aivs.auto.dedup true; jj config set --repo aivs.dedup.quiet-period 0.3; jj config set --repo aivs.dedup.grace 2
AIVS_DEDUP_TEST_HOOK=random=20,seed=16 jj st >/dev/null 2>&1
G=$WS/a2; (cd "$G" && mkdir -p gco && python3 - <<'EOF'
import os, random
r = random.Random(16)
for i in range(150):
    open("gco/f%03d.bin" % i, "wb").write(bytes(r.getrandbits(8) for _ in range(8192)) if i % 3 else b"same" * 2048)
EOF
git add -A gco >/dev/null 2>&1; git -c user.name=t -c user.email=t@t commit -qm one >/dev/null 2>&1; git branch -f one HEAD
for i in $(seq 0 3 149); do printf 'two %d' $i >> gco/f$(printf %03d $i).bin; done
git -c user.name=t -c user.email=t@t commit -qam two >/dev/null 2>&1; git branch -f two HEAD; mkdir -p "$WS/a1/gco"; cp gco/* "$WS/a1/gco/")
END=$(( $(date +%s) + 40 ))
( while [ $(date +%s) -lt $END ]; do jd --grace 2 >/dev/null 2>&1; done ) & M1=$!
( while [ $(date +%s) -lt $END ]; do (cd "$G" && git checkout -q one 2>/dev/null && git checkout -q two 2>/dev/null); done ) & M2=$!
( n=0; while [ $(date +%s) -lt $END ]; do n=$((n+1)); for k in 1 2 3; do head -c 20000 /dev/zero | tr '\0' "$k" > "$WS/a3/ed$k.swp"; printf '%d' $n >> "$WS/a3/ed$k.swp"; mv "$WS/a3/ed$k.swp" "$WS/a3/ed$k.txt"; cp "$WS/a3/ed$k.txt" "$WS/a1/ed$k.txt"; done; echo $n > "$W/ed.n"; sleep 0.1; done ) & M3=$!
( while [ $(date +%s) -lt $END ]; do for k in $(seq 200); do head -c 8192 /dev/zero > "$WS/a3/storm$k.bin"; done; rm -f "$WS/a3"/storm*.bin; done ) & M4=$!
( while [ $(date +%s) -lt $END ]; do (cd "$WS/a1" && jj st >/dev/null 2>&1 && jj describe -m "snap $(date +%s)" >/dev/null 2>&1); sleep 0.5; done ) & M5=$!
wait $M1 $M2 $M3 $M4 $M5
for i in $(seq 300); do python3 -c "import json,sys; d=json.load(open('$H/maint.json')); sys.exit(0 if d['caught_up'] and d['quarantine_files'] == 0 else 1)" 2>/dev/null && break; sleep 0.2; done
n=$(cat "$W/ed.n")
check "16: git checkout result exact (git status clean, no stray files)" "(cd '$G' && git checkout -q two && [ -z \"\$(git status --porcelain gco)\" ] && git diff --quiet two -- gco)"
check "16: editor saves: the last save of each file is there" "for k in 1 2 3; do [ \"\$(tail -c \${#n} '$WS/a3/ed'\$k.txt)\" = $n ] || exit 1; done"
check "16: storm files gone, no strays, jj st works" "[ -z \"\$(ls '$WS/a3' | grep storm)\" ] && (cd '$WS/a1' && jj st >/dev/null)"
check "16: the daemon quiesced with an empty quarantine and no conflicts" "[ \"\$(qfiles)\" = 0 ] && ! jj aivs status | grep -q CONFLICTS"
python3 -c "import json; d=json.load(open('$H/maint.json')); print('   daemon totals:', d['totals'])"
rm -rf "$WS/a1/gco" "$WS/a1"/ed*.txt "$WS/a3"/ed*.txt
fi

# ---------------------------------------------------------------- 17. stress oracle
if want 17; then section 17 "stress oracle: randomized writers against the daemon ($STRESS_WORKERS workers, ${STRESS_SECS}s per seed, seeds $STRESS_SEEDS)"
jj config set --repo aivs.auto.dedup true; jj config set --repo aivs.dedup.quiet-period 0.2; jj config set --repo aivs.dedup.grace 2
for seed in $STRESS_SEEDS; do
  rm -rf "$WS"/a*/stress
  # Exported for the whole run: every jj command must see the daemon's settings, or it restarts it.
  export AIVS_DEDUP_TEST_HOOK=random=25,seed=$seed
  jj st >/dev/null 2>&1
  dp=$(python3 -c "import json; print(json.load(open('$H/maint.json'))['pid'])")
  t0=$(date +%s); l0=$(sysctl -n vm.loadavg | awk '{print $2}')
  python3 -I "$here/tests/dedup_stress.py" run "$WS" a1,a2,a3 "$STRESS_WORKERS" "$STRESS_SECS" "$seed" "$W/stress-$seed.json"
  l1=$(sysctl -n vm.loadavg | awk '{print $2}')
  # A manual run racing the daemon at the end, then quiescence: caught up, quarantine empty.
  jd --grace 2 --json > "$W/manual-$seed.json" 2>/dev/null
  for i in $(seq 600); do python3 -c "import json,sys; d=json.load(open('$H/maint.json')); sys.exit(0 if d['caught_up'] and d['quarantine_files'] == 0 else 1)" 2>/dev/null && break; sleep 0.2; done
  python3 -c "import json; d=json.load(open('$H/maint.json')); t=d['totals']; print('   seed $seed: %d s (load %s -> %s); daemon pid %s (same as at the start: %s): replaced %d, swapped back %d, restored from quarantine %d, deleted %d, conflicts %d' % ($(date +%s)-$t0, '$l0', '$l1', d['pid'], d['pid'] == $dp, t['replaced'], t.get('swapped_back',0), t.get('quarantine_restored',0), t.get('quarantine_deleted',0), t.get('quarantine_conflicts',0)))"
  check "17 seed $seed: every path's content and mode match the oracle, no unexpected files" "python3 -I '$here/tests/dedup_stress.py' verify '$W/stress-$seed.json' > '$W/verify-$seed.out'"
  tail -1 "$W/verify-$seed.out"; grep MISMATCH "$W/verify-$seed.out" | head -5
  check "17 seed $seed: one daemon throughout, it replaced files" "[ \"\$(python3 -c \"import json; print(json.load(open('$H/maint.json'))['pid'])\")\" = '$dp' ] && python3 -c \"import json,sys; sys.exit(0 if json.load(open('$H/maint.json'))['totals']['replaced'] > 0 else 1)\""
  # A conflict (a write through a descriptor or mapping of the old file and a write to the path,
  # both within the moment between a swap and the holder check) keeps both versions and is
  # reported: docs/jj-dist.md §12, "What remains". Anything else left in quarantine is a failure.
  nconf=$(jj aivs dedup --recover --json | python3 -c "import json,sys; print(sum(e['state'] == 'conflict' for e in json.load(sys.stdin)['entries']))")
  check "17 seed $seed: quarantine empty but for surfaced conflicts ($nconf)" "[ \"\$(qfiles)\" = '$nconf' ]"
  [ "$nconf" != 0 ] && { echo "   seed $seed: $nconf conflict(s), both versions kept:"; jj aivs status | tr ';' '\n' | grep -- '->' | head -5; }
  # Keep what a failure needs (conflicting files, the journal, the log), then resolve whatever is left
  # so the next seed starts clean.
  mkdir -p "$W/diag-$seed"; cp "$Q"/* "$H/maint.log" "$W/diag-$seed/" 2>/dev/null
  cp "$W/stress-$seed.json".ops* "$W/diag-$seed/" 2>/dev/null
  for id in $(jj aivs dedup --recover --json | python3 -c "import json,sys; [print(e['id']) for e in json.load(sys.stdin)['entries']]"); do jj aivs dedup --recover --discard "$id" >/dev/null; done
done
unset AIVS_DEDUP_TEST_HOOK
jj config set --repo aivs.auto.dedup false; jj st >/dev/null 2>&1
fi

# ---------------------------------------------------------------- jj and git unaffected
check "jj st in the workspaces and the checkout works; the quarantine is invisible to jj and git" "(cd '$WS/a1' && jj st >/dev/null) && (cd '$R' && ! jj st | grep -q aivs-dedup-quarantine && [ -z \"\$(git status --porcelain --ignored | grep aivs-dedup-quarantine)\" ])"
check "the quarantine is not inside any workspace" "[ -z \"\$(find '$WS' -name .aivs-dedup-quarantine -path '*/.aivs-dedup-quarantine' -not -path '*/s14/*' 2>/dev/null)\" ]"

echo "reflink dedup safety: $pass passed, $fail failed, $skipped skipped"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
for v in "$W/vol" "$WS/a2/mnt" "$WS/x9"; do mount | grep -q " on $v " && hdiutil detach -force "$v" >/dev/null 2>&1; done
pkill -f "dedup_safety.py hold" 2>/dev/null
[ -z "${KEEP:-}" ] && { chmod -R u+w "$W" 2>/dev/null; chflags -R nouchg "$W" 2>/dev/null; rm -rf "$W"; }
[ $fail = 0 ]
