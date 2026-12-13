#!/bin/bash
# Item 2 (FUSE caching) micro-benchmark: an aivs workspace (ns mode) vs a native worktree of the same
# commit, in one colocated jj repo.
#   bench/hardening/fsbench.sh <t3code|rust> setup          # once: clone, base `built`, ws1, native
#   bench/hardening/fsbench.sh <t3code|rust> measure LABEL  # restart the daemon with ~/.local/bin/aivs, measure
# setup: `jj git clone --colocate`, `jj aivs init --move`, prep workspace runs PREP_STEPS (install/build),
# `jj aivs snapshot prep built`, forget prep, `jj workspace add ws1 --base built`; native = `jj workspace
# add --plain` (a jj workspace + git worktree on ext4) where PREP_STEPS run too.
# measure: inside ws1 (`jj workspace run ws1 --mode ns`, timings taken in the workspace's shell) and in
# native: git status, git status -uno, jj st (steady), builds. Results: $BB/LABEL.txt.
set -uo pipefail
P=$1; WHAT=$2; LABEL=${3:-run}
HOOKS=$HOME/aivs/bench/phase1/$P.sh
source $HOOKS
AIVS=$HOME/.local/bin/aivs
BB=$HOME/aivs-bench/fs/$P; M=$BB/mnt
export AIVS_HOME=$BB/home XDG_CONFIG_HOME=$BB/xdg JJ_CONFIG=$BB/xdg/jj-config.toml AIVS_MNT=$BB
mkdir -p $BB/bin $BB/xdg; ln -sfn $AIVS $BB/bin/jj
printf '[ui]\npaginate = "never"\ncolor = "never"\n' > $JJ_CONFIG
export PATH=$BB/bin:$PATH
jjr() { jj -R $BB/base "$@"; }
inws() { jjr workspace run ws1 --mode ns -- bash -c "source $HOOKS; export PATH=$BB/bin:\$PATH AIVS_MNT=$BB; cd $M/ws; $*"; }
innat() { (cd $BB/native && bash -c "source $HOOKS; export PATH=$BB/bin:\$PATH AIVS_MNT=$BB; $*"); }
# times (ms, 1 decimal) of N runs of a command, printed space-separated, then the median
T='tm() { local n=$1; shift; local a=(); for k in $(seq $n); do local t=$(date +%s%N); "$@" > /dev/null 2>&1; a+=($(( ($(date +%s%N) - t) / 100000 ))); done; local s=($(printf "%s\n" "${a[@]}" | sort -n)); echo "$(for x in ${a[@]}; do printf "%d.%d " $((x/10)) $((x%10)); done)| median $((${s[$((n/2))]}/10)).$((${s[$((n/2))]}%10))"; }'

if [ $WHAT = setup-native ]; then
  jjr workspace forget native > /dev/null 2>&1; rm -rf $BB/native
  jjr workspace add --plain --sparse-patterns full $BB/native > /dev/null || exit 1
  for s in $PREP_STEPS; do innat $s > $BB/native-$s.log 2>&1 || { echo "native $s failed"; exit 1; }; done
  echo "native done"; exit 0
fi
if [ $WHAT = setup ]; then
  rm -rf $BB/base $BB/home $BB/native $BB/pnpm-store
  jj git clone --colocate $SRC $BB/base > /dev/null 2>&1 || exit 1
  jjr aivs init --move --home $AIVS_HOME --mnt $M > /dev/null || exit 1
  jjr workspace add prep > /dev/null || exit 1
  for s in $PREP_STEPS; do jjr workspace run prep --mode ns -- bash -c "source $HOOKS; export AIVS_MNT=$BB; $s" > $BB/prep-$s.log 2>&1 || { echo "prep $s failed"; exit 1; }; done
  jjr aivs snapshot prep built && jjr workspace forget prep
  jjr workspace add ws1 --base built > /dev/null || exit 1
  jjr workspace add --plain --sparse-patterns full $BB/native > /dev/null || exit 1
  for s in $PREP_STEPS; do innat $s > $BB/native-$s.log 2>&1 || { echo "native $s failed"; exit 1; }; done
  echo "setup done"; exit 0
fi

R=$BB/$LABEL.txt; : > $R
jjr aivs umount > /dev/null 2>&1; sleep 0.5
jjr st > /dev/null  # auto-starts the daemon with the current binary
echo "== $P $LABEL ($(date -Is), binary $(sha256sum $AIVS | cut -c1-12))" | tee -a $R
opstats() { python3 -c "import os,sys; os.setxattr(sys.argv[1], 'user.aivs.stats', b'1')" $M; }
for where in ws native; do
  if [ $where = ws ]; then run=inws; else run=innat; fi
  # warm-up (fills the kernel caches as a previous command would)
  $run "git status --porcelain; git status --porcelain; jj st" > /dev/null 2>&1
  echo "[$where] git status ms:      $($run "$T; tm 11 git status --porcelain")" | tee -a $R
  echo "[$where] git status -uno ms: $($run "$T; tm 11 git status --porcelain -uno")" | tee -a $R
  echo "[$where] jj st ms:           $($run "$T; tm 11 jj st")" | tee -a $R
  if [ $P = rust ]; then
    $run build > /dev/null 2>&1
    echo "[$where] no-op build ms:     $($run "$T; tm 7 build")" | tee -a $R
    # rebuild after a one-line edit (alternating value), 5 times
    echo "[$where] rebuild ms:         $($run "$T; e() { sed -i 's/QUEUE_DEPTH: usize = 3[23];/QUEUE_DEPTH: usize = '\$1';/' crates/app-core/src/http.rs; build; }; a=(); for v in 33 32 33 32 33; do t=\$(date +%s%N); e \$v > /dev/null 2>&1; a+=(\$(( (\$(date +%s%N) - t) / 1000000 ))); done; echo \${a[@]}; sed -i 's/QUEUE_DEPTH: usize = 33;/QUEUE_DEPTH: usize = 32;/' crates/app-core/src/http.rs; build > /dev/null 2>&1")" | tee -a $R
  else
    echo "[$where] vp build ms:        $($run "$T; tm 3 build")" | tee -a $R
  fi
  if [ $where = ws ]; then
    opstats; inws "git status --porcelain" > /dev/null 2>&1; opstats
    echo "== opstats git status" >> $AIVS_HOME/daemon.log
    inws "git status --porcelain" > /dev/null 2>&1; opstats
    awk '/== opstats git status/{b=""} {b=b"\n"$0} END{print b}' $AIVS_HOME/daemon.log | grep opstat | sed 's/^/   [ws, 1 git status] /' | tee -a $R
    if [ $P = t3code ]; then
      opstats; echo "== opstats build" >> $AIVS_HOME/daemon.log; inws build > /dev/null 2>&1; opstats
      awk '/== opstats build/{b=""} {b=b"\n"$0} END{print b}' $AIVS_HOME/daemon.log | grep opstat | sed 's/^/   [ws, 1 no-op build] /' | tee -a $R
    fi
  fi
done
echo "done" | tee -a $R
