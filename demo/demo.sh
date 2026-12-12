#!/bin/bash
# aivs phase-0 demo: N jj workspaces over one built Rust project, edits in a few, rebuilds,
# then prove that identical content is stored once and show physical vs logical growth.
#
#   AIVS_DEMO_DIR=~/aivs-demo N=50 demo/demo.sh
#
# Needs: jj, cargo, fusermount3, /dev/fuse. No root.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${AIVS_DEMO_DIR:-$HOME/aivs-demo}
N=${N:-50}
REPO=${REPO:-https://github.com/BurntSushi/ripgrep}
export AIVS_HOME=$W/home
export JJ_USER=${JJ_USER:-aivs demo} JJ_EMAIL=${JJ_EMAIL:-demo@localhost}
A=$here/target/release/aivs
MNT=$W/mnt
step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
ms() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }

(cd "$here" && cargo build --release -q)
ln -sf aivs "$here/target/release/aivs-rustc-wrapper"
WRAP=$here/target/release/aivs-rustc-wrapper
mkdir -p "$W"
if mountpoint -q "$MNT" 2>/dev/null; then fusermount3 -u "$MNT"; fi
rm -rf "$AIVS_HOME"; mkdir -p "$MNT"

step "base checkout (jj, non-colocated) + cargo build"
if [ ! -d "$W/base/.jj" ]; then jj git clone --no-colocate "$REPO" "$W/base" >/dev/null 2>&1; fi
(cd "$W/base" && cargo build -q && jj st >/dev/null)
# Re-runs: forget workspaces registered by a previous run.
stale=$(jj -R "$W/base" workspace list -T 'name ++ "\n"' | grep -v '^default$' || true)
[ -n "$stale" ] && jj -R "$W/base" workspace forget $stale
echo "base target/: $(du -sh "$W/base/target" | cut -f1)"

step "import base into the content-addressed store"
$A import demo "$W/base" --jj

step "mount (one FUSE mount, every workspace is a top-level dir)"
"$A" mount "$MNT" > "$W/daemon.log" 2>&1 &
until mountpoint -q "$MNT"; do sleep 0.05; done

step "create $N workspaces (each a real jj workspace, prebuilt target/)"
t=$(date +%s%N)
for i in $(seq -f "%03g" 1 "$N"); do $A new "ws$i" --mnt "$MNT" --base demo --jj-repo "$W/base" >/dev/null; done
echo "created $N workspaces in $(ms $t) ms"
$A verify --mnt "$MNT" | grep -E "blobs:|TOTAL|INVARIANT"

step "ws001: jj status, no-op cargo build (prebuilt target/ is fresh)"
(cd "$MNT/ws001" && jj st && t=$(date +%s%N) && cargo build -q && echo "no-op build: $(ms $t) ms")

step "edit one file in 3 workspaces (ws002 and ws003 make the SAME edit) and rebuild"
before=$(du -sb "$AIVS_HOME/store/objects" | cut -f1)
for w in ws002 ws003; do
  (cd "$MNT/$w" && echo '// same edit' >> crates/core/main.rs && t=$(date +%s%N) \
    && RUSTC_WRAPPER="$WRAP" cargo build -q 2>/dev/null && echo "$w rebuild: $(ms $t) ms")
done
(cd "$MNT/ws004" && echo '// different edit' >> crates/core/main.rs && t=$(date +%s%N) \
  && RUSTC_WRAPPER="$WRAP" cargo build -q 2>/dev/null && echo "ws004 rebuild: $(ms $t) ms")
$A verify --mnt "$MNT"
after=$(du -sb "$AIVS_HOME/store/objects" | cut -f1)
echo "physical store growth for 3 edited+rebuilt workspaces: $(( (after - before) / 1000000 )) MB"
cat "$AIVS_HOME/daemon-stats.json"

step "remove ws004 (jj workspace forget + drop overlay) and garbage-collect"
$A rm ws004 --mnt "$MNT" --jj-repo "$W/base"
$A gc --mnt "$MNT"
$A verify --mnt "$MNT" | grep -E "blobs:|garbage|TOTAL|INVARIANT"

step "done; unmount with: fusermount3 -u $MNT"
