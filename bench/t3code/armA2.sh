#!/bin/bash
# Arm A2: CLEAN main checkout (cloned, no install/build) + 3 git worktrees, per-worktree install.
source $HOME/aivs-bench/t3/env.sh
set -uo pipefail
A=$B/a2; L=$B/logs; R=$L/armA2.txt
build() { pnpm exec vp run --filter "./apps/*" --filter "!@t3tools/desktop" build; }
meas() { sync; echo "[$1] physical(du -s -B1 a/ = .git + main + worktrees + pnpm store): $(du -s -B1 $A | cut -f1)" | tee -a $R
  for d in $A/main $A/ws*; do [ -d $d ] && echo "   apparent $(basename $d): $(du -sb --apparent-size --exclude=.git $d | cut -f1)  " | tee -a $R; done
  echo "   pnpm-store(disk): $(du -s -B1 $A/pnpm-store 2>/dev/null | cut -f1)  main/.git(disk): $(du -s -B1 $A/main/.git | cut -f1)" | tee -a $R; }
step() { local name=$1; shift; local t=$(date +%s%N); "$@" > $L/A2-$name.log 2>&1; local rc=$?; echo "   $name: rc=$rc $(ms $t) ms" | tee -a $R; }
: > $R
meas P0-clean-main-checkout
for i in 1 2 3; do
  cd $A/main; step ws$i-create git worktree add --detach $A/ws$i $COMMIT
  cd $A/ws$i
  step ws$i-install pnpm install --frozen-lockfile --store-dir $A/pnpm-store
  step ws$i-typecheck pnpm typecheck
  step ws$i-build build
  [ $i = 1 ] && meas P1-ws1-ready
done
meas P2-3ws-ready
cd $A/ws1 && sed -i 's/GUEST_NAME_MAX_LENGTH = 40;/GUEST_NAME_MAX_LENGTH = 41;/' packages/contracts/src/guestShare.ts
cd $A/ws2 && sed -i 's/DEFAULT_PORT = 3773;/DEFAULT_PORT = 3774;/' apps/server/src/config.ts
cd $A/ws3 && sed -i 's/THREAD_SEARCH_QUERY_MAX_LENGTH = 200;/THREAD_SEARCH_QUERY_MAX_LENGTH = 201;/' packages/contracts/src/threadSearch.ts
for i in 1 2 3; do cd $A/ws$i; git diff --stat | tail -1 | tee -a $R
  step ws$i-retypecheck pnpm typecheck
  step ws$i-rebuild build
done
meas P3-3ws-edited-rebuilt
