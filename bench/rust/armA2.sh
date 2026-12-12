#!/bin/bash
# Arm A2: clean main clone + 3 git worktrees, each with its own default target/ (cold build, edit, rebuild).
source $HOME/aivs/bench/rust/env.sh
set -uo pipefail
A=$B/a2; L=$B/logs; R=$L/armA2.txt; mkdir -p $L
meas() { sync; echo "[$1] physical(du -s -B1 a2/ = .git + main + worktrees incl. target/): $(du -s -B1 $A | cut -f1)" | tee -a $R
  for d in $A/main $A/ws*; do [ -d $d ] && echo "   $(basename $d): disk $(du -s -B1 --exclude=.git $d | cut -f1)  target(disk) $(du -s -B1 $d/target 2>/dev/null | cut -f1)" | tee -a $R; done
  echo "   main/.git(disk): $(du -s -B1 $A/main/.git | cut -f1)" | tee -a $R; }
step() { local name=$1; shift; local t=$(date +%s%N); "$@" > $L/A2-$name.log 2>&1; local rc=$?; echo "   $name: rc=$rc $(ms $t) ms  units=$(units $L/A2-$name.log)" | tee -a $R; }
: > $R
meas P0-clean-main-checkout
for i in 1 2 3; do
  cd $A/main; step ws$i-create git worktree add --detach $A/ws$i $COMMIT
  cd $A/ws$i; step ws$i-build build
  [ $i = 1 ] && meas P1-ws1-ready
done
meas P2-3ws-ready
for i in 1 2 3; do cd $A/ws$i; edit $i; git diff --stat | tail -1 | tee -a $R; done
for i in 1 2 3; do cd $A/ws$i; step ws$i-rebuild build; step ws$i-noop build; done
meas P3-3ws-edited-rebuilt
