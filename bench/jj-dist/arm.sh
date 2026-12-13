#!/bin/bash
# jj-dist arm (same methodology as bench/phase1/aivs-arm.sh, driven through the jj distribution):
#   bench/jj-dist/arm.sh <rust|t3code> <B2|B> [ns|pid]
# `jj` is a symlink to $HOME/.local/bin/aivs (the binary the AppArmor userns profile is attached to).
#   B2: `jj git clone`, `jj aivs init --move` (the main checkout's files become base 'main'); each workspace
#       is `jj workspace add wsN` and builds cold at the stable path.
#   B : same, plus a throwaway `jj workspace add prep` that builds once, is frozen with `jj aivs snapshot prep built`
#       and forgotten (`jj workspace forget prep`); ws1..3 are `jj workspace add wsN --base built`.
# Every build/edit runs via `jj workspace run wsN -- ...` (stable path <mnt>/ws).
# Physical = du -x -s -B1 over the arm dir (aivs home + jj repo; the mount itself is excluded by -x).
# Extra vs phase 1: `jj st` with the daemon's dirty set vs a full scan (`--config aivs.dirty-set=false`).
set -uo pipefail
P=$1; ARM0=$2; MODE=${3:-ns}
HOOKS=$HOME/aivs/bench/phase1/$P.sh
source $HOOKS
AIVS=$HOME/.local/bin/aivs; ARM=$ARM0-$MODE
cmp -s $AIVS $HOME/aivs/target/release/aivs || { echo "$AIVS is not the current build" >&2; exit 1; }
# COLOC=1: colocated repo (`jj git clone --colocate`): every workspace is also a git worktree; adds git
# measurements (git status in each new workspace, per-workspace git metadata bytes, git status latency vs
# a native `git worktree add` of the same commit).
COLOC=${COLOC:-0}
if [ $COLOC = 1 ]; then BB=$HOME/aivs-bench/jj-coloc/$P; CLONE=--colocate; else BB=$HOME/aivs-bench/jj-dist/$P; CLONE=--no-colocate; fi
Bd=$BB/$ARM; M=$Bd/mnt; L=$BB/logs; R=$L/$ARM.txt; mkdir -p $L
export AIVS_HOME=$Bd/home
rm -rf $Bd; mkdir -p $Bd/bin $Bd/xdg; : > $R
ln -s $AIVS $Bd/bin/jj; JJ=$Bd/bin/jj
# Own jj config dir: repo configs (`jj config set --repo`) must not land in the user's ~/.config/jj.
export XDG_CONFIG_HOME=$Bd/xdg JJ_CONFIG=$Bd/xdg/jj-config.toml
printf '[ui]\npaginate = "never"\ncolor = "never"\n' > $JJ_CONFIG
export PATH=$Bd/bin:$PATH
ms() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }
units() { grep -c '^ *Compiling' "$1" 2>/dev/null || true; }
jjr() { $JJ -R $Bd/base "$@"; }
inws() { local w=$1; shift; jjr workspace run $w --mode $MODE -- bash -c "source $HOOKS; export PATH=$Bd/bin:\$PATH; $*"; }
opstats() { python3 -c "import os,sys; os.setxattr(sys.argv[1], 'user.aivs.stats', b'1')" $M; }
step() { local name=$1; shift; local t=$(date +%s%N); "$@" > $L/$ARM-$name.log 2>&1; local rc=$?
  echo "   $name: rc=$rc $(ms $t) ms  units=$(units $L/$ARM-$name.log)" | tee -a $R; }
meas() { python3 -c "import os,sys; os.setxattr(sys.argv[1], 'user.aivs.flush', b'1')" $M 2>/dev/null; sync
  echo "[$1] physical(du -x -s -B1 $ARM/): $(du -x -s -B1 $Bd | cut -f1)" | tee -a $R
  echo "   store: $(du -s -B1 $AIVS_HOME/store | cut -f1) (objects $(du -s -B1 $AIVS_HOME/store/objects 2>/dev/null | cut -f1), packs $(du -s -B1 $AIVS_HOME/store/packs 2>/dev/null | cut -f1), tmp $(du -s -B1 $AIVS_HOME/store/tmp 2>/dev/null | cut -f1))  bases: $(du -s -B1 $AIVS_HOME/bases | cut -f1)  ws hdr: $(du -s -B1 $AIVS_HOME/ws 2>/dev/null | cut -f1)  base dir (.jj only): $(du -s -B1 --exclude=aivs $Bd/base | cut -f1)" | tee -a $R
  jjr aivs du > $L/$ARM-du-$1.txt 2>&1; grep -E "exclusive bytes|^ws|^pnpm|^prep" $L/$ARM-du-$1.txt | sed 's/^/   du: /' | tee -a $R; }
# `jj st` timings inside ws (ms per run, measured in the workspace's shell so only jj itself is timed).
# $1 label, $2 runs, $3 extra jj args. AIVS_VERBOSE makes the aivs working copy report the dirty-set size.
jjst() { inws ws1 "for k in \$(seq $2); do t=\$(date +%s%N); AIVS_VERBOSE=1 jj $3 st > /dev/null 2> /tmp/aivs-jjst-\$\$.err; \
    echo -n \"\$(( (\$(date +%s%N) - t) / 1000000 )) \"; grep -o 'dirty set: [0-9]* paths\|full scan' /tmp/aivs-jjst-\$\$.err | head -1 | sed 's/^/(/;s/\$/) /' | tr -d '\n'; done; rm -f /tmp/aivs-jjst-\$\$.err" \
  | sed "s/^/   jj st [$1]: /" | tee -a $R; echo >> $R; echo; }

# git: per-workspace metadata (files only this worktree has; a hard-linked shared index is listed apart)
gitmeta() { [ $COLOC = 1 ] || return 0; for i in 1 2 3; do local a=$Bd/base/.git/worktrees/ws$i
    echo "   [$1] git admin ws$i: own $(find $a -type f -links 1 -printf '%s\n' | awk '{s+=$1} END {print s+0}') B in $(find $a -type f -links 1 | wc -l) files ($(du -s -B1 --exclude=index $a | cut -f1) B on disk excl. index); index $(stat -c '%s B, %h links' $a/index)"; done | tee -a $R; }
# git status latency inside ws1 (us per run, measured in the workspace's shell)
gitst() { [ $COLOC = 1 ] || return 0; inws ws1 "cd $M/ws; for k in \$(seq 7); do t=\$(date +%s%N); git status --porcelain > /dev/null; echo -n \"\$(( (\$(date +%s%N) - t) / 1000 )) \"; done; echo; echo \"(\$(git status --porcelain | wc -l) status lines)\"" | tr '\n' ' ' | sed "s/^/   git status us [$1]: /" | tee -a $R; echo | tee -a $R; }

step clone $JJ git clone $CLONE $SRC $Bd/base
step init jjr aivs init --move --home $AIVS_HOME --mnt $M
BASE=main
if [ $ARM0 = B ]; then
  step prep-create jjr workspace add prep
  for s in $PREP_STEPS; do step prep-$s inws prep $s; done
  step prep-snapshot jjr aivs snapshot prep built
  step prep-forget jjr workspace forget prep
  BASE=built
fi
meas P0-base-ready
for i in 1 2 3; do
  step ws$i-create jjr workspace add ws$i --base $BASE
  step ws$i-jjst inws ws$i jj st
  if [ $COLOC = 1 ]; then step ws$i-gitst inws ws$i git status --porcelain
    echo "   ws$i git status right after add: $(wc -l < $L/$ARM-ws$i-gitst.log) lines (0 = clean)" | tee -a $R; fi
  for s in $READY_STEPS; do step ws$i-$s inws ws$i $s; done
  [ $i = 1 ] && meas P1-ws1-ready
done
meas P2-3ws-ready
gitmeta P2; gitst P2
if [ $P = rust ]; then OUT=target/debug; else OUT="apps/server/dist apps/web/dist"; fi
for i in 1 2 3; do inws ws$i "cd $M/ws && find $OUT -type f -not -path '*/incremental/*' -print0 | sort -z | xargs -0 sha256sum" > $L/$ARM-out-ws$i.sha; done
echo "   outputs ($OUT, excl. incremental/): $(wc -l < $L/$ARM-out-ws1.sha) files; differing ws1 vs ws2: $(diff $L/$ARM-out-ws1.sha $L/$ARM-out-ws2.sha | grep -c '^<'), ws1 vs ws3: $(diff $L/$ARM-out-ws1.sha $L/$ARM-out-ws3.sha | grep -c '^<')" | tee -a $R
for i in 1 2 3; do inws ws$i edit $i; inws ws$i "jj diff --stat | tail -1" | tee -a $R; done
for i in 1 2 3; do for s in $AFTER_EDIT_STEPS; do step ws$i-${s#*:} inws ws$i ${s%%:*}; done; done
opstats; echo "== opstats ws1 noop" >> $AIVS_HOME/daemon.log; step ws1-noop-counted inws ws1 build; opstats
grep -A30 "== opstats ws1 noop" $AIVS_HOME/daemon.log | grep -E "opstat (lookup|getattr|open|read|readdir) " | sed 's/^/   /' | tee -a $R
# jj st: after a no-op build (dirty set = whatever the build rewrote), then steady state, then full scans.
step ws1-noop-before-jjst inws ws1 build
jjst "dirty set, 1st after build" 1 ""
jjst "dirty set, steady" 5 ""
jjst "full scan" 5 "--config aivs.dirty-set=false"
inws ws1 "touch $M/ws/aivs-bench-new-file"
jjst "dirty set, 1 new file" 1 ""
inws ws1 "rm $M/ws/aivs-bench-new-file"
jjst "dirty set, file removed" 1 ""
inws ws1 "touch $M/ws/aivs-bench-new-file"
jjst "full scan, 1 new file" 1 "--config aivs.dirty-set=false"
inws ws1 "rm $M/ws/aivs-bench-new-file"
jjst "full scan, file removed" 1 "--config aivs.dirty-set=false"
meas P3-3ws-edited-rebuilt
gitmeta P3; gitst P3
step gc jjr aivs gc --full
meas P4-after-gc
step verify jjr aivs verify
tail -12 $L/$ARM-verify.log | sed 's/^/   verify: /' | tee -a $R
echo "   mode: $MODE ($(jjr workspace run ws1 --mode $MODE -- sh -c 'echo $AIVS_MODE'))" | tee -a $R
if [ $COLOC = 1 ]; then
  # native git worktree of the same commit, for comparison (created after the disk measurements, then removed)
  t=$(date +%s%N); git -C $Bd/base worktree add -q --detach $Bd/native HEAD; echo "   native git worktree add: $(ms $t) ms, $(du -s -B1 $Bd/native | cut -f1) B" | tee -a $R
  (cd $Bd/native && for k in $(seq 7); do t=$(date +%s%N); git status --porcelain > /dev/null; echo -n "$(( ($(date +%s%N) - t) / 1000 )) "; done) | sed 's/^/   git status us [native worktree]: /' | tee -a $R; echo | tee -a $R
  git -C $Bd/base worktree remove --force $Bd/native
  echo "   git worktree list: $(git -C $Bd/base worktree list | wc -l) entries" | tee -a $R
fi
jjr aivs du --paths ws1 > $L/$ARM-paths-ws1.tsv 2>&1
jjr aivs du --paths ws3 > $L/$ARM-paths-ws3.tsv 2>&1
cp $AIVS_HOME/daemon.log $L/$ARM-daemon.log
jjr aivs umount
echo "done" | tee -a $R
