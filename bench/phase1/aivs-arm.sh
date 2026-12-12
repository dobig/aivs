#!/bin/bash
# Phase-1 aivs arm:  bench/phase1/aivs-arm.sh <rust|t3code> <B2|B> [pid|ns]
#   mode pid (default): `aivs run` uses the phase-1 pid-resolving stable path.
#   mode ns: `aivs run --mode ns` (user+mount namespace, <mnt>/wsN bind-mounted on <mnt>/ws); it needs the binary
#            the AppArmor userns profile is attached to, so the whole arm uses $HOME/.local/bin/aivs.
#   B2: clean jj base imported with --move (no native copy); every workspace builds cold at the stable path.
#   B : same clean base; a throwaway 'prep' workspace builds once at the stable path, is frozen with
#       `aivs snapshot` into base 'built', and removed; ws1..3 inherit its outputs.
# Every build/edit runs via `aivs run wsN -- ...`, i.e. at the stable path <mnt>/ws (same absolute path in all ws).
# Physical = du -x -s -B1 over the arm dir (store + jj repo + JSON; the mount itself is excluded by -x).
set -uo pipefail
P=$1; ARM0=$2; MODE=${3:-pid}
HOOKS=$HOME/aivs/bench/phase1/$P.sh
source $HOOKS
if [ $MODE = ns ]; then AIVS=$HOME/.local/bin/aivs; ARM=$ARM0-ns; else ARM=$ARM0; fi
cmp -s $AIVS $HOME/aivs/target/release/aivs || { echo "$AIVS is not the current build" >&2; exit 1; }
BB=$HOME/aivs-bench/p1/$P
Bd=$BB/$ARM; M=$Bd/mnt; L=$BB/logs; R=$L/$ARM.txt; mkdir -p $L
export AIVS_HOME=$Bd/home
rm -rf $Bd; mkdir -p $Bd; : > $R
ms() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }
units() { grep -c '^ *Compiling' "$1" 2>/dev/null || true; }
inws() { local w=$1; shift; $AIVS run $w --mnt $M --mode $MODE -- bash -c "source $HOOKS; $*"; }
opstats() { python3 -c "import os,sys; os.setxattr(sys.argv[1], 'user.aivs.stats', b'1')" $M; }
step() { local name=$1; shift; local t=$(date +%s%N); "$@" > $L/$ARM-$name.log 2>&1; local rc=$?
  echo "   $name: rc=$rc $(ms $t) ms  units=$(units $L/$ARM-$name.log)" | tee -a $R; }
meas() { python3 -c "import os,sys; os.setxattr(sys.argv[1], 'user.aivs.flush', b'1')" $M 2>/dev/null; sync
  echo "[$1] physical(du -x -s -B1 $ARM/): $(du -x -s -B1 $Bd | cut -f1)" | tee -a $R
  echo "   store: $(du -s -B1 $AIVS_HOME/store | cut -f1) (objects $(du -s -B1 $AIVS_HOME/store/objects 2>/dev/null | cut -f1), packs $(du -s -B1 $AIVS_HOME/store/packs 2>/dev/null | cut -f1), tmp $(du -s -B1 $AIVS_HOME/store/tmp 2>/dev/null | cut -f1))  bases: $(du -s -B1 $AIVS_HOME/bases | cut -f1)  ws hdr: $(du -s -B1 $AIVS_HOME/ws 2>/dev/null | cut -f1)  base dir (.jj only): $(du -s -B1 $Bd/base | cut -f1)" | tee -a $R
  $AIVS du --mnt $M > $L/$ARM-du-$1.txt 2>&1; grep -E "exclusive bytes|^ws|^pnpm|^prep" $L/$ARM-du-$1.txt | sed 's/^/   du: /' | tee -a $R; }

step clone jj git clone --no-colocate $SRC $Bd/base
step import $AIVS import clean $Bd/base --jj --move
mkdir -p $M; : > $L/$ARM-daemon.log; $AIVS mount $M >> $L/$ARM-daemon.log 2>&1 &
until mountpoint -q $M; do sleep 0.05; done
BASE=clean
if [ $ARM0 = B ]; then
  step prep-create $AIVS new prep --mnt $M --base clean --jj-repo $Bd/base
  for s in $PREP_STEPS; do step prep-$s inws prep $s; done
  step prep-snapshot $AIVS snapshot prep built --mnt $M
  step prep-rm $AIVS rm prep --mnt $M --jj-repo $Bd/base
  BASE=built
fi
meas P0-base-ready
for i in 1 2 3; do
  step ws$i-create $AIVS new ws$i --mnt $M --base $BASE --jj-repo $Bd/base
  step ws$i-jjst inws ws$i jj st
  for s in $READY_STEPS; do step ws$i-$s inws ws$i $s; done
  [ $i = 1 ] && meas P1-ws1-ready
done
meas P2-3ws-ready
# Acceptance: outputs built independently in each workspace are byte-identical (hash every output file).
if [ $P = rust ]; then OUT=target/debug; else OUT="apps/server/dist apps/web/dist"; fi
for i in 1 2 3; do inws ws$i "cd $M/ws && find $OUT -type f -not -path '*/incremental/*' -print0 | sort -z | xargs -0 sha256sum" > $L/$ARM-out-ws$i.sha; done
echo "   outputs ($OUT, excl. incremental/): $(wc -l < $L/$ARM-out-ws1.sha) files; differing ws1 vs ws2: $(diff $L/$ARM-out-ws1.sha $L/$ARM-out-ws2.sha | grep -c '^<'), ws1 vs ws3: $(diff $L/$ARM-out-ws1.sha $L/$ARM-out-ws3.sha | grep -c '^<')" | tee -a $R
for i in 1 2 3; do inws ws$i edit $i; inws ws$i "jj diff --stat | tail -1" | tee -a $R; done
for i in 1 2 3; do for s in $AFTER_EDIT_STEPS; do step ws$i-${s#*:} inws ws$i ${s%%:*}; done; done
# FUSE requests for one extra no-op step in ws1 (dumped by the daemon to its log)
opstats; echo "== opstats ws1 noop" >> $L/$ARM-daemon.log; step ws1-noop-counted inws ws1 build; opstats
grep -A30 "== opstats ws1 noop" $L/$ARM-daemon.log | grep -E "opstat (lookup|getattr|open|read|readdir) " | sed 's/^/   /' | tee -a $R
meas P3-3ws-edited-rebuilt
step gc $AIVS gc --mnt $M --full
meas P4-after-gc
step verify $AIVS verify --mnt $M
tail -12 $L/$ARM-verify.log | sed 's/^/   verify: /' | tee -a $R
echo "   mode: $MODE ($($AIVS run ws1 --mnt $M --mode $MODE -- sh -c 'echo $AIVS_MODE'))" | tee -a $R
$AIVS du --mnt $M --paths ws1 > $L/$ARM-paths-ws1.tsv 2>&1
$AIVS du --mnt $M --paths ws3 > $L/$ARM-paths-ws3.tsv 2>&1
fusermount3 -u $M; wait
echo "done" | tee -a $R
