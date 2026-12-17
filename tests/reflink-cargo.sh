#!/bin/bash
# Path-independent cargo builds and dependency reuse in reflink workspaces (docs/jj-dist.md §12).
# Runs target/release/aivs as `jj` (nothing is installed) and a temporary CARGO_HOME (no network).
#   tests/reflink-cargo.sh [workdir]     (workdir on APFS)
set -uo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d /tmp/aivs-cargo.XXXXXX)}
export PATH=$HOME/.cargo/bin:$PATH
(cd "$here" && cargo build --release -q) || exit 1
rm -rf "$W"; mkdir -p "$W/bin"; W=$(cd "$W" && pwd -P)
ln -s "$here/target/release/aivs" "$W/bin/jj"
export PATH=$W/bin:$PATH JJ_CONFIG=$W/jjconfig.toml AIVS_AGENT=0 CARGO_HOME=$W/cargo-home AIVS_RUSTC_DEBUG=1
unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR
printf '[user]\nname = "t"\nemail = "t@t"\n[ui]\npaginate = "never"\n' > "$JJ_CONFIG"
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
    let m = std::env::var("DEP_MODE").unwrap_or_else(|_| "plain".into());
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/gen.rs"), format!("pub fn mode() -> &'static str {{ \"{m}\" }}\n")).unwrap();
}
EOF
cat > "$D/src/lib.rs" <<'EOF'
include!(concat!(env!("OUT_DIR"), "/gen.rs"));
pub fn val() -> &'static str { option_env!("DEP_VAL").unwrap_or("none") }
pub fn big(n: u64) -> u64 { (0..n).map(|i| i * 3 + 1).sum() }
EOF
(cd "$D" && git init -q && gitc add -A && gitc commit -qm dep)

R=$W/repo; mkdir -p "$R/src"; cd "$R"
cat > Cargo.toml <<EOF
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
dep = { git = "file://$D" }
EOF
cat > src/main.rs <<'EOF'
const APP: u32 = 1;
fn main() { println!("mode={} val={} app={APP} big={}", dep::mode(), dep::val(), dep::big(4)); }
#[test]
fn sums() { assert_eq!(dep::big(3), 12); }
EOF
echo /target/ > .gitignore
cargo generate-lockfile -q || exit 1
git init -q && gitc add -A && gitc commit -qm init
jj git init --colocate >/dev/null 2>&1
check "init" "jj aivs init --backend reflink"
WS=$R/.jj/aivs/workspaces
check "workspace add a1 a2" "jj workspace add a1 && jj workspace add a2"
check "cargo config written above the workspaces" "grep -q 'rustc-wrapper' $WS/.cargo/config.toml && [ -x $WS/.cargo/aivs-rustc ] && grep -q remap,reuse $WS/.cargo/aivs-rustc"
check "main checkout clean (jj st, git status)" "jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"
check "workspace clean (jj st, git status)" "cd $WS/a1 && jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"

run() { (cd "$WS/$1" && ./target/debug/app); }
build() { local w=$1; shift; (cd "$WS/$w" && env "$@" cargo build > "$W/$w.log" 2>&1); }
deprlib() { ls "$WS/$1"/target/debug/build/dep/*/out/libdep-*.rlib; }

# a1 compiles everything; a2 then reuses the dependency.
check "a1 builds" "build a1"
check "a1 recorded the dep unit" "ls $WS/a1/target/debug/build/dep/*/out/.aivs-rustc-dep-*.json"
check "a1 binary runs" "[ \"\$(run a1)\" = 'mode=plain val=none app=1 big=22' ]"
check "a2 builds" "build a2"
check "a2 reused dep from a1" "grep -q 'dep-[0-9a-f]*: reused from $WS/a1' $W/a2.log"
check "a2 binary runs, same output" "[ \"\$(run a2)\" = 'mode=plain val=none app=1 big=22' ]"
check "dep rlib byte-identical in a1 and a2" "cmp \$(deprlib a1) \$(deprlib a2)"
check "dep rlib has no workspace path" "! grep -q -a '$WS' \$(deprlib a2)"
check "build-script binaries byte-identical" "cmp \$(ls $WS/a1/target/debug/build/dep/*/out/build_script_build) \$(ls $WS/a2/target/debug/build/dep/*/out/build_script_build)"
if command -v dwarfdump >/dev/null; then
  # cargo runs rustc in the workspace root for the workspace's own crates
  # the app's objects, found through the binary's debug map (relative to the workspace)
  cdirs() { (cd "$WS/a2" && for o in $(nm -ap target/debug/app | awk '/ OSO /{print $NF}' | grep '^target/.*/build/app/'); do dwarfdump --debug-info "$o" | grep DW_AT_comp_dir; done); }
  check "debug info: compilation dir is relative (.), never the workspace path" "cdirs | grep -qF '(\".\")' && ! cdirs | grep -qF '$WS'"
  check "debug map: object paths relative" "nm -ap $WS/a2/target/debug/app | grep ' OSO ' | grep -v rustlib | awk '{print \$NF}' | grep -q '^target/' && ! nm -ap $WS/a2/target/debug/app | grep ' OSO ' | grep -q '$WS'"
fi
check "no-op rebuild in both" "build a1 && ! grep -q Compiling $W/a1.log && build a2 && ! grep -q Compiling $W/a2.log"
check "cargo test passes in a2" "cd $WS/a2 && cargo test -q 2>&1 | grep -q '1 passed'"

# Inputs that differ are never reused: an env! dependency, then a generated file in OUT_DIR.
check "a2 with DEP_VAL=x builds" "build a2 DEP_VAL=x"
check "env dependency differs: dep compiled, not reused" "grep -q 'dep-[0-9a-f]*: env-deps differ' $W/a2.log && ! grep -q 'dep-[0-9a-f]*: reused' $W/a2.log"
check "a2 sees DEP_VAL=x" "[ \"\$(run a2)\" = 'mode=plain val=x app=1 big=22' ]"
check "a1 unaffected" "[ \"\$(run a1)\" = 'mode=plain val=none app=1 big=22' ]"
check "a2 with DEP_MODE=fancy builds" "build a2 DEP_MODE=fancy"
check "generated input differs: dep compiled, not reused" "grep -q 'gen.rs differs' $W/a2.log && ! grep -q 'dep-[0-9a-f]*: reused' $W/a2.log"
check "a2 sees DEP_MODE=fancy" "[ \"\$(run a2)\" = 'mode=fancy val=none app=1 big=22' ]"
check "a1 with DEP_MODE=fancy reuses a2's" "build a1 DEP_MODE=fancy && grep -q 'dep-[0-9a-f]*: reused from $WS/a2' $W/a1.log"
check "a1 sees DEP_MODE=fancy" "[ \"\$(run a1)\" = 'mode=fancy val=none app=1 big=22' ]"
check "back to plain in a2: reuses a1's plain build" "build a2 && [ \"\$(run a2)\" = 'mode=plain val=none app=1 big=22' ]"

# A donor whose outputs changed after it recorded them is not used.
check "a1 back to plain" "build a1 && [ \"\$(run a1)\" = 'mode=plain val=none app=1 big=22' ]"
(cd "$WS/a2" && cargo clean -q -p dep)
printf 'x' >> "$(deprlib a1)"
check "changed donor output: dep compiled, not reused" "build a2 && ! grep -q 'dep-[0-9a-f]*: reused' $W/a2.log && grep -q 'Compiling dep' $W/a2.log"
check "a2 binary still right" "[ \"\$(run a2)\" = 'mode=plain val=none app=1 big=22' ]"
(cd "$WS/a1" && cargo clean -q -p dep) && build a1

# Temporary files of a wrapper interrupted (Ctrl-C) while cloning or recording are removed the next
# time the unit runs (tests/reflink-cargo-concurrent.sh scenario 6 interrupts builds for real).
o=$(dirname "$(deprlib a2)"); touch "$o/.aivs-tmp.99999.libdep-0.rlib" "$o/.aivs-rustc-dep-0.tmp.99999"
check "an interrupted wrapper's temporary files are removed" "build a2 DEP_VAL=t && [ -z \"\$(ls -A $o | grep -e '^\\.aivs-tmp\\.' -e '\\.tmp\\.')\" ] && [ \"\$(run a2)\" = 'mode=plain val=t app=1 big=22' ]"
build a2

# A source edit in one workspace rebuilds there only.
sed -i.bak 's/const APP: u32 = 1;/const APP: u32 = 2;/' "$WS/a1/src/main.rs" && rm -f "$WS/a1/src/main.rs.bak"
check "member edit rebuilds a1" "build a1 && grep -q 'Compiling app' $W/a1.log && [ \"\$(run a1)\" = 'mode=plain val=none app=2 big=22' ]"
check "a2 unaffected, no-op" "build a2 && ! grep -q Compiling $W/a2.log && [ \"\$(run a2)\" = 'mode=plain val=none app=1 big=22' ]"
check "jj st sees only the edit" "cd $WS/a1 && [ \"\$(jj st | grep -c '^M ')\" = 1 ] && [ \"\$(git status --porcelain)\" = ' M src/main.rs' ]"
check "a2 still clean" "cd $WS/a2 && jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"

# Settings: reuse off keeps the remap; remap off removes the config (builds are path-dependent again).
check "reuse off" "jj config set --repo aivs.cargo.reuse false && jj workspace add a3 && grep -q \"'remap'\\|remap \\\"\\\$@\\\"\\| remap \" $WS/.cargo/aivs-rustc && ! grep -q reuse $WS/.cargo/aivs-rustc"
check "a3 compiles dep itself, identical bytes" "build a3 && ! grep -q 'reused' $W/a3.log && cmp \$(deprlib a1) \$(deprlib a3)"
check "remap off removes the config" "jj config set --repo aivs.cargo.remap-paths false && jj workspace add a4 && [ ! -e $WS/.cargo ]"
check "a4 builds without the wrapper; dep differs (path-dependent)" "build a4 && [ \"\$(run a4)\" = 'mode=plain val=none app=1 big=22' ] && ! cmp -s \$(deprlib a1) \$(deprlib a4)"
check "remap back on" "jj config set --repo aivs.cargo.remap-paths true && jj config set --repo aivs.cargo.reuse true && jj workspace add a5 && [ -x $WS/.cargo/aivs-rustc ]"

# The wrapper script runs plain rustc when the aivs binary is gone.
sed "s#^aivs=.*#aivs=/nonexistent/aivs#" "$WS/.cargo/aivs-rustc" > "$W/wrapper-copy"; chmod +x "$W/wrapper-copy"
check "wrapper falls back to plain rustc" "$W/wrapper-copy rustc -vV | grep -q '^rustc '"
check "main checkout still clean" "cd $R && jj st | grep -q 'no changes' && [ -z \"\$(git status --porcelain)\" ]"
check "verify" "jj aivs verify"

echo "reflink cargo: $pass passed, $fail failed"
[ -z "${KEEP:-}" ] && rm -rf "$W"
[ $fail = 0 ]
