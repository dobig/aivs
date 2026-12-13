#!/bin/bash
# Kernel directory-listing / negative-entry caching stays exact (see tests/dircache.py).  tests/dircache.sh [workdir]
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-dircache.XXXXXX)}
export PATH=$HOME/.cargo/bin:$HOME/.local/bin:$PATH
(cd "$here" && cargo build --release -q 2>/dev/null) || exit 1
ns=${AIVS_NS_BIN:-$HOME/.local/bin/aivs}
if [ -e "$ns" ] && ! cmp -s "$ns" "$here/target/release/aivs"; then
  echo "!! $ns differs from target/release/aivs: install it first (cp target/release/aivs $ns.new && mv -f $ns.new $ns)" >&2
fi
rm -rf "$W"; mkdir -p "$W"
python3 "$here/tests/dircache.py" "$W"; rc=$?
mountpoint -q "$W/mnt" && fusermount3 -u "$W/mnt"
[ -z "${KEEP:-}" ] && rm -rf "$W"
exit $rc
