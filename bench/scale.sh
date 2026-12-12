#!/bin/bash
# usage: scale.sh <from> <to> [--no-jj]
source $HOME/aivs-bench/env.sh
cd $B
jjarg="--jj-repo jjbase"; [ "$3" = "--no-jj" ] && jjarg=""
pfx=s; [ "$3" = "--no-jj" ] && pfx=n
s=$(date +%s.%N)
for i in $(seq -f "%05g" $1 $2); do $A new $pfx$i --mnt mnt --base jj $jjarg >/dev/null || { echo fail $i; exit 1; }; done
e=$(date +%s.%N)
n=$(( $2 - $1 + 1 ))
echo "created $n workspaces ($pfx, jj=${jjarg:+yes}) in $(echo "$e-$s"|bc)s => $(echo "($e-$s)*1000/$n"|bc) ms/ws"
