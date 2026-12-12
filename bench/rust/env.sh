export B=$HOME/aivs-bench/rust
export SRC=$HOME/rust-project     # never modified: cloned (committed HEAD only)
export PATH=$HOME/.local/bin:$HOME/.cargo/bin:$PATH
export COMMIT=105e075
export JJ_USER="aivs bench" JJ_EMAIL=bench@localhost
export AIVS=$HOME/aivs/target/release/aivs
export CARGO_TERM_COLOR=never
ms() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }
# Linux-buildable part of the cargo workspace: h3-engine/h3-sys/h3-server/h3-cli need objc2/Metal (macOS only)
build() { cargo build -p app-core -p app-server -p app-parity; }
# one-line edits, different per workspace; app-core has a dependent (app-server)
edit() { case $1 in
  1) sed -i 's/const QUEUE_DEPTH: usize = 32;/const QUEUE_DEPTH: usize = 33;/' crates/app-core/src/http.rs ;;
  2) sed -i 's/const MAX_TEXT_CHARS: usize = 7000;/const MAX_TEXT_CHARS: usize = 7001;/' crates/app-server/src/planner.rs ;;
  3) sed -i 's/const MAX_REDIRECTS: usize = 5;/const MAX_REDIRECTS: usize = 6;/' crates/app-core/src/media.rs ;;
esac; }
# units cargo reports as compiled (from a build log)
units() { grep -c '^ *Compiling' "$1"; }
