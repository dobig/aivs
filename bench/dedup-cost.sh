#!/bin/bash
# Cost of one `jj aivs dedup` pass, two aivs binaries side by side (e.g. before and after the dedup
# safeguards): N duplicate files of mixed sizes in two workspaces, one pass replacing them all.
# Reports wall time, CPU time (user+sys), files/s and MB/s per binary, and what is left in the
# quarantine (new binary: the replaced copies wait for their grace period).
#   bench/dedup-cost.sh OLD_BIN NEW_BIN [workdir] [rounds]      (workdir on APFS)
#   FILES=2000 (default), SIZES="4096 65536 1048576 16777216" (cycled)
set -uo pipefail
OLD=$1; NEW=$2; B=${3:-/tmp/aivs-bench-dedup-cost}; ROUNDS=${4:-3}
FILES=${FILES:-2000}; SIZES=${SIZES:-4096 16384 65536 262144 1048576 16777216}
rm -rf "$B"; mkdir -p "$B"; B=$(cd "$B" && pwd -P)
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[aivs.auto]\ndedup = false\nwarm = false\n' > "$B/jjconfig.toml"
export JJ_CONFIG=$B/jjconfig.toml AIVS_AGENT=0
unset AIVS_DEDUP_TEST_HOOK
python3 - "$B/data" "$FILES" $SIZES <<'EOF'
import os, sys
d, n, sizes = sys.argv[1], int(sys.argv[2]), [int(x) for x in sys.argv[3:]]
os.makedirs(d, exist_ok=True)
for i in range(n):
    with open(os.path.join(d, "f%05d.bin" % i), "wb") as f:
        f.write(os.urandom(sizes[i % len(sizes)]))
EOF
total=$(du -sk "$B/data" | awk '{print $1}')
echo "data: $FILES files, $((total / 1024)) MiB (sizes cycled: $SIZES); $(sysctl -n hw.ncpu) CPUs, load $(sysctl -n vm.loadavg | awk '{print $2}')"
setup() { # <bin> <dir>: a reflink repo with workspaces a1 a2 holding identical copies of data/
  local bin=$1 R=$2
  mkdir -p "$R/bin"; ln -sf "$bin" "$R/bin/jj"
  (cd "$R" && git init -q && echo x > x && git add x && git -c user.name=t -c user.email=t@t commit -qm i \
    && PATH=$R/bin:$PATH jj git init --colocate >/dev/null 2>&1 && PATH=$R/bin:$PATH jj aivs init --backend reflink >/dev/null 2>&1 \
    && PATH=$R/bin:$PATH jj workspace add a1 >/dev/null 2>&1 && PATH=$R/bin:$PATH jj workspace add a2 >/dev/null 2>&1)
  for w in a1 a2; do cp -R "$B/data" "$R/.jj/aivs/workspaces/$w/data"; done
  # Hash once (dry run), so the timed pass measures replacing, not hashing.
  (cd "$R" && PATH=$R/bin:$PATH jj aivs dedup --dry-run --quiet-period 0 >/dev/null 2>&1)
  sync; sleep 2
}
for r in $(seq "$ROUNDS"); do
  for which in old new; do
    bin=$OLD; [ $which = new ] && bin=$NEW
    R=$B/$which-$r; setup "$bin" "$R"
    /usr/bin/time -p -o "$B/time.txt" env PATH="$R/bin:$PATH" sh -c "cd '$R' && jj aivs dedup --quiet-period 0 --json > '$B/out.json'"
    read -r wall user sys < <(awk '/^real/{r=$2} /^user/{u=$2} /^sys/{s=$2} END{print r, u, s}' "$B/time.txt")
    python3 - "$B/out.json" "$which" "$r" "$wall" "$user" "$sys" "$total" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1])); which, r = sys.argv[2], sys.argv[3]
wall, user, sys_, kib = float(sys.argv[4]), float(sys.argv[5]), float(sys.argv[6]), int(sys.argv[7])
q = d.get("quarantine", {})
print("%s round %s: replaced %d in %.2f s wall (pass %d ms), cpu %.2f s; %.0f files/s, %.0f MB/s; quarantine %d files, %.0f MiB; swapped back %d; safeguards %s"
      % (which, r, d["replaced"], wall, d["ms"], user + sys_, d["replaced"] / max(wall, 1e-3), kib / 1024 / max(wall, 1e-3),
         q.get("files", 0), q.get("bytes", 0) / 2**20, d.get("swapped_back", 0), d.get("safety_ms", "-")))
EOF
    rm -rf "$R"
  done
done
rm -rf "$B"
