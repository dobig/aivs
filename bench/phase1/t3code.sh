# Phase-1 project hooks: t3code (clone @dd14848153, node 26.12.1 / pnpm 12.14.0). Sourced by aivs-arm.sh and inside `aivs run`.
source $HOME/aivs/bench/t3code/env.sh
PROJ=t3code; SRC=$HOME/t3code
build() { pnpm exec vp run --filter "./apps/*" --filter "!@t3tools/desktop" build; }
# The pnpm store is a top-level dir of the mount (its own workspace): content goes to the CAS, and
# pnpm's hardlinks from it into node_modules are cross-workspace links (no EXDEV in phase 1).
install() { pnpm install --frozen-lockfile --store-dir "$AIVS_MNT/pnpm-store"; }
typecheck() { pnpm typecheck; }
edit() { case $1 in
  1) sed -i 's/GUEST_NAME_MAX_LENGTH = 40;/GUEST_NAME_MAX_LENGTH = 41;/' packages/contracts/src/guestShare.ts ;;
  2) sed -i 's/DEFAULT_PORT = 3773;/DEFAULT_PORT = 3774;/' apps/server/src/config.ts ;;
  3) sed -i 's/THREAD_SEARCH_QUERY_MAX_LENGTH = 200;/THREAD_SEARCH_QUERY_MAX_LENGTH = 201;/' packages/contracts/src/threadSearch.ts ;;
esac; }
READY_STEPS="install typecheck build"
PREP_STEPS="install typecheck build"
AFTER_EDIT_STEPS="typecheck:retypecheck build:rebuild build:noop"
