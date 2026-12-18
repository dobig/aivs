#!/usr/bin/env bash
# FSKit spike driver: build pt_ll, mount it with macFUSE's FSKit backend, run functional checks
# and timings against native APFS. Usage: bench/fskit-spike/run.sh [workdir]
# Needs: macFUSE >= 5.4 with its FSKit module enabled (System Settings > General > Login Items &
# Extensions > By Category > File System Extensions > macFUSE). No sudo.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
w=${1:-$(mktemp -d /tmp/fskit-spike.XXXXXX)}
mkdir -p "$w/src" "$w/mnt"
w=$(cd "$w" && pwd -P)  # /tmp -> /private/tmp: mount(8) prints the real path
clang -O2 -Wall -I/usr/local/include/fuse3 "$here/pt_ll.c" -L/usr/local/lib -lfuse3 -lpthread -o "$w/pt_ll" || exit 1
swiftc -O "$here/fskit_modules.swift" -o "$w/fskit_modules" 2>/dev/null && { echo "== FSKit modules known to fskitd:"; "$w/fskit_modules"; }
echo hello > "$w/src/hello.txt"
PT_LOG_CTX=1 "$w/pt_ll" "$w/src" "$w/mnt" -o "backend=fskit,volname=ptll${PT_OPTS:+,$PT_OPTS}" > "$w/pt.log" 2>&1 &
pid=$!
for _ in $(seq 50); do mount | grep -q " on $w/mnt " && break; kill -0 $pid 2>/dev/null || break; sleep 0.2; done
cat "$w/pt.log"
if ! mount | grep " on $w/mnt "; then echo "MOUNT FAILED"; kill $pid 2>/dev/null; exit 1; fi
m=$w/mnt
chk() { local d=$1; shift; if "$@" >/dev/null 2>&1; then echo "ok   $d"; else echo "FAIL $d"; fi; }
echo "== functional"
chk ls            ls -la "$m"
chk read          grep -q hello "$m/hello.txt"
chk create+write  sh -c "echo data > '$m/a.txt' && grep -q data '$w/src/a.txt'"
chk append        sh -c "echo more >> '$m/a.txt' && [ \$(wc -l < '$m/a.txt') = 2 ]"
chk rename        mv "$m/a.txt" "$m/b.txt"
chk rename-excl   sh -c "! mv -n '$m/b.txt' '$m/hello.txt' || [ -e '$m/b.txt' ]"
chk mkdir         mkdir "$m/d"
chk symlink       sh -c "ln -s ../b.txt '$m/d/l' && [ \"\$(readlink '$m/d/l')\" = ../b.txt ] && grep -q data '$m/d/l'"
chk hardlink      sh -c "ln '$m/b.txt' '$m/h.txt' && [ \$(stat -f %l '$m/b.txt') = 2 ]"
chk chmod         sh -c "chmod 600 '$m/b.txt' && [ \$(stat -f %Lp '$w/src/b.txt') = 600 ]"
chk utimes        sh -c "touch -t 200001010000 '$m/b.txt' && [ \$(stat -f %m '$m/b.txt') = \$(date -j -f %Y%m%d%H%M 200001010000 +%s) ]"
chk truncate      sh -c ": > '$m/h.txt' && [ ! -s '$m/b.txt' ]"
chk xattr-set     xattr -w user.k v "$m/hello.txt"
chk xattr-get     sh -c "[ \"\$(xattr -p user.k '$m/hello.txt')\" = v ]"
chk xattr-rm      xattr -d user.k "$m/hello.txt"
chk mmap-read     python3 -I -c "import mmap,sys;f=open(sys.argv[1],'rb');assert mmap.mmap(f.fileno(),0,prot=mmap.PROT_READ)[:5]==b'hello'" "$m/hello.txt"
chk unlink        rm "$m/h.txt" "$m/d/l"
chk rmdir         rmdir "$m/d"
chk external-change sh -c "echo ext > '$w/src/ext.txt'; sleep 1.2; grep -q ext '$m/ext.txt'"
kill -USR1 $pid; sleep 0.5; grep notify "$w/pt.log"
echo "== caller ids seen by the filesystem (this shell: uid=$(id -u) pid=$$)"
grep '\[ctx\]' "$w/pt.log" | sort | uniq -c | sort -rn | head -5

echo "== perf (uptime: $(uptime))"
t() { local s; s=$(perl -MTime::HiRes=time -e 'print time'); "$@" >/dev/null 2>&1; perl -MTime::HiRes=time -e "printf '%.2fs', time-$s"; }
mk() { mkdir -p "$1/tree"; for i in $(seq 0 99); do mkdir -p "$1/tree/d$i"; for j in $(seq 0 99); do printf "%d\n" $j > "$1/tree/d$i/f$j"; done; done; }
apfs=$w/apfs; mkdir -p "$apfs"
for tgt in "$apfs" "$m"; do
  echo "-- $tgt"
  echo "  create 10k small files: $(t mk "$tgt")"
  echo "  stat walk 10k (find -type f | wc): $(t find "$tgt/tree" -type f -ls)"
  echo "  read 10k small files: $(t sh -c "cat '$tgt'/tree/*/* > /dev/null")"
  echo "  write 1GiB seq: $(t dd if=/dev/zero of="$tgt/big" bs=1m count=1024)"
  purge 2>/dev/null
  echo "  read 1GiB seq: $(t dd if="$tgt/big" of=/dev/null bs=1m)"
  rm -f "$tgt/big"
  echo "  rm 10k: $(t rm -rf "$tgt/tree")"
done
umount "$m" || diskutil unmount force "$m"
wait $pid
echo "workdir: $w"
