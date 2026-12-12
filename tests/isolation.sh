#!/bin/bash
# Same-path isolation suite (see tests/isolation.py).  tests/isolation.sh [workdir]
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-iso.XXXXXX)}
export PATH=$HOME/.cargo/bin:$HOME/.local/bin:$PATH
(cd "$here" && cargo build --release -q 2>/dev/null) || exit 1
rm -rf "$W"; mkdir -p "$W"
python3 "$here/tests/isolation.py" "$W"; rc=$?
mountpoint -q "$W/mnt" && fusermount3 -u "$W/mnt"
[ -z "${KEEP:-}" ] && rm -rf "$W"
exit $rc
