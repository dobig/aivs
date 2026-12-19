# aivs

Incremental, isolated workspaces for AI coding agents, as a **jj distribution**: one binary built on
`jj-cli` 0.48 that behaves exactly like jj, plus copy-on-write agent workspaces. N workspaces of a built
repo (including `target/`, `node_modules/`) cost roughly one copy plus their deltas, are created in O(1),
and every agent sees its workspace at the same stable path.

## Install

```sh
cargo build --release
cp target/release/aivs ~/.local/bin/aivs.new && mv -f ~/.local/bin/aivs.new ~/.local/bin/aivs
ln -sfn ~/.local/bin/aivs ~/.local/bin/jj     # must be a symlink (AppArmor userns profile is on the aivs path)
```

## Usage

```sh
jj git clone <url> proj && cd proj
cargo build                         # optional: outputs become part of the base
jj aivs init                        # import this checkout as base `main`, enable aivs for the repo
jj workspace add agent1             # O(1) CoW workspace at .jj/aivs/mnt/agent1 (daemon auto-starts)
jj workspace add agent2 -r main
jj workspace run agent1 -- cargo test       # run at the stable path <mnt>/ws (private namespace)
jj workspace run agent1 -- git status       # colocated repo: each workspace is a git worktree
jj workspace shell agent2
jj st / jj diff / jj commit / jj rebase …   # plain jj, in any workspace
jj workspace list --aivs            # daemon, bases, workspaces
jj workspace forget agent1          # also deletes the CoW workspace
jj aivs snapshot agent2 built && jj workspace add agent3 --base built   # fork a built state
jj aivs gc | verify | du | status   # store maintenance
```

In a git-colocated repo (jj's default `jj git clone`, or `jj git init --colocate` in a git checkout) every aivs
workspace is also a real **git worktree**: `git status/diff/commit/switch/stash`, git hooks and `gh` work in it
(at `<mnt>/<ws>` and at the stable path), `git worktree list` shows it, and it is still created in O(1): the git
index is generated once per base and hard-linked into each worktree (docs/jj-dist.md §9).
`--no-colocate` skips the worktree.

Many agents: `jj workspace add agent --count 100` creates agent1..agent100 in one jj operation. The operation log
is bounded automatically (`aivs.op-log.max-size`, default 512M of views; `jj aivs op-prune`), every workspace
keeps working across a prune, and the default `jj log` hides agents' untouched working-copy commits (§10).
gc runs concurrently with writes (it never waits for them and never blocks the mount), and directory listings
are cached by the kernel (`git status` in a big repo at native speed; `--dir-cache perws` if you need pid mode).

`jj workspace add --plain <path>` makes a regular jj workspace; repos without `aivs.enabled` are untouched.

## macOS

`cargo build --release` works on a Mac with nothing extra installed (Apple Silicon and Intel). There,
`jj aivs init` picks the **reflink backend**: the base is an APFS clone (`clonefile`) of the checkout
and every workspace is a clone of the base, a plain directory at `<repo>.aivs/workspaces/<name>`
next to the repository (`~/src/proj` → `~/src/proj.aivs/workspaces/agent1`; the aivs home, with
bases, logs and the dedup quarantine, is `~/src/proj.aivs`; it must be on the repository's volume,
which `init` checks: `--home` picks another place). No path of a workspace contains `.jj` or `.git`:
tools such as Tailwind's scanner stop honouring `.gitignore` below such a component. Repositories set
up before keep their `.jj/aivs`. No macFUSE is involved. **All you run is `jj aivs init` and `jj workspace add`**; the rest is automatic.
The flow above is the same (`init`, `workspace add/run/shell/forget/remove`, `st`/`commit`,
`list --aivs`, `aivs snapshot`, `--from`, `--count`, `land`, `overlap`, colocated git worktrees). The
differences:

* `workspace run` runs in the workspace's own directory. There is no stable `<mnt>/ws` path, and
  pid and ns modes don't exist. Cargo builds are made path-independent anyway (below).
* Creating a workspace is O(files) in the kernel, but fast: about 160 ms for a built Rust project with
  1.8 GB and 6.9k files in `target/`; a few seconds for a pnpm monorepo with 260k files including
  `node_modules` (docs/jj-dist.md §12, field test). Removing one (`forget`, `land`) returns at once:
  the tree is renamed into the home's trash and deleted in the background.
* **Workspaces start from committed work.** If the checkout's `@` has uncommitted changes at `init`,
  new workspaces start from its parent `@-` (with `@-`'s files), so those changes never flow into
  workspaces (`-r`/`--base` still choose explicitly). `jj land` refuses to move another workspace's
  working-copy commit onto trunk (`--allow-working-copies` overrides).
* Hard links inside the checkout (pnpm `file:` packages linked into `node_modules/.pnpm`) stay one
  file in every workspace. Five such workspaces cost about 13 MB of real disk. A fresh
  workspace's `cargo build` is a no-op, because clones keep mtimes.
* `jj st` uses jj's normal scan (or Watchman, if `fsmonitor.backend` is set). There is no dirty set.
* **A background maintenance daemon keeps it at one copy.** Any jj command in the repository makes
  sure one daemon per repository runs (it starts after `init`, again after a crash or a reboot; no
  launchd agent). It runs at background priority (efficiency cores, throttled I/O), so builds don't
  notice it, and stops when the repository is gone. It **dedups**: files written after a workspace
  was created (two agents' identical `target/` artifacts, the same edit) are replaced by APFS clones of
  one copy, across the main checkout, the bases, the warm build and every workspace, once they have
  been unchanged for 30 s (never a hard link; mode, owner, mtime, xattrs and flags kept, so `jj st`,
  `git status` and cargo see no change; never files open in a process, `.jj`/`.git`, or files in a
  workspace while it is being written to). A replaced file is never deleted at once: it waits in a
  quarantine (`<home>/.aivs-dedup-quarantine`) for 10 min (`aivs.dedup.grace`) and while any
  process holds it, and goes back to its path if someone wrote to it meanwhile; if both it and the
  path changed, both are kept and `jj aivs status` says so (`jj aivs dedup --recover`). And it **warms** the base: it builds the base's cargo
  dependencies once (below; the root Cargo project, or in a monorepo without one the nested ones
  such as `native/<crate>`), again when `Cargo.lock`, the toolchain or the base change. `jj aivs status`
  (or `jj workspace list --aivs`) shows what it does, also while a long pass runs (log: `<home>/maint.log`). Off switches:
  `aivs.auto.dedup = false`, `aivs.auto.warm = false`. `jj aivs dedup` still runs a pass by hand
  (`--dry-run`, `--json`, `--watch`), and `jj aivs gc` runs one. `du` has nothing to do (measure space
  with `df`); `mount` and `umount` don't apply.
* **Cargo builds are path-independent, and dependencies compile once.** aivs writes
  `<home>/workspaces/.cargo/config.toml` (outside every workspace and the checkout, so `jj st` and `git status` stay
  clean; the main checkout is not affected), which gives every `cargo` run inside a workspace a rustc
  wrapper. It remaps the workspace path to `.`, so two workspaces building the same code produce
  byte-identical rlibs, objects and proc-macros (dedup shares them all). The daemon builds the base's
  dependencies once through the wrapper (by hand: `jj aivs warm`); when a workspace
  then needs a registry/git dependency built from identical inputs (checked by content hash), the
  warm build's outputs are cloned instead of compiled: each workspace's clean build of this repository
  adds 0.3 GB instead of 2.7 GB, and takes 62 s instead of 80 s on a busy machine (the rest is the
  workspace's own crate and running build scripts). Only bases imported from your own checkout
  (`init`, or `import --trust`; never a directory inside an aivs workspace, however it is named) can be warmed; agent workspaces and their snapshots are never donors, so an agent
  can't plant code that other workspaces run. `aivs.cargo.reuse-from-workspaces = true` also reuses
  between workspaces, for setups where every workspace trusts every other one. Crates that embed
  their workspace's paths (`env!("OUT_DIR")`) are never reused. Off switches: `aivs.cargo.reuse =
  false`, `aivs.cargo.remap-paths = false` (at the next `jj workspace add`). Details and residual risks:
  [docs/jj-dist.md §12](docs/jj-dist.md#path-independent-cargo-builds-dependency-reuse).
* `--backend fuse` needs a build with `--features macfuse` (macFUSE installed, `PKG_CONFIG_PATH=/usr/local/lib/pkgconfig`)
  and macFUSE's **kernel extension**, which must be allowed by the user. That path is not tested yet.
  See [docs/jj-dist.md §12](docs/jj-dist.md#12-macos-reflink-backend-optional-macfuse).

Linux is unchanged: `auto` means FUSE there, and `--backend reflink` also works on btrfs, XFS
(reflink=1) and bcachefs.

## For agents

jj from an agent, script or CI job (no terminal, or `AIVS_AGENT=1`) never waits for a human:

```sh
jj describe                      # fails at once: exit 4, {"error":{"code":"interaction_required",
                                 #   "suggested_command":"jj describe -m \"<message>\"",...}} on stderr
jj st --json                     # one JSON document; also log, diff, op log, workspace/bookmark list, resolve --list
jj aivs overlap --ws agent1      # files agent1 changes that other workspaces (or trunk, since agent1 forked) change too
jj land agent1 --json            # rebase onto main, move main, remove the workspace; exit 5 + paths on conflict
                                 #   (exit 1 land_includes_working_copy: it would land another workspace's @)
```

Editors, diff/merge editors and the pager are off, errors are JSON with a fixed exit code per category,
and a workspace made stale by another agent is updated automatically without losing edits. `jj land` is
safe when many agents land at once. Details, schemas and error codes: [docs/agent.md](docs/agent.md).

Docs: [docs/agent.md](docs/agent.md) (agent mode, JSON, overlap, land); [docs/jj-dist.md](docs/jj-dist.md) (design, upstream vs custom, tests, benchmarks, git colocation, hardening: gc, readdir cache, many workspaces, limitations, macOS);
history: [phase 0](docs/phase0-findings.md), [phase 1](docs/phase1-results.md),
[phase 1-ns](docs/phase1-ns-results.md).
