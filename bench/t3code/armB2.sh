#!/bin/bash
# Arm B2: CLEAN jj base (no node_modules/build; imported as base 't3clean'), per-workspace install, + 3 aivs workspaces on one FUSE mount.
source $HOME/aivs-bench/t3/env.sh
set -uo pipefail
export AIVS_HOME=$B/b2/home
Bd=$B/b2; M=$Bd/mnt; L=$B/logs; R=$L/armB2.txt
build() { pnpm exec vp run --filter "./apps/*" --filter "!@t3tools/desktop" build; }
drain() { for k in $(seq 1 120); do n=$(find $AIVS_HOME/store/tmp -type f 2>/dev/null | wc -l); [ "$n" = 0 ] && return; sleep 0.5; done; echo "   WARN uppers not drained: $n" | tee -a $R; }
meas() { drain; sync; echo "[$1] physical(du -x -s -B1 b2/ = aivs home incl. pnpm-store content + base(.jj + clean native files)): $(du -x -s -B1 $Bd | cut -f1)" | tee -a $R
  echo "   aivs store/objects: $(du -s -B1 $AIVS_HOME/store/objects | cut -f1)  aivs tmp: $(du -s -B1 $AIVS_HOME/store/tmp | cut -f1)  bases+ws json: $(du -scB1 $AIVS_HOME/bases $AIVS_HOME/ws 2>/dev/null | tail -1 | cut -f1)" | tee -a $R
  echo "   base/.jj: $(du -s -B1 $Bd/base/.jj | cut -f1)  base native files(excl .jj): $(du -s -B1 --exclude=.jj $Bd/base | cut -f1)  pnpm-store(apparent, inside mount => content is in the CAS): $(du -sb $M/pnpm-store | cut -f1)" | tee -a $R
  for d in $M/ws*; do [ -d $d ] && echo "   apparent $(basename $d) (through mount): $(du -sb $d | cut -f1)" | tee -a $R; done; }
step() { local name=$1; shift; local t=$(date +%s%N); "$@" > $L/B2-$name.log 2>&1; local rc=$?; echo "   $name: rc=$rc $(ms $t) ms" | tee -a $R; }
: > $R
mountpoint -q $M || { $AIVS mount $M > $L/B2-daemon.log 2>&1 & until mountpoint -q $M; do sleep 0.05; done; }
meas P0-base-ready-and-imported
for i in 1 2 3; do
  step ws$i-create $AIVS new ws$i --mnt $M --base t3clean --jj-repo $Bd/base
  cd $M/ws$i
  step ws$i-jjst jj st
  step ws$i-install pnpm install --frozen-lockfile --store-dir $M/pnpm-store
  step ws$i-typecheck pnpm typecheck
  step ws$i-build build
  [ $i = 1 ] && meas P1-ws1-ready
done
meas P2-3ws-ready
cd $M/ws1 && sed -i 's/GUEST_NAME_MAX_LENGTH = 40;/GUEST_NAME_MAX_LENGTH = 41;/' packages/contracts/src/guestShare.ts
cd $M/ws2 && sed -i 's/DEFAULT_PORT = 3773;/DEFAULT_PORT = 3774;/' apps/server/src/config.ts
cd $M/ws3 && sed -i 's/THREAD_SEARCH_QUERY_MAX_LENGTH = 200;/THREAD_SEARCH_QUERY_MAX_LENGTH = 201;/' packages/contracts/src/threadSearch.ts
for i in 1 2 3; do cd $M/ws$i; jj diff --stat | tail -1 | tee -a $R
  step ws$i-retypecheck pnpm typecheck
  step ws$i-rebuild build
done
meas P3-3ws-edited-rebuilt
