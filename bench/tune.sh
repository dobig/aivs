#!/bin/bash
# usage: tune.sh "<mount opts>"  -> restart daemon, time startup, 10x noop cargo build in ws1
source $HOME/aivs-bench/env.sh
cd $B
fusermount3 -u mnt 2>/dev/null; sleep 0.3
s=$(date +%s%N)
(nohup $A mount mnt $1 > daemon.log 2>&1 &)
until [ -d mnt/ws1 ]; do sleep 0.01; done
e=$(date +%s%N)
cd mnt/ws1; cargo build -q 2>/dev/null
ts=()
for i in $(seq 10); do s1=$(date +%s%N); cargo build -q 2>/dev/null; e1=$(date +%s%N); ts+=($(( (e1-s1)/1000000 ))); done
sorted=$(printf "%s\n" "${ts[@]}" | sort -n | tr '\n' ' ')
printf "opts=[%s] startup(11k ws)=%d ms noop ms sorted: %s\n" "$1" $(( (e-s)/1000000 )) "$sorted"
