#!/bin/bash
# Arm B2x (supplementary: B2 up to P2, then du + gc at P2): CLEAN jj base (no target/), imported as 'rclean'; each workspace cold-builds. 3 aivs workspaces on one FUSE mount.
source $HOME/aivs/bench/rust/env.sh
set -uo pipefail
export AIVS_HOME=$B/b2x/home
Bd=$B/b2x; M=$Bd/mnt; L=$B/logs; R=$L/armB2x.txt; mkdir -p $L
drain() { for k in $(seq 1 240); do n=$(find $AIVS_HOME/store/tmp -type f 2>/dev/null | wc -l); [ "$n" = 0 ] && return; sleep 0.5; done; echo "   WARN uppers not drained: $n" | tee -a $R; }
meas() { python3 -c "import os,sys; os.setxattr(sys.argv[1], 'user.aivs.flush', b'1')" $M 2>/dev/null; drain; sync; echo "[$1] physical(du -x -s -B1 b2x/ = aivs home + base(.jj + native files)): $(du -x -s -B1 $Bd | cut -f1)" | tee -a $R
  echo "   aivs store/objects: $(du -s -B1 $AIVS_HOME/store/objects | cut -f1)  aivs tmp: $(du -s -B1 $AIVS_HOME/store/tmp | cut -f1)  bases json: $(du -s -B1 $AIVS_HOME/bases | cut -f1)  ws json: $(du -s -B1 $AIVS_HOME/ws 2>/dev/null | cut -f1)" | tee -a $R
  echo "   base/.jj: $(du -s -B1 $Bd/base/.jj | cut -f1)  base native files(excl .jj): $(du -s -B1 --exclude=.jj $Bd/base | cut -f1)" | tee -a $R
  for d in $M/ws*; do [ -d $d ] && echo "   apparent $(basename $d) (through mount): $(du -sb $d | cut -f1)" | tee -a $R; done; }
step() { local name=$1; shift; local t=$(date +%s%N); "$@" > $L/B2x-$name.log 2>&1; local rc=$?; echo "   $name: rc=$rc $(ms $t) ms  units=$(units $L/B2x-$name.log)" | tee -a $R; }
: > $R
mountpoint -q $M || { mkdir -p $M; $AIVS mount $M > $L/B2x-daemon.log 2>&1 & until mountpoint -q $M; do sleep 0.05; done; }
meas P0-base-ready-and-imported
for i in 1 2 3; do
  step ws$i-create $AIVS new ws$i --mnt $M --base rclean --jj-repo $Bd/base
  cd $M/ws$i
  step ws$i-jjst jj st
  step ws$i-build build
  [ $i = 1 ] && meas P1-ws1-ready
done
meas P2-3ws-ready
echo "### aivs du (P2)" >> $R; $AIVS du --mnt $M >> $R 2>&1
python3 $HOME/aivs/bench/rust/analyze.py $AIVS_HOME >> $R 2>&1
echo "### gc at P2: $($AIVS gc --mnt $M)" | tee -a $R
meas P2-after-gc
$AIVS du --mnt $M | tail -4 | tee -a $R
cd /; fusermount3 -u $M
