#!/bin/bash
# gc under nonstop writes (see tests/gc_stress.py).  tests/gc-stress.sh [workdir] [seconds]
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-gcstress.XXXXXX)}
export PATH=$HOME/.cargo/bin:$HOME/.local/bin:$PATH
(cd "$here" && cargo build --release -q 2>/dev/null) || exit 1
rm -rf "$W"; mkdir -p "$W"
python3 "$here/tests/gc_stress.py" "$W" "${2:-30}"; rc=$?
mountpoint -q "$W/mnt" && fusermount3 -u "$W/mnt"
[ -z "${KEEP:-}" ] && rm -rf "$W"
exit $rc
