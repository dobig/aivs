#!/bin/bash
# Arm A3: clean main clone + 3 git worktrees sharing ONE CARGO_TARGET_DIR.
source $HOME/aivs/bench/rust/env.sh
set -uo pipefail
A=$B/a3; L=$B/logs; R=$L/armA3.txt; mkdir -p $L
export CARGO_TARGET_DIR=$A/target
meas() { sync; echo "[$1] physical(du -s -B1 a3/ = .git + main + worktrees + shared target): $(du -s -B1 $A | cut -f1)  shared target: $(du -s -B1 $A/target 2>/dev/null | cut -f1)" | tee -a $R; }
step() { local name=$1; shift; local t=$(date +%s%N); "$@" > $L/A3-$name.log 2>&1; local rc=$?; echo "   $name: rc=$rc $(ms $t) ms  units=$(units $L/A3-$name.log)" | tee -a $R; }
: > $R
meas P0-clean-main-checkout
for i in 1 2 3; do
  cd $A/main; step ws$i-create git worktree add --detach $A/ws$i $COMMIT
  cd $A/ws$i; step ws$i-build build
  [ $i = 1 ] && meas P1-ws1-ready
done
meas P2-3ws-ready
for i in 1 2 3; do cd $A/ws$i; edit $i; done
for i in 1 2 3; do cd $A/ws$i; step ws$i-rebuild build; done
echo "   -- after all 3 rebuilt, build each again (does switching worktree rebuild?)" | tee -a $R
for i in 1 2 3; do cd $A/ws$i; step ws$i-rebuild2 build; done
meas P3-3ws-edited-rebuilt
echo "   -- lock contention: 3 rebuilds in parallel (ws1..3 each touch their edited file)" | tee -a $R
for i in 1 2 3; do touch $A/ws$i/crates/*/src/lib.rs; done
t=$(date +%s%N); for i in 1 2 3; do (cd $A/ws$i; s=$(date +%s%N); build > $L/A3-par$i.log 2>&1; echo "   par ws$i: rc=$? $(ms $s) ms blocked=$(grep -c 'Blocking waiting' $L/A3-par$i.log) units=$(units $L/A3-par$i.log)" | tee -a $R) & done; wait
echo "   par total: $(ms $t) ms" | tee -a $R
