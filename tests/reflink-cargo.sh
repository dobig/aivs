#!/bin/bash
# Path-independent cargo builds and dependency reuse in reflink workspaces (docs/jj-dist.md §12).
# Runs target/release/aivs as `jj` (nothing is installed) and a temporary CARGO_HOME (no network).
#   tests/reflink-cargo.sh [workdir]     (workdir on APFS)
#   AIVS_BIN=<aivs binary>               test that binary instead of building target/release/aivs
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-cargo.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
BIN=${AIVS_BIN:-$here/target/release/aivs}
[ -n "${AIVS_BIN:-}" ] || (cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$BIN" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0 CARGO_HOME=$W/cargo-home AIVS_RUSTC_DEBUG=1
unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR CARGO_BUILD_RUSTC_WRAPPER
# The maintenance daemon is off here: this suite checks reuse decisions step by step (tests/reflink-auto.sh covers it).
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n[aivs.auto]\ndedup = false\nwarm = false\n' > "$JJ_CONFIG"
pass=0; fail=0
check() { if (set +o pipefail; eval "$2") >/dev/null 2>&1; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL: $1"; fi; }
gitc() { git -c user.name=t -c user.email=t@t "$@"; }

# A git dependency: non-local for cargo (like a crates.io crate). Its build script generates code
# from DEP_MODE (into OUT_DIR), and it has an option_env! dependency on DEP_VAL.
D=$W/dep; mkdir -p "$D/src"
cat > "$D/Cargo.toml" <<'EOF'
[package]
name = "dep"
version = "0.1.0"
edition = "2021"
EOF
cat > "$D/build.rs" <<'EOF'
fn main() {
    println!("cargo:rerun-if-env-changed=DEP_MODE");
    println!("cargo:rerun-if-env-changed=DEP_EXTRA");
    let m = std::env::var("DEP_MODE").unwrap_or_else(|_| "plain".into());
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/gen.rs"), format!("pub fn mode() -> &'static str {{ \"{m}\" }}\n")).unwrap();
    // A file in OUT_DIR that no dep-info names (as a proc macro might read one).
    match std::env::var("DEP_EXTRA") {
        Ok(x) => std::fs::write(format!("{out}/extra.txt"), x).unwrap(),
        Err(_) => drop(std::fs::remove_file(format!("{out}/extra.txt"))),
    }
}
EOF
cat > "$D/src/lib.rs" <<'EOF'
include!(concat!(env!("OUT_DIR"), "/gen.rs"));
pub fn val() -> &'static str { option_env!("DEP_VAL").unwrap_or("none") }
pub fn big(n: u64) -> u64 { (0..n).map(|i| i * 3 + 1).sum() }
EOF
(cd "$D" && git init -q && gitc add -A && gitc commit -qm dep)
# A git dependency that embeds its workspace's paths: env!("OUT_DIR"), and a file in OUT_DIR named
# by a cargo:rustc-env variable, read at run time. Never reusable in another workspace.
O=$W/odep; mkdir -p "$O/src"
printf '[package]\nname = "odep"\nversion = "0.1.0"\nedition = "2021"\n' > "$O/Cargo.toml"
cat > "$O/build.rs" <<'EOF'
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/data.txt"), "odep-data").unwrap();
    println!("cargo:rustc-env=DATA_FILE={out}/data.txt");
}
EOF
cat > "$O/src/lib.rs" <<'EOF'
pub fn out_dir() -> &'static str { env!("OUT_DIR") }
pub fn data() -> String { std::fs::read_to_string(env!("DATA_FILE")).unwrap_or_else(|e| format!("ERR {e}")) }
EOF
(cd "$O" && git init -q && gitc add -A && gitc commit -qm odep)

R=$W/repo; mkdir -p "$R/src"; cd "$R"
cat > Cargo.toml <<EOF
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
dep = { git = "file://$D" }
odep = { git = "file://$O" }
EOF
cat > src/main.rs <<'EOF'
const APP: u32 = 1;
fn main() {
    if std::env::args().nth(1).as_deref() == Some("--odep") {
        return println!("{} {}", odep::out_dir(), odep::data());
    }
    println!("mode={} val={} app={APP} big={}", dep::mode(), dep::val(), dep::big(4));
}
#[test]
fn sums() { assert_eq!(dep::big(3), 12); }
EOF
echo /target/ > .gitignore
cargo generate-lockfile -q || exit 1
git init -q && gitc add -A && gitc commit -qm init
jj git init --colocate >/dev/null 2>&1
check "init" "jj aivs init --backend reflink"
WS=$R.aivs/workspaces; BASES=$R.aivs/bases
check "workspace add a1 a2" "jj workspace add a1 && jj workspace add a2"
check "cargo config written above the workspaces" "grep -q 'rustc-wrapper' $WS/.cargo/config.toml && [ -x $WS/.cargo/aivs-rustc ] && grep -q 'remap,reuse \"' $WS/.cargo/aivs-rustc"
check "main checkout clean (jj st, git status)" "jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"
check "workspace clean (jj st, git status)" "cd $WS/a1 && jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"
check "the base imported by init is trusted" "jj aivs base list | grep -q '^main.*trusted'"

PLAIN='mode=plain val=none app=1 big=22'
run() { (cd "$WS/$1" && ./target/debug/app); }
build() { local w=$1; shift; (cd "$WS/$w" && env "$@" cargo build > "$W/$w.log" 2>&1); }
deprlib() { ls "$WS/$1"/target/debug/build/dep/*/out/libdep-*.rlib; }
depdir() { dirname "$(deprlib "$1")"; }
odep_ok() { local o; o=$(cd "$WS/$1" && ./target/debug/app --odep) && case $o in "$WS/$1/target/"*" odep-data") return 0 ;; esac; echo "$o"; return 1; }
optin() { jj config set --repo aivs.cargo.reuse-from-workspaces "$1" && jj workspace add "$2" >/dev/null 2>&1; }

# Default: only trusted donors. a1 compiles everything; a2 does not reuse a1's units.
check "a1 builds" "build a1"
check "a1 recorded the dep unit" "ls $WS/a1/target/debug/build/dep/*/out/.aivs-rustc-dep-*.json"
check "a1 binary runs" "[ \"\$(run a1)\" = '$PLAIN' ]"
check "odep embeds its OUT_DIR: not recorded (output contains the workspace path)" "grep -q 'odep-[0-9a-f]*: not recorded: output .* contains the workspace path' $W/a1.log && ! ls $WS/a1/target/debug/build/odep/*/out/.aivs-rustc-odep-* && odep_ok a1"
check "a2 builds" "build a2"
check "a2 did not reuse from workspace a1 (untrusted by default)" "! grep -q 'reused from' $W/a2.log && grep -q 'Compiling dep' $W/a2.log"
check "a2 binary runs, same output" "[ \"\$(run a2)\" = '$PLAIN' ] && odep_ok a2"
check "dep rlib byte-identical in a1 and a2" "cmp \$(deprlib a1) \$(deprlib a2)"
check "dep rlib has no workspace path" "! grep -q -a '$WS' \$(deprlib a2)"
check "build-script binaries byte-identical" "cmp \$(ls $WS/a1/target/debug/build/dep/*/out/build_script_build) \$(ls $WS/a2/target/debug/build/dep/*/out/build_script_build)"
check "record keeps the dep-info normalized, not this workspace's paths" "! grep -q '$WS/a2' $(depdir a2)/.aivs-rustc-dep-*.json && grep -q 'u0000WS/target' $(depdir a2)/.aivs-rustc-dep-*.json"
if command -v dwarfdump >/dev/null; then
  # cargo runs rustc in the workspace root for the workspace's own crates
  # the app's objects, found through the binary's debug map (relative to the workspace)
  cdirs() { (cd "$WS/a2" && for o in $(nm -ap target/debug/app | awk '/ OSO /{print $NF}' | grep '^target/.*/build/app/'); do dwarfdump --debug-info "$o" | grep DW_AT_comp_dir; done); }
  check "debug info: compilation dir is relative (.), never the workspace path" "cdirs | grep -qF '(\".\")' && ! cdirs | grep -qF '$WS'"
  check "debug map: object paths relative" "nm -ap $WS/a2/target/debug/app | grep ' OSO ' | grep -v rustlib | awk '{print \$NF}' | grep -q '^target/' && ! nm -ap $WS/a2/target/debug/app | grep ' OSO ' | grep -q '$WS'"
fi
check "no-op rebuild in both" "build a1 && ! grep -q Compiling $W/a1.log && build a2 && ! grep -q Compiling $W/a2.log"
check "cargo test passes in a2" "cd $WS/a2 && cargo test -q 2>&1 | grep -q '1 passed'"

# Opt-in: aivs.cargo.reuse-from-workspaces = true, every workspace a donor.
check "opt-in: reuse from workspaces" "optin true a3 && grep -q 'remap,reuse,workspaces' $WS/.cargo/aivs-rustc"
check "a3 builds" "build a3"
check "a3 reused dep from a workspace" "grep -q 'dep-[0-9a-f]*: reused from $WS/a[12]\$' $W/a3.log"
check "a3 compiled odep itself (no record anywhere)" "grep -q 'Compiling odep' $W/a3.log && ! grep -q 'odep-[0-9a-f]*: reused' $W/a3.log"
check "a3 binary runs; odep names a3's own OUT_DIR" "[ \"\$(run a3)\" = '$PLAIN' ] && odep_ok a3"
check "forget donor a1" "jj workspace forget a1 && [ ! -d $WS/a1 ]"
check "a3 rebuild is a no-op, and odep still finds its data" "build a3 && ! grep -q Compiling $W/a3.log && odep_ok a3"

# Inputs that differ are never reused: an env! dependency, then a generated file in OUT_DIR.
check "a2 with DEP_VAL=x builds" "build a2 DEP_VAL=x"
check "env dependency differs: dep compiled, not reused" "grep -q 'dep-[0-9a-f]*: env-deps differ' $W/a2.log && ! grep -q 'dep-[0-9a-f]*: reused' $W/a2.log"
check "a2 sees DEP_VAL=x" "[ \"\$(run a2)\" = 'mode=plain val=x app=1 big=22' ]"
check "a3 unaffected" "[ \"\$(run a3)\" = '$PLAIN' ]"
check "a2 with DEP_MODE=fancy builds" "build a2 DEP_MODE=fancy"
check "generated input differs: dep compiled, not reused" "grep -q 'gen.rs differs' $W/a2.log && ! grep -q 'dep-[0-9a-f]*: reused' $W/a2.log"
check "a2 sees DEP_MODE=fancy" "[ \"\$(run a2)\" = 'mode=fancy val=none app=1 big=22' ]"
check "a3 with DEP_MODE=fancy reuses a2's" "build a3 DEP_MODE=fancy && grep -q 'dep-[0-9a-f]*: reused from $WS/a2' $W/a3.log"
check "a3 sees DEP_MODE=fancy" "[ \"\$(run a3)\" = 'mode=fancy val=none app=1 big=22' ]"
check "back to plain in a2: reuses a3's plain build" "build a2 && [ \"\$(run a2)\" = '$PLAIN' ]"

# A donor whose outputs changed after it recorded them is not used.
check "a3 back to plain" "build a3 && [ \"\$(run a3)\" = '$PLAIN' ]"
(cd "$WS/a2" && cargo clean -q -p dep)
printf 'x' >> "$(deprlib a3)"
check "changed donor output: dep compiled, not reused" "build a2 && ! grep -q 'dep-[0-9a-f]*: reused' $W/a2.log && grep -q 'Compiling dep' $W/a2.log"
check "a2 binary still right" "[ \"\$(run a2)\" = '$PLAIN' ]"
(cd "$WS/a3" && cargo clean -q -p dep) && build a3

# Temporary files of a wrapper interrupted (Ctrl-C) while cloning or recording are removed the next
# time the unit runs (tests/reflink-cargo-concurrent.sh scenario 6 interrupts builds for real).
o=$(depdir a2); touch "$o/.aivs-tmp.99999.libdep-0.rlib" "$o/.aivs-rustc-dep-0.tmp.99999"
check "an interrupted wrapper's temporary files are removed" "build a2 DEP_VAL=t && [ -z \"\$(ls -A $o | grep -e '^\\.aivs-tmp\\.' -e '\\.tmp\\.')\" ] && [ \"\$(run a2)\" = 'mode=plain val=t app=1 big=22' ]"
build a2

# A source edit in one workspace rebuilds there only.
sed -i.bak 's/const APP: u32 = 1;/const APP: u32 = 2;/' "$WS/a3/src/main.rs" && rm -f "$WS/a3/src/main.rs.bak"
check "member edit rebuilds a3" "build a3 && grep -q 'Compiling app' $W/a3.log && [ \"\$(run a3)\" = 'mode=plain val=none app=2 big=22' ]"
check "a2 unaffected, no-op" "build a2 && ! grep -q Compiling $W/a2.log && [ \"\$(run a2)\" = '$PLAIN' ]"
check "jj st sees only the edit" "cd $WS/a3 && [ \"\$(jj st | grep -c '^M ')\" = 1 ] && [ \"\$(git status --porcelain)\" = ' M src/main.rs' ]"
check "a2 still clean" "cd $WS/a2 && jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"

# ---- Trust. An agent plants a unit: its own outputs (DEP_MODE=fancy) with a record copied from a
# genuine plain build, so key, inputs and output sizes/mtimes all match what a plain build expects.
cat > "$W/forge.py" <<'EOF'
import glob, json, os, sys
rec, unit = sys.argv[1], sys.argv[2]          # a genuine record; the unit directory to plant into
j = json.load(open(rec))
dst = [p for p in glob.glob(os.path.join(unit, '.aivs-rustc-dep-*.json'))]
assert len(dst) == 1, dst
for o in j['outputs']:
    st = os.stat(os.path.join(unit, o['name']))
    o['size'], o['mtime_ns'] = st.st_size, st.st_mtime_ns
if len(sys.argv) > 3:                           # an extra output with a bad name
    j['outputs'].append({'name': sys.argv[3], 'size': 0, 'mtime_ns': 0})
json.dump(j, open(dst[0], 'w'))
EOF
check "opt-in off again (default)" "optin false a4 && grep -q 'remap,reuse \"' $WS/.cargo/aivs-rustc"
cp "$(depdir a2)"/.aivs-rustc-dep-*.json "$W/genuine.json"
check "a2 builds DEP_MODE=fancy (the planted outputs)" "build a2 DEP_MODE=fancy && [ \"\$(run a2)\" = 'mode=fancy val=none app=1 big=22' ]"
check "a2 forges its record" "python3 -I $W/forge.py $W/genuine.json $(depdir a2)"
(cd "$WS/a3" && cargo clean -q -p dep)   # a2 is the only workspace holding the unit
check "a4 builds" "build a4"
check "planted unit NOT reused by default: a4 compiled dep, prints plain" "! grep -q 'dep-[0-9a-f]*: reused' $W/a4.log && grep -q 'Compiling dep' $W/a4.log && [ \"\$(run a4)\" = '$PLAIN' ]"
check "snapshot of agent workspace a2 -> base b1" "jj aivs snapshot a2 b1"
check "b1 is untrusted" "jj aivs base list | grep '^b1' | grep -vq trusted"
check "warm refuses the untrusted base b1" "! jj aivs warm --base b1 2> $W/warm-b1.log && grep -q 'not trusted' $W/warm-b1.log && [ ! -e $BASES/b1.warm ]"
(cd "$WS/a4" && cargo clean -q -p dep)
check "a5: neither the agent workspace nor its snapshot base is a donor by default" "jj workspace add a5 >/dev/null 2>&1 && build a5 && ! grep -q 'dep-[0-9a-f]*: reused' $W/a5.log && [ \"\$(run a5)\" = '$PLAIN' ]"
(cd "$WS/a5" && cargo clean -q -p dep)
check "opt-in: a6 reuses the planted unit (every workspace trusts every other one)" "optin true a6 && build a6 && grep -q 'dep-[0-9a-f]*: reused from $WS/a2\\|dep-[0-9a-f]*: reused from $BASES/b1.tree' $W/a6.log && [ \"\$(run a6)\" = 'mode=fancy val=none app=1 big=22' ]"
# A record whose output name leaves the unit directory is rejected.
rm -rf "$BASES/b1.tree/target"; (cd "$WS/a2" && cargo clean -q -p dep)
check "a6 forges an output named ../escape" "python3 -I $W/forge.py $W/genuine.json $(depdir a6) ../escape"
check "bad output name: record rejected, nothing written outside the unit" "jj workspace add a7 >/dev/null 2>&1 && build a7 && grep -q 'records a bad output name' $W/a7.log && ! grep -q 'dep-[0-9a-f]*: reused' $W/a7.log && [ ! -e \$(dirname \$(depdir a7))/escape ] && [ \"\$(run a7)\" = '$PLAIN' ]"

# Reuse from a base made from a workspace: the dep-info names the reuser's files, so the next build
# is a no-op (not a rebuild loop on paths of the workspace the base was made from).
(cd "$WS/a6" && cargo clean -q -p dep)
check "a7 snapshot -> base b2, a7 forgotten" "jj aivs snapshot a7 b2 && jj workspace forget a7 && [ ! -d $WS/a7 ]"
check "a8 reuses dep from base b2 (opt-in)" "jj workspace add a8 >/dev/null 2>&1 && build a8 && grep -q 'dep-[0-9a-f]*: reused from $BASES/b2.tree' $W/a8.log && [ \"\$(run a8)\" = '$PLAIN' ]"
check "a8: dep-info names a8's own files" "grep -q '$WS/a8/target' $(depdir a8)/dep-*.d && ! grep -q '$WS/a7' $(depdir a8)/dep-*.d"
check "a8: next cargo build is a no-op (twice)" "build a8 && ! grep -q Compiling $W/a8.log && build a8 && ! grep -q Compiling $W/a8.log"

# ---- Trusted dependency builds: `jj aivs warm` builds the base (imported from the main checkout by
# init, so trusted) through the wrapper; new workspaces reuse from it with the default settings.
check "opt-in off" "optin false a9"
check "jj aivs warm" "jj aivs warm > $W/warm.log 2>&1 && grep -q 'Warmed base main' $W/warm.log"
check "main.warm holds the dep unit with its record, not odep (path-dependent)" "ls $BASES/main.warm/target/debug/build/dep/*/out/.aivs-rustc-dep-*.json && ! ls $BASES/main.warm/target/debug/build/odep/*/out/.aivs-rustc-odep-* && grep -q 'odep-[0-9a-f]*: not recorded: output .* contains the workspace path' $W/warm.log"
check "main is listed trusted and warm" "jj aivs base list | grep '^main' | grep trusted | grep -q warm"
check "the warm build left no temporary tree" "[ -z \"\$(ls -A $R.aivs/tmp 2>/dev/null | grep warm)\" ]"
check "a10 reuses dep from the trusted warm base" "jj workspace add a10 >/dev/null 2>&1 && build a10 && grep -q 'dep-[0-9a-f]*: reused from $BASES/main.warm (trusted)' $W/a10.log && ! grep -q 'reused from $WS' $W/a10.log"
check "a10 binary right (not the planted unit), odep its own" "[ \"\$(run a10)\" = '$PLAIN' ] && odep_ok a10"
check "a10 dep rlib byte-identical to a8's" "cmp \$(deprlib a8) \$(deprlib a10)"
check "a10: next cargo build is a no-op (twice), cargo test passes" "build a10 && ! grep -q Compiling $W/a10.log && build a10 && ! grep -q Compiling $W/a10.log && (cd $WS/a10 && cargo test -q 2>&1 | grep -q '1 passed')"
check "warm again: reuses its previous build" "jj aivs warm > $W/warm2.log 2>&1 && grep -q 'reused from $BASES/main.warm' $W/warm2.log && ls $BASES/main.warm/target/debug/build/dep/*/out/.aivs-rustc-dep-*.json"
check "base rm removes the warm build" "jj aivs import wtmp --trust > /dev/null 2>&1 && jj aivs warm --base wtmp >/dev/null 2>&1 && [ -d $BASES/wtmp.warm ] && jj aivs base rm wtmp && [ ! -e $BASES/wtmp.warm ]"

# ---- Import trust (N1): only `--trust` trusts, and never a directory in an aivs workspace, also
# when it is named through an alias (the firmlink /System/Volumes/Data/..., a symlink).
check "import without --trust: untrusted" "jj aivs import imp1 --no-jj > $W/imp1.log 2>&1 && jj aivs base list | grep '^imp1' | grep -vq trusted && grep -q 'pass --trust' $W/imp1.log"
check "import --trust of the main checkout: trusted" "jj aivs import imp2 --trust --no-jj && jj aivs base list | grep '^imp2' | grep -q trusted"
ln -s "$WS" "$W/wsalias"
for alias in "/System/Volumes/Data$WS/a10" "$W/wsalias/a10"; do
  [ -d "$alias" ] || continue
  check "import --trust refused for an agent workspace named $alias" "! jj aivs import imp3 '$alias' --trust --no-jj 2> $W/imp3.log && grep -q 'Not trusting' $W/imp3.log && ! jj aivs base list | grep -q '^imp3'"
  check "import of $alias without --trust: untrusted" "jj aivs import imp4 '$alias' --no-jj > /dev/null 2>&1 && jj aivs base list | grep '^imp4' | grep -vq trusted && jj aivs base rm imp4"
done
check "warm refuses the untrusted import" "! jj aivs warm --base imp1 2>/dev/null"
jj aivs base rm imp1 >/dev/null 2>&1; jj aivs base rm imp2 >/dev/null 2>&1

# ---- warm (N3, N4): a build.target-dir from the user's cargo config doesn't send the outputs
# elsewhere; a warm that records nothing fails and keeps the previous warm build; temporary trees
# of interrupted warms are removed.
printf '[build]\ntarget-dir = "%s"\n' "$W/elsewhere" > "$CARGO_HOME/config.toml"
check "warm with build.target-dir in \$CARGO_HOME/config.toml still records units" "jj aivs warm > $W/warm3.log 2>&1 && grep -q 'Warmed base main: [1-9]' $W/warm3.log && [ ! -e $W/elsewhere ]"
rm -f "$CARGO_HOME/config.toml"
before=$(ls -R "$BASES/main.warm" | wc -l)
check "a warm that records nothing fails, keeps the previous warm build" "! jj aivs warm -- --config 'build.build-dir=\"$W/elsewhere2\"' --target-dir $W/elsewhere2 2> $W/warm4.log && grep -q 'no dependency unit was recorded' $W/warm4.log && [ \"\$(ls -R $BASES/main.warm | wc -l)\" = '$before' ] && ls $BASES/main.warm/target/debug/build/dep/*/out/.aivs-rustc-dep-*.json"
sleep 30 & deadpid=$!; kill $deadpid; wait $deadpid 2>/dev/null
mkdir -p "$R.aivs/tmp/warm-$deadpid/main/target/debug" && head -c 100000 /dev/urandom > "$R.aivs/tmp/warm-$deadpid/main/target/debug/big"
check "an interrupted warm's temporary tree is removed by the next warm" "jj aivs warm >/dev/null 2>&1 && [ ! -e $R.aivs/tmp/warm-$deadpid ]"

# ---- Reuse key (N5): cargo's own settings and secrets don't stop reuse, and never reach a dump.
(cd "$WS/a10" && cargo clean -q -p dep)
check "CARGO_TERM_COLOR/CARGO_NET_*/CARGO_HTTP_*/a token in the environment: still reused from the warm base" "build a10 CARGO_TERM_COLOR=always CARGO_NET_RETRY=7 CARGO_HTTP_TIMEOUT=9 CARGO_REGISTRY_TOKEN=s3cr3t-tok && grep -q 'dep-[0-9a-f]*: reused from $BASES/main.warm (trusted)' $W/a10.log && [ \"\$(run a10)\" = '$PLAIN' ]"
(cd "$WS/a10" && cargo clean -q -p dep)
check "AIVS_RUSTC_DEBUG=key dump has no secret" "build a10 AIVS_RUSTC_DEBUG=key CARGO_REGISTRY_TOKEN=s3cr3t-tok && ls $WS/a10/target/debug/build/dep/*/out/.aivs-rustc-key.txt && ! grep -rq s3cr3t-tok $WS/a10/target"

# ---- OUT_DIR (N6): the build script reran here and wrote a file no dep-info names: no reuse.
check "a10 with DEP_EXTRA=1: OUT_DIR differs, dep compiled, not reused" "build a10 DEP_EXTRA=1 && grep -q 'dep-[0-9a-f]*: OUT_DIR contents differ' $W/a10.log && ! grep -q 'dep-[0-9a-f]*: reused' $W/a10.log && grep -q 'Compiling dep' $W/a10.log"
check "a10 back to the base state: reused again" "build a10 && grep -q 'dep-[0-9a-f]*: reused from $BASES/main.warm' $W/a10.log && [ \"\$(run a10)\" = '$PLAIN' ]"

# ---- A repository whose own .cargo/config.toml sets rustc-wrapper (N2): every workspace gets a
# copy, which wins over aivs' config, so aivs' wrapper doesn't run there. The warning says so.
R2=$W/repo2; mkdir -p "$R2/src" "$R2/.cargo"; cd "$R2"
printf '[package]\nname = "solo"\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
echo 'fn main() { println!("solo"); }' > src/main.rs
printf '[build]\nrustc-wrapper = "/usr/bin/env"\n' > .cargo/config.toml
echo /target/ > .gitignore
git init -q && gitc add -A && gitc commit -qm init && jj git init --colocate >/dev/null 2>&1
check "repo .cargo/config.toml rustc-wrapper: init warns that aivs' wrapper does not run" "jj aivs init --backend reflink > $W/r2init.log 2>&1 && grep -q 'config.toml sets build.rustc-wrapper = \"/usr/bin/env\".*does NOT run' $W/r2init.log"
check "and workspace add warns too" "jj workspace add s1 2>&1 | grep -q 'does NOT run'"
check "it is true: a build in s1 runs without aivs' wrapper (path-dependent)" "cd $R2.aivs/workspaces/s1 && cargo build -q && ./target/debug/solo | grep -q solo && grep -qa '$R2.aivs/workspaces/s1' target/debug/solo"
check "warm of a repository without dependencies: fails, records nothing" "cd $R2 && ! jj aivs warm 2> $W/r2warm.log && grep -q 'no dependency unit was recorded' $W/r2warm.log && [ ! -e $R2.aivs/bases/main.warm ]"
cd "$R"

# ---- A monorepo whose only Cargo project is nested (native/<crate>/Cargo.toml, no root one):
# it is warmed too, and a workspace reuses its dependency build from the warm base.
R3=$W/mono; mkdir -p "$R3/native/rm/src" "$R3/web/node_modules/x"; cd "$R3"
printf '[package]\nname = "rm"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\ndep = { git = "file://%s" }\n' "$D" > native/rm/Cargo.toml
echo 'fn main() { println!("rm {}", dep::mode()); }' > native/rm/src/main.rs
echo '{}' > package.json; printf '[package]\nname = "decoy"\n' > web/node_modules/x/Cargo.toml
printf '/native/rm/target/\nnode_modules/\n' > .gitignore
(cd native/rm && cargo generate-lockfile -q) && git init -q && gitc add -A && gitc commit -qm init && jj git init --colocate >/dev/null 2>&1
check "nested crate: init + warm records its dependency unit" "jj aivs init --backend reflink >/dev/null 2>&1 && jj aivs warm > $W/r3warm.log 2>&1 && ls $R3.aivs/bases/main.warm/native/rm/target/debug/build/dep/*/out/.aivs-rustc-dep-*.json"
check "node_modules' Cargo.toml is not a project" "! ls -d $R3.aivs/bases/main.warm/web 2>/dev/null"
check "a workspace's build of the nested crate reuses it from the warm base" "jj workspace add n1 >/dev/null 2>&1 && cd $R3.aivs/workspaces/n1/native/rm && cargo build > $W/n1.log 2>&1 && grep -q 'dep-[0-9a-f]*: reused from $R3.aivs/bases/main.warm' $W/n1.log && ./target/debug/rm | grep -q 'rm plain'"
cd "$R"

# ---- Warnings about wrappers the user configured.
check "RUSTC_WRAPPER in the environment: warning names AIVS_RUSTC_WRAPPER" "RUSTC_WRAPPER=/bin/echo jj workspace add aw1 2>&1 | grep -q 'AIVS_RUSTC_WRAPPER=/bin/echo'"
mkdir -p "$W/ch2"; printf '[build]\nrustc-wrapper = "/opt/sccache"\n' > "$W/ch2/config.toml"
check "build.rustc-wrapper in \$CARGO_HOME/config.toml: warning" "CARGO_HOME=$W/ch2 jj workspace add aw2 2>&1 | grep -q 'sets build.rustc-wrapper = \"/opt/sccache\".*AIVS_RUSTC_WRAPPER'"
check "no warning otherwise" "! jj workspace add aw3 2>&1 | grep -q rustc-wrapper"

# Settings: reuse off keeps the remap; remap off removes the config (builds are path-dependent again).
check "reuse off" "jj config set --repo aivs.cargo.reuse false && jj workspace add r1 && grep -q \" remap \\\"\\\$@\\\"\" $WS/.cargo/aivs-rustc && ! grep -q reuse $WS/.cargo/aivs-rustc"
check "r1 compiles dep itself, identical bytes" "build r1 && ! grep -q 'reused' $W/r1.log && cmp \$(deprlib a8) \$(deprlib r1)"
check "remap off removes the config" "jj config set --repo aivs.cargo.remap-paths false && jj workspace add r2 && [ ! -e $WS/.cargo ]"
check "r2 builds without the wrapper; dep differs (path-dependent)" "build r2 && [ \"\$(run r2)\" = '$PLAIN' ] && ! cmp -s \$(deprlib a8) \$(deprlib r2)"
check "remap back on" "jj config set --repo aivs.cargo.remap-paths true && jj config set --repo aivs.cargo.reuse true && jj workspace add r3 && [ -x $WS/.cargo/aivs-rustc ]"

# The wrapper script runs plain rustc when the aivs binary is gone.
sed "s#^aivs=.*#aivs=/nonexistent/aivs#" "$WS/.cargo/aivs-rustc" > "$W/wrapper-copy"; chmod +x "$W/wrapper-copy"
check "wrapper falls back to plain rustc" "$W/wrapper-copy rustc -vV | grep -q '^rustc '"
check "main checkout still clean" "cd $R && jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"
check "verify" "jj aivs verify"

echo "reflink cargo: $pass passed, $fail failed"
pkill -f "__aivs-maint --home $W/" 2>/dev/null; for i in $(seq 50); do pgrep -f "__aivs-maint --home $W/" >/dev/null || break; sleep 0.2; done
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
