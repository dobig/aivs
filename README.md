# aivs

aivs gives every AI coding agent its own full copy of your repository, built outputs included,
without paying for N copies. It is a **jj distribution**: one binary, built on `jj-cli` 0.48. It
behaves exactly like [jj](https://jj-vcs.github.io/jj/) and adds copy-on-write agent workspaces.
Each workspace is a separate checkout with `target/` and `node_modules/` already in place. It is
also a git worktree. It costs roughly the space of what the agent changes. When an agent is done,
`jj land` rebases its work onto trunk and removes the workspace. aivs also makes jj safe for agents:
no editor ever opens, `--json` works on every command, and errors have fixed exit codes.

## Install

aivs is a Rust program. Build it with a recent stable toolchain.

### macOS (Apple Silicon or Intel)

Nothing else is needed: no macFUSE, no kernel extension.

```sh
cargo build --release
mkdir -p ~/.local/bin
cp target/release/aivs ~/.local/bin/aivs.new && mv -f ~/.local/bin/aivs.new ~/.local/bin/aivs
ln -sfn ~/.local/bin/aivs ~/.local/bin/jj     # `jj` is aivs; put ~/.local/bin early in PATH
jj --version                                  # jj 0.48.0+aivs.0.1.0
```

`cp` straight onto `aivs` can fail with "Text file busy" while a daemon is running, so the binary is
copied under a new name and then renamed.

### Linux

The same commands. You also need FUSE (`/dev/fuse` and the setuid `fusermount3`, from the `fuse3`
package). Make `jj` a **symlink** to `~/.local/bin/aivs`, not a copy.

The stable workspace path (below) needs unprivileged user namespaces. Ubuntu 23.10 and later block
these unless an AppArmor profile allows them for the binary. An administrator installs the profile
once, as `/etc/apparmor.d/aivs`:

```
profile aivs /home/<you>/.local/bin/aivs flags=(unconfined) { userns, }
```

Without the profile aivs still works: `jj workspace run` falls back to the slower "pid" mode.
Details are in [docs/jj-dist.md §2](docs/jj-dist.md#2-install).

## Quickstart

In any jj repository (`jj git clone <url>`, or `jj git init --colocate` in a git checkout):

```sh
jj aivs init                            # 1. enable aivs; import this checkout as base `main`
jj workspace add agent --count 2        # 2. create copy-on-write workspaces agent1 and agent2
jj workspace run agent1 -- cargo test   # 3. run a command in agent1 (or: jj workspace shell agent1)
jj land agent1                          # 4. rebase its commits onto main, move main, remove it
jj workspace forget agent2              # 5. throw a workspace away without landing it
```

Build the checkout before step 1 if you like: build outputs (`target/`, `node_modules/`, `dist/`)
become part of the base, so every workspace starts with them.

Inside a workspace everything is plain jj and plain git: `jj st`, `jj commit -m …`, `jj diff`,
`git status`, git hooks and `gh` all work. To find a workspace's directory, run
`jj workspace root --name agent1`.

More commands you will use:

| command | what it does |
|---|---|
| `jj workspace add agent --count 10` | create `agent1` … `agent10` in one operation |
| `jj workspace add agent1 -r feature` | start from another revision (any `jj workspace add` option works) |
| `jj workspace list --aivs` (or `jj aivs status`) | the daemon, bases and workspaces |
| `jj aivs overlap --ws agent1` | files agent1 changes that other workspaces, or trunk, change too |
| `jj aivs snapshot agent1 built` then `jj workspace add a2 --base built` | fork new workspaces from a prepared state |
| `jj workspace add --plain ../dir` | an ordinary jj workspace, without aivs |

## What is automatic

You only run `jj aivs init` and `jj workspace add`. aivs does the rest without extra commands:

| what | how |
|---|---|
| **Background daemon** | macOS: any jj command in the repository makes sure the maintenance daemon is running, also after a crash or a reboot. launchd runs it, so it outlives the terminal or agent session that started it; it is not a login item. With `aivs.enabled = false` the next command stops it instead. It stops by itself when the repository or its home is deleted, and writes nothing into them while `rm -rf` runs. Linux: `workspace add`, `run`, `shell` and `land` start the FUSE daemon when it isn't serving the mount. |
| **One copy on disk** (macOS) | Identical files in the checkout, the bases and the workspaces are turned back into one shared copy after they have been unchanged for 30 s. This is the "dedup". |
| **Dependencies compile once** (macOS, Rust) | The daemon builds the base's cargo dependencies once. Workspaces reuse those builds instead of compiling them again. |
| **Path-independent cargo builds** (macOS) | A rustc wrapper makes two workspaces' builds byte-identical, so they can share disk space. |
| **Fast removal** | `forget` and `land` return at once. The tree is deleted in the background. |
| **Bounded operation log** | With many agents, jj's operation log is pruned to `aivs.op-log.max-size` (512M). |
| **Stale workspaces repaired** (agent mode) | When another workspace rewrote this one's commit, the next command updates it. No edits are lost. |
| **Workspaces start from committed work** | If the main checkout has uncommitted changes, new workspaces start from its parent `@-`. |

On macOS the daemon runs at background priority, on efficiency cores, with throttled disk I/O. Its
dependency build pauses while you build. The [guide](docs/guide.md#troubleshooting-and-faq)
explains how to watch it or switch it off.

## How it works

### macOS: APFS clones (`reflink` backend, the default)

* The **base** is an APFS clone (`clonefile`) of your checkout, at `<repo>.aivs/bases/main.tree`.
* Each **workspace** is a clone of the base: an ordinary directory at
  `<repo>.aivs/workspaces/<name>`, next to the repository (`~/src/proj` →
  `~/src/proj.aivs/workspaces/agent1`). A clone shares all blocks until a file is written.
* Creating a workspace is one kernel call, but it costs time per file. For a built Rust project
  (6.9k files, 1.8 GB in `target/`) it took about 160 ms. For a pnpm monorepo with 260k files
  (301k entries including `node_modules`) it took **15–26 s**. The kernel clone of about 50 µs per
  entry is nearly all of that, and APFS can't run clones in parallel.
* Clones keep mtimes, so `jj st`, `git status` and `cargo build` find a fresh workspace unchanged.
  In the Rust project above, a new workspace's `cargo build` was a no-op.
* Hard links inside the checkout (pnpm `file:` packages) are recreated in every workspace.
* `jj workspace run` runs in the workspace's own directory. There is no stable path on macOS.

### Linux: FUSE (`fuse` backend, the default)

* The base is imported into a content-addressed store under `<repo>/.jj/aivs`.
* One FUSE daemon serves every workspace at `<repo>/.jj/aivs/mnt/<name>`. Creating a workspace is
  O(1): 70–110 ms including jj, whatever the size of the repository.
* `jj workspace run` and `jj workspace shell` show the workspace at one **stable path**,
  `<mnt>/ws`, in a private mount namespace. So absolute paths in caches (rustc incremental,
  `tsbuildinfo`) are the same in every workspace.
* The daemon records which files changed, so `jj st` doesn't walk the tree. In a monorepo with
  about 200k files per workspace, `jj st` took about 11 ms instead of about 42 ms.
* `jj aivs gc` frees space. It runs concurrently with writes.

`--backend reflink` also works on Linux (btrfs, XFS with reflink=1, bcachefs), without dedup or the
maintenance daemon. That combination has not been run yet.

## Agents

When jj runs without a terminal (an agent, a script or CI), or with `AIVS_AGENT=1`, it never waits
for a human:

```sh
jj describe                    # fails at once: exit 4, interaction_required, with
                               #   "suggested_command": "jj describe -m \"<message>\""
jj st --json                   # one JSON document (also log, diff, op log, workspace list, …)
jj aivs overlap --ws agent1 --json
jj land agent1 --json          # exit 5 + conflicted paths if it would conflict; nothing changed
```

The editor, the diff and merge editors and the pager are off. Errors are one JSON object on stderr.
Each error category has a fixed exit code. Many agents can run `jj land` at the same time. See
[docs/agent.md](docs/agent.md).

## Documentation

| document | for |
|---|---|
| [docs/guide.md](docs/guide.md) | **User guide**: concepts, layout, everyday workflow, dedup safety, cargo reuse, pnpm notes, performance, every setting, troubleshooting |
| [docs/agent.md](docs/agent.md) | Agent mode: JSON documents, error codes, stale recovery, `overlap`, `land` |
| [docs/jj-dist.md](docs/jj-dist.md) | Design and engineering record: how it is built on jj, tests, benchmarks, git colocation, hardening, macOS (§12) |
| [docs/phase0-findings.md](docs/phase0-findings.md), [phase1](docs/phase1-results.md), [phase1-ns](docs/phase1-ns-results.md), `docs/bench-*.md` | History and early benchmarks |

## License

See [LICENSE](LICENSE).
