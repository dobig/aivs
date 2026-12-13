#!/bin/bash
# Item 3: jj with many aivs workspaces.  bench/hardening/scale.sh LABEL [batch] [checkpoints]
# Colocated `jj git clone` of the Rust project + `jj aivs init`, then workspaces w1..wN are created
# for real up to each checkpoint (default 10 100 1000 10000): one `jj workspace add` per workspace,
# or with `batch`, `jj workspace add w --count K` per checkpoint step. At each checkpoint:
#   repo size (.jj/repo, op_store views/operations), op count, size of the newest view,
#   `jj st` in w1 (steady), `jj new` in w1, `jj workspace add` of one more workspace, default `jj log`
#   (time + lines). Results: $BB/LABEL.txt
set -uo pipefail
LABEL=$1; MODE=${2:-single}; CPS=${3:-"10 100 1000 10000"}
source $HOME/aivs/bench/phase1/rust.sh
AIVS=${SCALE_BIN:-$HOME/.local/bin/aivs}
BB=$HOME/aivs-bench/scale/$LABEL; M=$BB/mnt; R=$BB/$LABEL.txt
for d in $(mount | awk -v p="$BB/" 'index($3,p)==1{print $3}'); do fusermount3 -uz $d; done; rm -rf $BB; mkdir -p $BB/bin $BB/xdg
export AIVS_HOME=$BB/home XDG_CONFIG_HOME=$BB/xdg JJ_CONFIG=$BB/xdg/jj-config.toml
printf '[ui]\npaginate = "never"\ncolor = "never"\n' > $JJ_CONFIG
ln -sfn $AIVS $BB/bin/jj; export PATH=$BB/bin:$PATH
jjr() { jj -R $BB/base "$@"; }
ms() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }
med() { sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }
: > $R
jj git clone --colocate $SRC $BB/base > /dev/null 2>&1 || exit 1
jjr aivs init --home $AIVS_HOME --mnt $M > /dev/null 2>&1 || exit 1
echo "== scale $LABEL mode=$MODE ($(date -Is), binary $(sha256sum $AIVS | cut -c1-12))" | tee -a $R
n=0; t_all=$(date +%s)
for cp in $CPS; do
  t=$(date +%s%N)
  if [ $MODE = batch ]; then
    jjr workspace add w --count $((cp - n)) --start $((n + 1)) > /dev/null 2> $BB/add.err || { tail -3 $BB/add.err; exit 1; }
    n=$cp
  else
    while [ $n -lt $cp ]; do n=$((n + 1)); jjr workspace add w$n > /dev/null 2> $BB/add.err || { tail -3 $BB/add.err; exit 1; }; done
  fi
  addt=$(ms $t)
  v=$BB/base/.jj/repo/op_store
  newest=$(ls -t $v/views | head -1)
  nops=$(ls $v/operations | wc -l)
  w1=$M/w1
  st=$(for k in 1 2 3 4 5; do t=$(date +%s%N); (cd $w1 && jj st > /dev/null 2>&1 || echo "jj st failed" >&2); ms $t; done | med)
  nw=$(for k in 1 2 3; do t=$(date +%s%N); (cd $w1 && jj new > /dev/null 2>&1 || echo "jj new failed" >&2); ms $t; done | med)
  wa=$(for k in 1 2 3; do t=$(date +%s%N); jjr workspace add x$cp-$k > /dev/null 2>&1 || echo "add failed" >&2; ms $t; done | med)
  lt=$(date +%s%N); ll=$(cd $w1 && jj log 2>/dev/null | wc -l); lt=$(ms $lt)
  echo "N=$cp (+3 x): created in ${addt} ms; .jj/repo $(du -sb $BB/base/.jj/repo | cut -f1) B (op_store $(du -sb $v | cut -f1): views $(du -sb $v/views | cut -f1) in $(ls $v/views | wc -l) files, newest view $(stat -c %s $v/views/$newest) B; operations $(du -sb $v/operations | cut -f1) in $nops files); git $(du -sb $BB/base/.git | cut -f1) B; jj st ${st} ms; jj new ${nw} ms; workspace add ${wa} ms; jj log ${lt} ms, ${ll} lines" | tee -a $R
  n=$((n))
done
echo "total $(( $(date +%s) - t_all )) s" | tee -a $R
# Churn (CHURN=<ops> [CHURN_MAX=<aivs.op-log.max-size>]): that many `jj describe` operations in w1,
# with the op-log size policy; reports op_store size, op count and latency (median, p99, max).
if [ -n "${CHURN:-}" ]; then
  [ -n "${CHURN_MAX:-}" ] && jjr config set --repo aivs.op-log.max-size "$CHURN_MAX"
  v=$BB/base/.jj/repo/op_store; t0=$(date +%s)
  for k in $(seq 1 $CHURN); do t=$(date +%s%N); (cd $M/w1 && jj describe -m "churn $k" > /dev/null 2>> $BB/churn.err || echo "describe failed" >&2); ms $t; done > $BB/churn.ms
  pr=$(grep -c "Pruned the operation log" $BB/churn.err)
  echo "churn: $CHURN ops (max-size ${CHURN_MAX:-default}) in $(( $(date +%s) - t0 )) s; op latency median $(med < $BB/churn.ms) ms, p99 $(sort -n $BB/churn.ms | awk '{a[NR]=$1} END {print a[int(NR*0.99)]}') ms, max $(sort -n $BB/churn.ms | tail -1) ms; $pr prunes ($(grep "Pruned" $BB/churn.err | tail -1)); op_store $(du -sb $v | cut -f1) B, views $(ls $v/views | wc -l), ops $(cd $M/w1 && jj op log --no-graph -T 'id ++ "\n"' 2>/dev/null | wc -l); jj st $(for k in 1 2 3; do t=$(date +%s%N); (cd $M/w1 && jj st > /dev/null 2>&1); ms $t; done | med) ms" | tee -a $R
fi
jjr aivs umount > /dev/null 2>&1
echo done | tee -a $R
