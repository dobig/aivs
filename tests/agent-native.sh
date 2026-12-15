#!/bin/bash
# Agent-native jj: no prompts, JSON, stale recovery, overlap, land (see tests/agent_native.py).
# tests/agent-native.sh [workdir]
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-agent.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$here" && cargo build --release -q 2>/dev/null) || exit 1
mountpoint -q "$W/repo/.jj/aivs/mnt" 2>/dev/null && fusermount3 -u "$W/repo/.jj/aivs/mnt"
rm -rf "$W"; mkdir -p "$W"
python3 "$here/tests/agent_native.py" "$W"; rc=$?
mountpoint -q "$W/repo/.jj/aivs/mnt" && fusermount3 -u "$W/repo/.jj/aivs/mnt"
[ -z "${KEEP:-}" ] && rm -rf "$W"
exit $rc
