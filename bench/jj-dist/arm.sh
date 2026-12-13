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
BB=$HOME/aivs-bench/jj-dist/$P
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

step clone $JJ git clone --no-colocate $SRC $Bd/base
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
  for s in $READY_STEPS; do step ws$i-$s inws ws$i $s; done
  [ $i = 1 ] && meas P1-ws1-ready
done
meas P2-3ws-ready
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
step gc jjr aivs gc --full
meas P4-after-gc
step verify jjr aivs verify
tail -12 $L/$ARM-verify.log | sed 's/^/   verify: /' | tee -a $R
echo "   mode: $MODE ($(jjr workspace run ws1 --mode $MODE -- sh -c 'echo $AIVS_MODE'))" | tee -a $R
jjr aivs du --paths ws1 > $L/$ARM-paths-ws1.tsv 2>&1
jjr aivs du --paths ws3 > $L/$ARM-paths-ws3.tsv 2>&1
cp $AIVS_HOME/daemon.log $L/$ARM-daemon.log
jjr aivs umount
echo "done" | tee -a $R
