#!/bin/bash
# The default reflink flow on macOS with no extra command (docs/jj-dist.md §12, maintenance daemon):
# only `jj aivs init`, `jj workspace add`, `cargo build` and `jj st`. The daemon that any jj command
# starts warms the base and dedups in the background; afterwards identical files across the main
# checkout, the bases and the workspaces must share their blocks (checked with F_LOG2PHYS_EXT by
# tests/shared_blocks.py, independently of aivs), and everything must still build and be clean.
# Also: restart after a kill, one daemon under concurrent starts, the off switches, low priority,
# the daemon stopping when the repository is gone, `aivs.enabled = false` (daemon stops, forget and
# remove still delete aivs workspaces), and `workspace shell` taking no command.
#   tests/reflink-auto.sh [workdir]      (workdir on APFS)
#   AIVS_BIN=<aivs binary>               test that binary instead of building target/release/aivs
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-auto.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
BIN=${AIVS_BIN:-$here/target/release/aivs}
[ -n "${AIVS_BIN:-}" ] || (cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$BIN" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0 CARGO_HOME=$W/cargo-home
unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_RUSTC_WRAPPER AIVS_RUSTC_DEBUG
# A short quiet period keeps the test fast (the default is 30 s); nothing else is configured.
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[aivs.dedup]\nquiet-period = 2\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
gitc() { git -c user.name=t -c user.email=t@t "$@"; }
ms() { python3 -c 'import time; print(int(time.time()*1000))'; }
R=$W/repo; H=$R.aivs; WS=$H/workspaces; ST=$H/maint.json
st() { python3 -c "import json,sys; d=json.load(open('$ST')); print($1)" 2>/dev/null; }
dpid() { st 'd["pid"] if d["state"] != "stopped" else 0'; }
alive() { local p; p=$(dpid); [ -n "$p" ] && [ "$p" != 0 ] && kill -0 "$p" 2>/dev/null; }
ndaemons() { pgrep -f "__aivs-maint --home $H " | wc -l | tr -d ' '; }
# Wait until the daemon reports caught up since after time $1 (ms; events of writes before it
# have reached it by then: FSEvents latency is 0.5 s), at most $2 s.
wait_caught_up() {
  local since=$1 t=0
  while [ $t -lt $(( $2 * 5 )) ]; do
    if [ "$(st 'd["caught_up"] and (d["caught_up_since_ms"] or 0) > '"$since"' + 1500')" = True ]; then return 0; fi
    sleep 0.2; t=$((t+1))
  done
  echo "not caught up after $2 s: $(cat "$ST" 2>/dev/null | head -c 1500)"; return 1
}

# Two git dependencies (non-local for cargo, like crates.io ones): `dep` with a build script and a
# feature, `big` with enough code that its outputs are large.
D=$W/dep; mkdir -p "$D/src"
printf '[package]\nname = "dep"\nversion = "0.1.0"\nedition = "2021"\n[features]\nextra = []\n' > "$D/Cargo.toml"
cat > "$D/build.rs" <<'EOF'
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/gen.rs"), "pub fn gen() -> u32 { 7 }\n").unwrap();
}
EOF
cat > "$D/src/lib.rs" <<'EOF'
include!(concat!(env!("OUT_DIR"), "/gen.rs"));
#[cfg(feature = "extra")]
pub fn mode() -> &'static str { "extra" }
#[cfg(not(feature = "extra"))]
pub fn mode() -> &'static str { "plain" }
EOF
(cd "$D" && git init -q && gitc add -A && gitc commit -qm dep)
B=$W/big; mkdir -p "$B/src"
printf '[package]\nname = "big"\nversion = "0.1.0"\nedition = "2021"\n' > "$B/Cargo.toml"
python3 - "$B/src/lib.rs" <<'EOF'
import sys
with open(sys.argv[1], "w") as f:
    for i in range(400):
        f.write("pub fn f%d(x: u64) -> u64 { let mut s = x; for i in 0..%d { s = s.wrapping_mul(31).wrapping_add(i ^ %d); } s }\n" % (i, i + 3, i * 7))
    f.write("pub fn all(x: u64) -> u64 { 0" + "".join(" ^ f%d(x)" % i for i in range(400)) + " }\n")
EOF
(cd "$B" && git init -q && gitc add -A && gitc commit -qm big)

mkdir -p "$R/src"; cd "$R"
printf '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\ndep = { git = "file://%s" }\nbig = { git = "file://%s" }\n' "$D" "$B" > Cargo.toml
cat > src/main.rs <<'EOF'
const APP: u32 = 1;
fn main() { println!("app={APP} mode={} gen={} big={}", dep::mode(), dep::gen(), big::all(3) % 1000); }
EOF
echo /target/ > .gitignore
cargo generate-lockfile -q && git init -q && gitc add -A && gitc commit -qm init && jj git init --colocate >/dev/null 2>&1
check "main checkout builds (its target/ becomes part of the base)" "cargo build -q"
EXPECT1="app=1 mode=plain gen=7 big=$(./target/debug/app | sed 's/.*big=//')"
sum_main=$(cd "$R" && find src Cargo.toml Cargo.lock target -type f -print0 | sort -z | xargs -0 shasum | shasum)

# ---- The flow: init, workspace add, builds. Nothing else.
check "jj aivs init starts the maintenance daemon" "jj aivs init > $W/init.log 2>&1 && grep -q 'Started the aivs maintenance daemon' $W/init.log && alive"
check "it runs at background priority (nice 19, Darwin background band)" "[ \"\$(ps -o nice= -p \$(dpid) | tr -d ' ')\" = 19 ] && [ \"\$(st 'd[\"background\"]')\" = True ]"
check "jj workspace add a1 a2 a3" "jj workspace add a1 && jj workspace add a2 && jj workspace add a3"
check "still one daemon" "[ \"\$(ndaemons)\" = 1 ]"
run() { (cd "$WS/$1" && ./target/debug/app); }
build() { (cd "$WS/$1" && cargo build > "$W/$1.log" 2>&1); }
check "first build in a1 and a2 at once: no-op (cloned target/)" "build a1 & build a2 & wait; ! grep -q Compiling $W/a1.log && ! grep -q Compiling $W/a2.log"
# Both make the same dependency change and the same edit, and build at once; a3 builds from clean
# (while the daemon may still be warming the base: it must just compile).
for w in a1 a2; do
  sed -i '' 's/^dep = { git = "\(.*\)" }/dep = { git = "\1", features = ["extra"] }/' "$WS/$w/Cargo.toml"
  sed -i '' 's/const APP: u32 = 1;/const APP: u32 = 2;/' "$WS/$w/src/main.rs"
done
check "a1, a2 (dependency feature + edit) and a3 (cargo clean) build at once" "build a1 & build a2 & (cd $WS/a3 && cargo clean -q && cargo build > $W/a3.log 2>&1) & wait; grep -q 'Compiling dep' $W/a1.log && grep -q 'Compiling dep' $W/a2.log"
EXPECT2="app=2 mode=extra gen=7 big=${EXPECT1##*big=}"
check "binaries right" "[ \"\$(run a1)\" = '$EXPECT2' ] && [ \"\$(run a2)\" = '$EXPECT2' ] && [ \"\$(run a3)\" = '$EXPECT1' ]"
check "jj st in each workspace" "for w in a1 a2 a3; do (cd $WS/\$w && jj st > $W/st-\$w.before) || exit 1; done"
for w in a1 a2 a3; do (cd "$WS/$w" && git status --porcelain > "$W/gs-$w.before"); done
t_end=$(ms)

# ---- After the daemon caught up: one copy.
check "daemon caught up (warm done, dedup done)" "wait_caught_up $t_end 600"
check "the base was warmed automatically" "[ \"\$(st 'd[\"warms\"][\"main\"][\"state\"]')\" = done ] && [ \"\$(st 'd[\"warms\"][\"main\"][\"units\"]')\" -ge 2 ] && ls $H/bases/main.warm/target/debug/build/dep/*/out/.aivs-rustc-dep-*.json"
check "the daemon replaced duplicates" "[ \"\$(st 'd[\"totals\"][\"replaced\"]')\" -ge 1 ]"
python3 -I "$here/tests/shared_blocks.py" "$R" "$H/bases" "$WS" > "$W/shared.out" 2>&1; cat "$W/shared.out" | tail -5
check "identical files (>= 4 KiB) across checkout, bases, warm build and workspaces share blocks (F_LOG2PHYS_EXT)" "tail -1 $W/shared.out | grep -q 'not sharing: 0 '"
check "the a1/a2 dependency builds share blocks with each other" "cmp \$(ls $WS/a1/target/debug/build/dep/*/out/libdep-*.rlib | head -1) \$(ls $WS/a2/target/debug/build/dep/*/out/libdep-*.rlib | head -1)"
check "jj st unchanged" "for w in a1 a2 a3; do [ \"\$(cd $WS/\$w && jj st)\" = \"\$(cat $W/st-\$w.before)\" ] || exit 1; done"
check "git status unchanged" "for w in a1 a2 a3; do [ \"\$(cd $WS/\$w && git status --porcelain)\" = \"\$(cat $W/gs-\$w.before)\" ] || exit 1; done"
check "cargo build is a no-op everywhere, binaries run" "for w in a1 a2 a3; do build \$w && ! grep -q Compiling $W/\$w.log || exit 1; done; [ \"\$(run a1)\" = '$EXPECT2' ] && [ \"\$(run a3)\" = '$EXPECT1' ]"
check "main checkout: content unchanged, jj st and git status clean, no-op build" "[ \"\$(cd $R && find src Cargo.toml Cargo.lock target -type f -print0 | sort -z | xargs -0 shasum | shasum)\" = \"$sum_main\" ] && jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ] && cargo build 2>&1 | grep -vq Compiling"
check "a new workspace reuses the warm build automatically" "jj workspace add a4 >/dev/null 2>&1 && cd $WS/a4 && cargo clean -q && AIVS_RUSTC_DEBUG=1 cargo build > $W/a4.log 2>&1 && grep -q 'dep-[0-9a-f]*: reused from $H/bases/main.warm (trusted)' $W/a4.log && [ \"\$(./target/debug/app)\" = '$EXPECT1' ]"
check "status shows the daemon" "jj aivs status | grep -q '^daemon: running, pid' && jj workspace list --aivs | grep -q '^daemon: running'"

# ---- jj aivs dedup still works next to the daemon (shares its lock), and finds nothing left.
t_end=$(ms)
check "caught up again after a4's build" "wait_caught_up $t_end 300"
# (Duplicates it reports but can't replace: hard-linked files, as cargo links binaries and build
# scripts; tests/shared_blocks.py allows those too.)
check "jj aivs dedup next to the daemon: nothing left to replace" "jj aivs dedup --quiet-period 0 --json | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.exit(0 if d[\"replaced\"] == 0 and set(d[\"skipped\"]) <= {\"hard_linked\", \"busy_workspace\"} else 1)'"

# ---- Restart after a crash; one daemon when many commands start it at once.
old=$(dpid); kill -9 "$old"; sleep 0.3
check "killed daemon: the next jj command starts a new one" "(cd $WS/a1 && jj st >/dev/null 2>&1) && alive && [ \"\$(dpid)\" != $old ]"
kill -TERM "$(dpid)"; for i in $(seq 50); do alive || break; sleep 0.1; done
check "stopped by SIGTERM" "! alive && [ \"\$(st 'd[\"state\"]')\" = stopped ]"
for i in $(seq 8); do (cd "$WS/a$(( (i % 4) + 1 ))" && jj st >/dev/null 2>&1) & done; wait
check "8 concurrent commands: exactly one daemon" "alive && [ \"\$(ndaemons)\" = 1 ]"

# ---- Off switches.
jj config set --repo aivs.auto.dedup false; jj config set --repo aivs.auto.warm false
check "aivs.auto.dedup/warm = false: the next command stops it" "jj st >/dev/null 2>&1 && sleep 0.3 && ! alive && [ \"\$(ndaemons)\" = 0 ] && jj aivs status | grep -q '^daemon: off'"
check "and nothing starts it again" "(cd $WS/a2 && jj st >/dev/null 2>&1) && [ \"\$(ndaemons)\" = 0 ]"
jj config set --repo aivs.auto.dedup true
check "dedup only" "jj st >/dev/null 2>&1 && alive && [ \"\$(st '(d[\"dedup\"], d[\"warm\"])')\" = '(True, False)' ]"
jj config set --repo aivs.auto.warm true
check "a setting change restarts it with the new settings" "jj st >/dev/null 2>&1 && alive && [ \"\$(st 'd[\"warm\"]')\" = True ] && [ \"\$(ndaemons)\" = 1 ]"

# ---- `shell` takes no command: its help says so, and a command is refused by the parser.
check "workspace shell --help: no COMMAND argument" "! jj workspace shell --help | grep -q COMMAND && jj workspace run --help | grep -q COMMAND"
check "aivs shell --help: no COMMAND argument" "! jj aivs shell --help | grep -q COMMAND"
check "workspace shell <ws> -- cmd: rejected as an unexpected argument" "! jj workspace shell a1 -- true 2>$W/shell.err && grep -q 'unexpected argument' $W/shell.err"
check "workspace shell runs \$SHELL in the workspace" "[ \"\$(SHELL=/bin/pwd jj workspace shell a1 </dev/null)\" = \"\$(cd $WS/a1 && pwd -P)\" ]"
check "aivs shell too" "[ \"\$(SHELL=/bin/pwd jj aivs shell a1 </dev/null)\" = \"\$(cd $WS/a1 && pwd -P)\" ]"

# ---- aivs.enabled = false: the daemon stops and stays down; forget/remove still release the
# workspaces aivs made (by its records, not by the flag).
jj workspace add a5 >/dev/null 2>&1; jj workspace add a6 >/dev/null 2>&1
check "disabled: setup (a5, a6, daemon running)" "[ -d $WS/a5 ] && [ -d $WS/a6 ] && jj st >/dev/null 2>&1 && alive"
jj config set --repo aivs.enabled false
check "aivs.enabled = false: the next command stops the daemon" "jj st >/dev/null 2>&1 && ! alive && [ \"\$(ndaemons)\" = 0 ] && jj aivs status | grep -q '^daemon: off (aivs.enabled = false)'"
check "aivs.enabled = false: nothing starts it again" "(cd $WS/a2 && jj st >/dev/null 2>&1) && jj log -r @ >/dev/null 2>&1 && sleep 1 && [ \"\$(ndaemons)\" = 0 ]"
check "aivs.enabled = false: forget deletes the aivs workspace's directory" "jj workspace forget a5 >/dev/null 2>&1 && [ ! -e $WS/a5 ] && ! jj workspace list | grep -q '^a5:'"
check "aivs.enabled = false: remove too" "jj workspace remove a6 >/dev/null 2>&1 && [ ! -e $WS/a6 ] && ! jj workspace list | grep -q '^a6:'"
check "aivs.enabled = false: still no daemon after forget/remove" "sleep 0.5 && [ \"\$(ndaemons)\" = 0 ]"
jj config set --repo aivs.enabled true
check "aivs.enabled = true again: the next command starts it" "jj st >/dev/null 2>&1 && alive && [ \"\$(ndaemons)\" = 1 ]"

# ---- It stops by itself when the repository is gone.
p=$(dpid)
cd "$W" && mv "$R" "$W/repo-moved"
for i in $(seq 100); do kill -0 "$p" 2>/dev/null || break; sleep 0.1; done
check "repository gone: the daemon stopped" "! kill -0 $p 2>/dev/null"
mv "$W/repo-moved" "$R"

echo "reflink auto: $pass passed, $fail failed"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
