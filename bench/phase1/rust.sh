# Phase-1 project hooks: Rust (clone of rust-project @105e075). Sourced by aivs-arm.sh and inside `aivs run`.
source $HOME/aivs/bench/rust/env.sh
PROJ=rust; SRC=$HOME/rust-project
READY_STEPS="build"          # per new workspace
PREP_STEPS="build"           # arm B: once, in the prep workspace, then snapshotted
AFTER_EDIT_STEPS="build:rebuild build:noop"
