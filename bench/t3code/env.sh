export B=$HOME/aivs-bench/t3
export PATH=$B/tools/pnpm/bin:$B/tools/node-v26.12.1-linux-x64/bin:$HOME/.local/bin:$HOME/.cargo/bin:$PATH
export COMMIT=dd14848153
export JJ_USER="aivs bench" JJ_EMAIL=bench@localhost
export CI=1   # non-interactive pnpm
export AIVS=$HOME/aivs/target/release/aivs
ms() { echo $(( ($(date +%s%N) - $1) / 1000000 )); }
