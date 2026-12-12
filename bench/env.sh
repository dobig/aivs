export PATH=$HOME/.cargo/bin:$HOME/.local/bin:$PATH
export AIVS_HOME=$HOME/aivs-bench/aivs-home
export A=$HOME/aivs/target/release/aivs
export JJ_USER="aivs bench" JJ_EMAIL="bench@localhost"
# jj's cli/build.rs re-runs on VCS state; pin it so builds measure the FS, not jj's version stamping.
export NIX_JJ_GIT_HASH=0000000000000000000000000000000000000000
B=$HOME/aivs-bench
