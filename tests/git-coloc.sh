#!/bin/bash
# git, git hooks and gh in colocated aivs workspaces (see tests/git_coloc.py).  tests/git-coloc.sh [workdir]
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-git.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$here" && cargo build --release -q 2>/dev/null) || exit 1
ns=${AIVS_NS_BIN:-$HOME/.local/bin/aivs}
if ! cmp -s "$ns" "$here/target/release/aivs"; then
  echo "!! $ns differs from target/release/aivs: install it first (cp target/release/aivs $ns.new && mv $ns.new $ns)" >&2
  exit 1
fi
rm -rf "$W"; mkdir -p "$W"
python3 "$here/tests/git_coloc.py" "$W"; rc=$?
for m in "$W/repo/.jj/aivs/mnt" "$W/repo2/.jj/aivs/mnt"; do mountpoint -q "$m" && fusermount3 -u "$m"; done
[ -z "${KEEP:-}" ] && rm -rf "$W"
exit $rc
