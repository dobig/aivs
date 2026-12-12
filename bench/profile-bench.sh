#!/bin/bash
# usage: profile-bench.sh <cfg-name> [ENV=VAL ...]
source $HOME/aivs-bench/env.sh
cfg=$1; shift
for kv in "$@"; do export "$kv"; done
cd $B/jjbase && git_status=$(jj st --ignore-working-copy >/dev/null 2>&1)
s=$(date +%s.%N); cargo build -q 2>/dev/null; e=$(date +%s.%N)
printf "[%s] base rebuild %.1fs, target %s\n" "$cfg" "$(echo "$e-$s"|bc)" "$(du -sh target | cut -f1)"
jj st >/dev/null 2>&1   # refresh tree_state template
cd $B && $A import jj-$cfg jjbase --jj | sed "s/^/[$cfg] /"
$A new p-$cfg --mnt mnt --base jj-$cfg --jj-repo jjbase | sed "s/^/[$cfg] /"
cd $B/mnt/p-$cfg
excl() { $A du --mnt $B/mnt | awk -v w="p-$cfg" '$1==w {print $(NF-1)" "$NF}'; }
t() { local s=$(date +%s.%N); cargo build -q 2>/dev/null; local e=$(date +%s.%N); printf "[%s] %-14s %6.2fs  ws-exclusive=%s\n" "$cfg" "$1" "$(echo "$e-$s"|bc)" "$(excl)"; }
t noop
echo "/// probe
pub fn aivs_probe_lib_a() -> u32 { 1 }" >> lib/src/lib.rs
t "edit1 jj-lib"
echo "/// probe
pub fn aivs_probe_lib_b() -> u32 { 2 }" >> lib/src/lib.rs
t "edit2 jj-lib"
echo "/// probe
pub fn aivs_probe_cli_c() -> u32 { 3 }" >> cli/src/commands/status.rs
t "edit3 jj-cli"
