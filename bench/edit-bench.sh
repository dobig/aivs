#!/bin/bash
# usage: edit-bench.sh <dir> <label>   -- two consecutive edits to jj-lib and one to jj-cli, timing cargo build
source $HOME/aivs-bench/env.sh
cd "$1" || exit 1
t() { local s=$(date +%s.%N); cargo build -q 2>/dev/null; local e=$(date +%s.%N); printf "%s %-28s %6.2f s\n" "$2" "$1" "$(echo "$e - $s" | bc)"; }
cargo build -q 2>/dev/null
t "noop" "$2"
echo "/// probe
pub fn aivs_probe_lib_$RANDOM() -> u32 { 1 }" >> lib/src/lib.rs
t "edit1 jj-lib" "$2"
echo "/// probe
pub fn aivs_probe_lib_$RANDOM() -> u32 { 2 }" >> lib/src/lib.rs
t "edit2 jj-lib" "$2"
echo "/// probe
pub fn aivs_probe_cli_$RANDOM() -> u32 { 3 }" >> cli/src/commands/status.rs
t "edit3 jj-cli" "$2"
t "noop after" "$2"
