# aivs user guide

This guide is for people who use aivs: developers who run AI agents on a repository, and the
scripts that drive them. For installation and a five-command quickstart, see the
[README](../README.md). For how aivs is built, see [jj-dist.md](jj-dist.md). For the JSON
interface, see [agent.md](agent.md).

Contents:
[Concepts](#concepts) ·
[Directory layout](#directory-layout) ·
[Everyday workflow](#everyday-workflow) ·
[Many agents](#many-agents) ·
[Reading the status](#reading-the-status) ·
[Dedup and its safety model](#dedup-and-its-safety-model) ·
[Cargo builds and reuse](#cargo-builds-and-reuse) ·
[pnpm and node](#pnpm-and-node) ·
[Performance](#performance) ·
[Configuration reference](#configuration-reference) ·
[Troubleshooting and FAQ](#troubleshooting-and-faq) ·
[Limitations](#limitations)

## Concepts

| term | meaning |
|---|---|
| **checkout** | Your own jj working copy of the repository (jj calls it the `default` workspace). aivs never changes its files. |
| **base** | A frozen copy of a directory tree, usually your checkout, with build outputs. `jj aivs init` makes the base `main`. Workspaces are created from a base. Bases never change. To refresh one, remove it and import again. |
| **workspace** | An agent's own copy of a base. It is a real jj workspace with its own `@`, and in a colocated repo also a git worktree. Writes in one workspace never show up in another. |
| **home** | The directory where aivs keeps bases, workspaces (on macOS), logs and daemon state. |
| **trunk** | The bookmark that work lands on: `aivs.trunk`, else `main`. |
| **land** | `jj land <ws>`: rebase the workspace's commits onto trunk, move the trunk bookmark, remove the workspace. It is one atomic step. If it would conflict, nothing changes. |
| **backend** | How workspaces are made. `reflink`: APFS clones (macOS default). `fuse`: a FUSE file system over a content-addressed store (Linux default). |
| **daemon** | A background process per home. macOS: the *maintenance daemon* (dedup and warm). Linux: the *FUSE daemon*, which serves the workspaces. |
| **trusted base** | A base made from your own checkout (`jj aivs init`, or `jj aivs import --trust`). Only trusted bases supply cargo builds to other workspaces. |
| **warm build** | The daemon's build of a trusted base's cargo dependencies, kept for workspaces to reuse. |

A workspace's `@` starts on top of the commit the base was imported from. If your checkout had
uncommitted changes at `jj aivs init`, new workspaces start from its parent `@-`. Your
uncommitted changes then never reach agents. Use `-r`, `--base` or `--from` to choose the start
explicitly.

## Directory layout

### macOS (reflink)

The home sits **next to** the repository, on the same APFS volume:

| path | what |
|---|---|
| `~/src/proj` | your checkout (unchanged) |
| `~/src/proj.aivs/workspaces/<ws>` | the workspaces. `jj workspace root --name <ws>` prints the path. |
| `~/src/proj.aivs/workspaces/.cargo/` | the rustc wrapper config. It applies to every workspace and to nothing else. |
| `~/src/proj.aivs/bases/` | base trees (`<name>.tree`), warm builds (`<name>.warm`), metadata |
| `~/src/proj.aivs/.aivs-dedup-quarantine/` | replaced files waiting for their grace period, and the journal |
| `~/src/proj.aivs/trash/` | removed workspaces being deleted in the background |
| `~/src/proj.aivs/maint.json`, `maint.log` | the daemon's state (for scripts) and log |
| `~/src/proj.aivs/warm-<base>.log` | cargo's output of the last warm build |

No workspace path contains `.jj` or `.git`. This matters: some tools, such as Tailwind's
scanner, stop honouring `.gitignore` below such a directory. `jj aivs init` checks that the home
is on the checkout's volume, because clones can't cross volumes. If it isn't, choose another
place with `--home <dir>`. Repositories set up by an older aivs keep their home in
`<repo>/.jj/aivs`. Nothing is migrated.

### Linux (FUSE)

| path | what |
|---|---|
| `<repo>/.jj/aivs/` | the home: store, bases, workspace headers, `daemon.log`, control socket |
| `<repo>/.jj/aivs/mnt/<ws>` | each workspace, on the FUSE mount |
| `<repo>/.jj/aivs/mnt/ws` | the stable path. Inside `jj workspace run/shell` it shows the workspace you entered. |

## Everyday workflow

### Set up once

```sh
cd ~/src/proj
cargo build          # optional: build outputs become part of the base
jj aivs init         # import the checkout as base `main`; set aivs.enabled = true
```

`jj aivs init` options: `--base NAME` (default `main`), `--backend auto|fuse|reflink` (default
`auto`), `--home DIR`, `--warm` (macOS: build the dependencies right away instead of in the
background), `--no-base`, and `--move` (FUSE: move the files into the store instead of copying
them).

### One workspace, by hand

```sh
jj workspace add agent1                  # from base main, on top of its commit
jj workspace run agent1 -- cargo test    # run one command in it
jj workspace shell agent1                # an interactive shell in it ($SHELL)
cd "$(jj workspace root --name agent1)"  # or just go there: every jj and git command works
jj st && jj commit -m "fix parser"
cd ~/src/proj
jj land agent1                           # rebase onto main, move main, remove the workspace
```

`jj workspace shell <ws>` only starts `$SHELL`; its usage has no command argument. To run a
command, use `jj workspace run <ws> -- <cmd>`. Without a command, `run` also starts `$SHELL`. Both
accept `--cd <subdir>` and `--no-cd`. `jj aivs run` and `jj aivs shell` are the same commands.

Landing moves the `main` bookmark. It doesn't move your checkout's `@`. To work on top of what
landed, run `jj new main` in the checkout.

To drop a workspace without landing it, run `jj workspace forget agent1`. The workspace's files are
deleted. `jj workspace remove agent1` (jj 0.48) first snapshots the workspace, then does the same.

### Other ways to start a workspace

| command | starts from |
|---|---|
| `jj workspace add a1` | base `aivs.default-base` (`main`), on the base's commit |
| `jj workspace add a1 -r feature` | the same files, with `@` on top of `feature`. jj's checkout writes the difference. |
| `jj workspace add a1 --base built` | another base |
| `jj workspace add a1 --from a0` | a zero-copy snapshot of workspace `a0`, including its uncommitted files and build outputs. `@` goes on top of `a0`'s `@`. |
| `jj workspace add a1 --no-colocate` | no git worktree |
| `jj workspace add --plain ../dir` | an ordinary jj workspace (no aivs) |

Like any jj command, `jj workspace add` first snapshots the workspace you run it in. jj's warning about
files it left out there ("Refused to snapshot some files", for a new file over 1 MiB) is not printed for this
command, because it doesn't concern the new workspace. `jj st` still shows it.

A prepared base saves every agent the same setup:

```sh
jj workspace add prep
jj workspace run prep -- sh -c 'pnpm install && pnpm build'
jj aivs snapshot prep built && jj workspace forget prep
jj workspace add agent1 --base built       # starts with node_modules/ and dist/
```

`jj aivs base list` lists bases, and `jj aivs base rm <name>` removes one that no workspace uses.

### Agents

A script or agent runs the same commands. Without a terminal jj is in *agent mode*: no editor,
no pager, errors as JSON with fixed exit codes, and stale workspaces repaired automatically.
[agent.md](agent.md) has the details. A typical agent loop:

```sh
jj workspace add "$NAME"
cd "$(jj workspace root --name "$NAME")"
# … edit, build, test …
jj commit -m "what I did"
jj aivs overlap --ws "$NAME" --json          # optional: anyone else on the same files?
jj land "$NAME" --json                       # exit 5 on conflict: nothing was changed
```

## Many agents

### Creating many at once

```sh
jj workspace add agent --count 10            # agent1 … agent10, in one jj operation
jj workspace add agent --count 5 --start 11  # agent11 … agent15
```

`--count` registers all the workspaces in a single operation, which keeps the operation log small.
aivs also prunes the operation log by itself (`aivs.op-log.*`). With many workspaces the default
`jj log` hides agents' untouched working-copy commits.

### Who else is editing my files: `jj aivs overlap`

```sh
jj aivs overlap                  # every file changed in two or more workspaces
jj aivs overlap --ws agent2      # only agent2's files that someone else changes too
jj aivs overlap --exit-code      # exit 1 if there is any overlap
```

Example output from a run with two workspaces that both edited `README`:

```
1 file(s) changed in more than one workspace (trunk main e5bf2291a989; reflink backend: committed and snapshotted changes only (edits no jj command has seen yet are not included)):
  README  agent1 (committed), agent2 (committed)
```

Trunk counts too. If another agent already landed a change to a file this workspace also
changes, the file is listed with `main (trunk)`, and landing will conflict there. On macOS,
overlap sees only what jj has snapshotted, so run `jj st` in a workspace first to include its
latest edits. On Linux the FUSE daemon also reports edits that jj hasn't seen yet.

### Landing, and what to do on a conflict

`jj land <ws>` (or `jj land` inside the workspace) does this:

1. Snapshots the workspace, so unsaved edits land too.
2. Rebases `trunk..@` onto trunk. An empty `@` is left out.
3. Refuses if those commits include another workspace's working-copy commit, such as your
   checkout's `@` (`land_includes_working_copy`). That commit holds someone's uncommitted work.
   `--allow-working-copies` overrides.
4. Aborts if any rebased commit has a conflict. Nothing is written.
5. Otherwise moves trunk and removes the workspace (`--keep` keeps it, on a new empty `@`).

Lands are serialized by a lock, so many agents can land at once. `--push` pushes trunk afterwards.

A conflict looks like this. A person sees exit code 1, and agent mode gives exit 5:

```
Error: Landing agent2 onto main would conflict in 1 file(s): README; nothing was changed
Hint: Rebase the workspace onto main and resolve the conflicts there, then land again.
```

Resolve it in the workspace and land again:

```sh
jj workspace run agent2 -- jj rebase -b @ -d main   # the conflict is now in agent2's commit
jj workspace run agent2 -- jj resolve --list        # README    2-sided conflict
# edit README to the merged content, then:
jj workspace run agent2 -- jj squash                # move the resolution into the conflicted commit
jj land agent2
```

The `jj squash` step matters. While the conflicted commit is still in the set, `land` refuses
again, even if `@` on top of it is resolved.
If the workspace's work is in `@` itself (the agent used `jj describe -m` rather than `jj commit`),
the conflict is in `@`, and editing the files resolves it without a squash.

## Reading the status

`jj aivs status` and `jj workspace list --aivs` print the same report. Here is one from a macOS
repository, taken a few seconds after two workspaces were edited:

```
home:   /private/tmp/aivsdoc/proj.aivs
backend: reflink; workspaces in /private/tmp/aivsdoc/proj.aivs/workspaces
daemon: running, pid 60812; dedup + warm; 2 changes waiting for their quiet period; replaced 0 files, reclaimed ~0.0 KB since it started; log /private/tmp/aivsdoc/proj.aivs/maint.log
bases:
  main                     commit e5bf2291a989
workspaces:
  agent1                   base main                 jj workspace agent1 @ ee19c187464c, git worktree agent1
  agent2                   base main                 jj workspace agent2 @ 95f0647e0c12, git worktree agent2
```

The `daemon:` line is a list of parts separated by `;`:

| part | meaning |
|---|---|
| `running, pid N` / `not running (the next jj command … starts it)` / `off (…)` | whether it runs, and whether it is switched off (`aivs.auto.*`, or `aivs.enabled = false`) |
| `dedup + warm` | which jobs are on |
| `first full pass` / `first full pass running for N s: <phase>, N files scanned, …` | the scan every daemon does when it starts (see [FAQ](#what-does-first-full-pass-mean)) |
| `N changes waiting for their quiet period` | changed files that aren't 30 s old yet |
| `N files to retry`, `N files blocked (open or in a busy workspace)` | files it couldn't replace yet. It tries again later. |
| `warming base main (paused while workspaces build)` | the dependency build is running, or paused because you are building |
| `caught up` | nothing left to do |
| `replaced N files, reclaimed ~X since it started` | totals since this daemon started |
| `N replaced files (X) in quarantine` | old copies still on disk for their grace period |
| `deleting N removed workspace(s)/base(s) in the background` | the trash is being emptied |
| `base main warm (N units)` / `warming base main failed: … (see …warm-main.log)` | the warm build's state |

A `dedup quarantine:` line appears when the quarantine holds files. If it says **CONFLICTS**, read
the next section.

A workspace line shows the name, its base, the jj workspace and its `@`, and the git worktree. If a
line says `not in the repo view (forgotten?)`, the directory exists but jj no longer knows the
workspace.

On Linux the report has a `mount:` line instead (`mounted, daemon pid N`, or `not mounted`).

For scripts: `jj workspace list --json` (with `dedup_quarantine`), and on macOS
`<home>/maint.json` (`caught_up`, `pending`, `progress`, `quarantine_files`, `quarantine_conflicts`,
`warms`, …).

## Dedup and its safety model

*macOS only.* A clone shares blocks with its base only until a file is written. After that, two
agents building the same dependencies, or making the same edit, write two copies of identical
files. The daemon finds such files and makes them share one copy again, using APFS clones. It
looks in the checkout, the bases, the warm builds and every workspace.

### What it promises, in plain words

* **Your files never change.** Content, mode, owner, mtime, extended attributes and flags stay the
  same. The file is a clone, never a hard link, so a later write to one copy doesn't affect the
  other. `jj st`, `git status` and cargo see no change. git re-reads a replaced file once, because
  its inode changed, and then prints the same result.
* **It only touches files that are at rest.** A file must be unchanged for 30 s
  (`aivs.dedup.quiet-period`) and at least 4 KiB in size (`aivs.dedup.min-size`). It must not be
  open in any of your processes, and it must have only one link. `.jj`, `.git`, immutable,
  append-only and compressed files are never touched. A workspace where files are changing
  counts as busy: its files can be the source copy, but they aren't replaced.
* **It checks before and after.** Before the swap it compares the clone with the file byte for
  byte. The swap itself is atomic. Afterwards it checks again whether anyone wrote to the old file
  or holds it open for writing. If so, it swaps the two back at once.
* **Nothing is deleted right away.** The old file goes into a quarantine (`<home>/.aivs-dedup-quarantine`)
  for at least 10 minutes (`aivs.dedup.grace`, 600 s), and for as long as any process holds it.
  If someone wrote to it in that time, it goes back to its path.
* **Crashes are safe.** Every replacement is written to a journal first, and the next pass finishes
  or undoes it.

### When both versions changed: conflicts

Rarely, a process writes to the old file through a descriptor it opened just before the swap,
*and* writes to the path again, within a fraction of a second. aivs then doesn't guess: it keeps
**both** versions and reports a conflict. `jj aivs status` shows
`N CONFLICTS (a replaced file and its path both changed): jj aivs dedup --recover`. Conflicts are
never resolved automatically.

```sh
jj aivs dedup --recover                  # list the quarantine: id, state, path, size, age
jj aivs dedup --recover --restore ID     # swap: the quarantined version goes to the path,
                                         #   what was there takes its place in quarantine
jj aivs dedup --recover --discard ID     # delete the quarantined version
```

`--restore` overwrites nothing, so running it again swaps back. Entries in state `held` are
waiting out their grace period and need nothing from you. Listing an entry looks like this:

```
1a28fdbbb9ced8c-0 held     /…/proj.aivs/workspaces/d2/out.bin (3.0 MB, 0 s ago)
```

### What is not covered

A process that aivs can't inspect (another user's process, without root) and that keeps a file
open for longer than the grace period can lose a write made after the old copy was deleted. This
is the same as with any deleted file. The full analysis is in
[jj-dist.md §12, Safety](jj-dist.md#dedup-jj-aivs-dedup).

### By hand

The daemon makes manual runs unnecessary, but they work next to it, because passes take turns:

```sh
jj aivs dedup --dry-run        # what would be replaced
jj aivs dedup                  # one pass now (also: jj aivs gc)
jj aivs dedup --watch          # foreground watcher, for when the daemon is off
```

Options: `--min-size`, `--quiet-period`, `--grace`, `--include-busy`, `--all` (list every group),
`--json`.

## Cargo builds and reuse

*macOS (reflink), Rust only.* There is no stable path on macOS, so every workspace builds at its
own absolute path. rustc writes that path into what it builds. aivs fixes this with a rustc
wrapper. `jj aivs init` writes `<home>/workspaces/.cargo/config.toml`, and cargo picks it up for
every build inside a workspace: through `jj workspace run`, an agent's shell or an IDE. Your
checkout, your `~/.cargo/config.toml` and your environment are not changed.

| feature | what it does | setting |
|---|---|---|
| **Path remapping** | Two workspaces building the same code produce byte-identical rlibs, objects and proc-macros, so dedup can share them. | `aivs.cargo.remap-paths` (true) |
| **Warm build** | The daemon builds each trusted base's registry and git dependencies once, at background priority, and pauses while you build. It runs again when `Cargo.toml`, `Cargo.lock`, the toolchain or the base change. | `aivs.auto.warm` (true) |
| **Reuse** | When a workspace compiles a dependency whose inputs (sources, flags, environment, dependencies) hash the same as in the warm build, the wrapper clones the warm build's outputs instead of compiling. | `aivs.cargo.reuse` (true) |

Your own crates are never reused: they are incremental and they are what the agent edits. Crates
that embed their workspace's path (`env!("OUT_DIR")`) are detected and never reused.

### Trust: who may supply builds

Reusing a build means running code that someone else compiled. An agent could compile other code
into its own build directory and label it as a normal dependency. So by default only **trusted
bases** supply builds:

* `jj aivs init` trusts the base it makes from your checkout.
* `jj aivs import --trust <dir>` trusts a directory you vouch for. It refuses any directory inside
  an aivs workspace or home, also when the path is reached through a symlink or firmlink.
* Bases from `jj aivs snapshot` or `--from` are **untrusted**. `jj aivs warm` refuses them unless
  you pass `--trust`.
* Workspaces are never donors.

`jj aivs base list` shows which bases are `trusted`. This assumes agents can't write to the aivs
home, the toolchain or `$CARGO_HOME`.

If every workspace trusts every other one (a single agent, or agents whose code you would run
anyway), `aivs.cargo.reuse-from-workspaces = true` also reuses between workspaces. Then a
dependency change made in one workspace compiles only once.

### Notes

* Settings under `aivs.cargo.*` take effect at the next `jj workspace add`.
* `jj aivs warm [--base B] [--tests] [-- --release]` warms by hand or with other cargo arguments.
  The daemon then keeps those arguments.
* A `RUSTC_WRAPPER` in the environment, or a `build.rustc-wrapper` in the repository's own
  `.cargo/config.toml`, wins over aivs' wrapper: builds are then path-dependent and nothing is
  reused. Use `AIVS_RUSTC_WRAPPER=sccache` to chain another wrapper. `init` and `workspace add`
  warn about these cases.
* Monorepos without a root `Cargo.toml` are fine. The warm build covers up to 8 nested Cargo
  projects, at most 4 levels down (not in `node_modules`, `target` or hidden directories).
* `AIVS_RUSTC_DEBUG=1` logs every reuse decision to stderr.

## pnpm and node

* **Hard links are kept.** pnpm `file:` packages hard-link a module's sources into
  `node_modules/.pnpm`. A plain clone would split each such pair into two files. aivs records the
  base's hard-link groups at import and recreates them in every workspace, so an edit to the
  module source reaches the injected copy, in that workspace only. Tools that replace files
  instead of writing them (an editor's atomic save, `git checkout`) break such links, as they do
  in a normal checkout.
* **No `.jj` or `.git` in workspace paths.** Tailwind v4's scanner (`@tailwindcss/oxide`) stops
  honouring `.gitignore` when the path it scans contains a `.jj` or `.git` component. With
  workspaces under `.jj/aivs/` it scanned 2,062,298 files (147 s, 44 GB of memory) instead of
  2,463 files (0.3 s), and produced different CSS. That is why the macOS home sits next to the
  repository. If your repository still uses `<repo>/.jj/aivs` from an older aivs, re-create the
  setup with the new layout (see [FAQ](#how-do-i-remove-aivs-from-a-repository)).
* Node's module resolution walks up the directory tree. From `<repo>.aivs/workspaces/<ws>` it no
  longer reaches the main checkout's `node_modules`.
* **Absolute-path caches are per workspace.** `tsbuildinfo`, `node_modules/.cache` and similar
  record the workspace's absolute path. The rustc wrapper does not cover them.
* A base taken after `pnpm install` gives every workspace `node_modules` for free. Use `jj aivs
  snapshot` (see [Other ways to start a workspace](#other-ways-to-start-a-workspace)).

## Performance

All numbers come from the measurements in [jj-dist.md](jj-dist.md), with the conditions given
there. They are not promises. Machines that were loaded by other jobs are marked.

### macOS (M3 Ultra or Apple Silicon, macOS 26, APFS)

| what | result | conditions |
|---|---|---|
| `jj aivs init` | 1.03 s | this repository, 6,894 files, 1.8 GB `target/release` |
| `jj workspace add` | 156–177 ms | same |
| disk for 5 workspaces | +13.2 MB (`df`); `du` reports 9.1 GB | same |
| first `cargo build` in a new workspace | no-op, 0.55 s | same |
| `jj aivs init` | 27.1 s | pnpm monorepo, 36k tracked files, 301k entries with `node_modules` |
| `jj workspace add` | **15–26 s** | same; the kernel clone is 13.6–24.6 s of it (~50 µs per entry); load 5–12 |
| `jj workspace forget` | 0.3–1.0 s | same; the trash emptied in ~35 s in the background |
| web build in a fresh workspace | 20.0 s (main checkout: 16.1 s) | same |
| daemon caught up after starting | 14 min (first full pass 476 s, 11,732 files replaced; warm 238 s) | same |
| warm build | 74.2 s, 2.4 GB | this repository, debug profile, load 8–14 |
| clean workspace build, without / with warm base | 82.6 s / 61.5 s | same |
| disk added by that build, without / with warm base | 2,727 / 346 MiB | same |
| three workspaces building, after the daemon caught up | 352 MiB of their 10.2 GB stored only once | this repository; daemon caught up 353–455 s after the last build |
| `jj aivs dedup`, two workspaces' `target/` | 1,472 files replaced in 1.95 s, 1,316 MiB reclaimed | this repository, before path remapping |

The rest of a build with a warm base is your own crate and running build scripts. macOS spends
about 0.5 s on the first run of each new executable file.

### Linux (FUSE, ns mode)

| what | result | conditions |
|---|---|---|
| `jj workspace add` | 70–110 ms | Rust project and t3code; includes jj's start-up |
| builds, rebuilds, typechecks | unchanged within noise vs. the earlier phase-1 tool | same |
| `jj st`, nothing changed | 11 ms (full scan: 42–47 ms) | t3code, about 200k files per workspace |
| entering a workspace (`jj workspace run`) | 5.3 ms | jj's CLI start-up |
| `jj aivs overlap` at 1,000 workspaces | about 110 ms | `bench/agents-e2e.sh` |

## Configuration reference

Set keys per repository with `jj config set --repo <key> <value>`. `jj aivs init` writes the
first few itself. "Next add" means the setting is applied at the next `jj workspace add`.

### Setup (written by `jj aivs init`)

| key | default | effect |
|---|---|---|
| `aivs.enabled` | `false` (init sets `true`) | `jj workspace add` makes aivs workspaces; on macOS the maintenance daemon runs. When false, `add` behaves as upstream jj and the next jj command stops the daemon. `forget` and `remove` release the workspaces aivs made either way. |
| `aivs.backend` | Linux, or macOS with FUSE built: `fuse`; macOS: `reflink` | how workspaces are made. Init writes it (`--backend auto` picks one). |
| `aivs.home` | see `aivs.home-layout` (or `$AIVS_HOME`) | the aivs home. Init writes it only with `--home`. |
| `aivs.home-layout` | `sibling` (written by init on macOS) | without `aivs.home`: `sibling` = `<repo-parent>/<repo-name>.aivs`, `jj` = `<repo>/.jj/aivs`. A reflink repository without the key keeps `.jj/aivs` if it exists. FUSE always uses `.jj/aivs`. |
| `aivs.mnt` | FUSE: `<home>/mnt`; reflink: `<home>/workspaces` (or `$AIVS_MNT`) | where workspace `X` lives (`<mnt>/X`) |
| `aivs.default-base` | `main` | base for `jj workspace add` and `jj aivs warm`. Init writes it if `--base` isn't `main`. |
| `revset-aliases.'builtin_log()'` | set by init | the default `jj log` hides agents' untouched working-copy commits |

### Workflow

| key | default | effect |
|---|---|---|
| `aivs.trunk` | `main` | trunk bookmark for `jj land` and `jj aivs overlap` |
| `aivs.auto-update-stale` | on in agent mode, off otherwise | repair a stale working copy automatically, keeping edits |
| `aivs.overlap-warning` | `false` | `jj status` prints a one-line warning when your files overlap with other workspaces (`AIVS_OVERLAP_WARNING=1/0` overrides) |
| `aivs.op-log.max-size` | `512M` | keep the newest operations whose views total this size. `0` turns pruning off. |
| `aivs.op-log.min-ops` | `200` | always keep at least this many operations |
| `aivs.op-log.gc-grace` | `600` (seconds) | pruned operations are deleted only when older than this |

### macOS maintenance daemon and dedup

| key | default | effect |
|---|---|---|
| `aivs.auto.dedup` | `true` | the daemon dedups in the background |
| `aivs.auto.warm` | `true` | the daemon warms trusted bases with Cargo projects (needs `aivs.cargo.reuse`) |
| `aivs.auto.rescan-interval` | `3600` (seconds, minimum 60) | a periodic full rescan, in case events were missed |
| `aivs.dedup.quiet-period` | `30` (seconds) | files changed more recently are left alone |
| `aivs.dedup.min-size` | `4K` | smaller files are skipped (APFS shares whole 4 KiB blocks) |
| `aivs.dedup.grace` | `600` (seconds) | a replaced file stays in quarantine at least this long. It is cut to 60 s when the volume has less than 2 GiB or 5 % free. |

The dedup keys also set the defaults of `jj aivs dedup` and `jj aivs gc`. When any of these keys
changes, the next jj command restarts the daemon with the new values.

### macOS cargo wrapper (next add)

| key | default | effect |
|---|---|---|
| `aivs.cargo.remap-paths` | `true` | path-independent builds. `false` removes `<home>/workspaces/.cargo` and turns off reuse. |
| `aivs.cargo.reuse` | `true` | reuse dependency builds from trusted warm builds. `false` also turns off warming. |
| `aivs.cargo.reuse-from-workspaces` | `false` | also reuse from other workspaces and from every base. Only when every workspace trusts every other one. |

### Linux FUSE

| key | default | effect |
|---|---|---|
| `aivs.stable-name` | `ws` | the stable path `<mnt>/<name>` used by `workspace run/shell` |
| `aivs.dirty-set` | `true` | use the daemon's record of changed files for `jj st`. `false` always scans. |
| `aivs.daemon-args` | none | extra `jj aivs mount` flags for the auto-started daemon, e.g. `["--threads", "8"]` |

### Environment variables

| variable | effect |
|---|---|
| `AIVS_AGENT=1` / `0` | force agent mode on or off |
| `AIVS_OVERLAP_WARNING=1` / `0` | overlap warning in `jj status` |
| `AIVS_HOME`, `AIVS_MNT` | home and workspace directory, when the repo config doesn't set them |
| `AIVS_RUN_MODE=auto\|ns\|pid` | Linux: default `--mode` of `workspace run/shell` |
| `AIVS_RUSTC_WRAPPER` | macOS: another rustc wrapper for aivs' wrapper to run (e.g. `sccache`) |
| `AIVS_RUSTC_DEBUG=1` | macOS: log every reuse and record decision of the wrapper |

## Troubleshooting and FAQ

### How do I see what the daemon is doing?

`jj aivs status` gives one line (see [Reading the status](#reading-the-status)). The log is
`<home>/maint.log`. The warm build's cargo output is `<home>/warm-<base>.log`.

launchd runs the daemon, so it outlives the terminal or agent session whose jj command started it.
It is not a login item: nothing is installed in `~/Library/LaunchAgents`, and the job disappears when
the daemon exits. To see the jobs, one per repository with a running daemon:

```sh
launchctl print user/$(id -u) | grep aivs-maint
```

The daemon doesn't get your shell's whole environment, only what builds need: `HOME`, `PATH`, `TMPDIR`,
locale, proxies, and the settings of cargo, rustc, rustup and the C toolchain. Tokens and other
credentials are left out. It keeps the values of the command that started it; after changing one, stop
the daemon and run any jj command.

If launchd can't start it, the jj command starts it directly and `maint.log` says
`launchd did not start the maintenance daemon`. It works the same, but a tool that kills everything its
session started can then kill it too. The next jj command starts it again.

### How do I stop the daemon?

* **For a moment:** `kill <pid>` (the pid is in `jj aivs status`). It stops within about a second.
  The next jj command in the repository starts it again. (`launchctl bootout <job>` does the same; the
  job's name is `launchd` in `<home>/maint.json`.)
* **For good, in one repository:** set `aivs.enabled = false` (see the next question), or keep
  aivs on and switch off just the daemon's two jobs:

  ```sh
  jj config set --repo aivs.auto.dedup false
  jj config set --repo aivs.auto.warm false
  jj st          # any jj command except `jj config` applies it
  ```

  `jj aivs status` then says `daemon: off (aivs.auto.dedup = false, aivs.auto.warm = false)`. Set
  either key back to `true` to turn it on again. To keep only dedup, set just
  `aivs.auto.warm = false`.

`jj aivs umount` doesn't apply on macOS. It is for the Linux FUSE daemon, and on a reflink
repository it says so and points to the settings above. Deleting the repository, or its
`<repo>.aivs` home, also stops the daemon. It writes nothing into a repository or home that is
being deleted, so a plain `rm -rf` works the first time.

### How do I turn aivs off for a repository, but keep it?

`jj config set --repo aivs.enabled false`. New `jj workspace add` calls then make ordinary jj
workspaces. Existing aivs workspaces keep working, and `jj workspace forget` or `remove` still
deletes their directories (aivs recognises them by its own records, not by the setting). On macOS
the next jj command in the repository stops the maintenance daemon, and no command starts it
while the setting is false. `jj aivs status` then says `daemon: off (aivs.enabled = false)`.
Set it back to `true` and the next command starts the daemon again.

### How do I remove aivs from a repository?

1. `jj workspace list --aivs`, then `jj workspace forget <ws>…` for every aivs workspace. This
   also removes their git worktrees. It works whether `aivs.enabled` is true or false.
2. `jj aivs dedup --recover` (macOS): check that the quarantine has no conflicts you want to keep.
3. Delete the home: `rm -rf ~/src/proj.aivs` (macOS), or `rm -rf <repo>/.jj/aivs` after
   `jj aivs umount` (Linux). The macOS daemon notices and exits without writing anything more.
4. Remove the settings: `jj config unset --repo aivs.enabled`, and the same for `aivs.backend`,
   `aivs.home-layout`, any other `aivs.*` keys you set, and `"revset-aliases.'builtin_log()'"`.
   `jj config list --repo` shows what is left.

Your checkout and its history are not affected. To uninstall aivs itself, delete
`~/.local/bin/aivs` and the `jj` symlink, and install upstream jj. Upstream jj opens the
repository and plain workspaces normally. It refuses only aivs workspaces ("Unsupported working
copy backend type 'aivs'").

### How much disk space does it really use?

Use `df`, not `du`. Clones share blocks invisibly to `du`, which counts every workspace in full.
In the measurement above, `du` said 9.1 GB for 5 workspaces that cost 13.2 MB. Compare the volume's
free space before and after:

```sh
df -h ~/src        # before
jj workspace add agent --count 5
df -h ~/src        # after
```

For that reason `jj aivs du` is not available on macOS. Remember that quarantined files still
use space until their grace period ends. `jj aivs status` shows how much.

### The disk is nearly full. What happens?

When the volume has less than 2 GiB or 5 % free, the grace period drops from 10 minutes to 60 s, so
replaced files are freed sooner. All other checks still apply. Replacements that would need space
are skipped (`no_space`). To free space now: forget workspaces you don't need (the trash empties in
the background), or remove unused bases with `jj aivs base rm`.

### What does "first full pass" mean?

Each time the daemon starts (after `init`, a crash, a reboot or a settings change) it scans
everything it watches once: the checkout, the bases, the warm builds and all workspaces. Only after
that does it react to single changed files. During the pass the status shows its progress, for
example `first full pass running for 40 s: scanning, 120000 files scanned, …` (the phase is `scanning`, then `deduplicating`). In the 260k-file
monorepo above the first pass took 476 s. Later passes are much cheaper, because file hashes are
cached in `<home>/dedup-index.json`: a re-run over this repository's builds took 0.29 s.

### A new workspace's build recompiles everything

* Check for a `RUSTC_WRAPPER` in the environment, or a `build.rustc-wrapper` in the repository's
  `.cargo/config.toml`. `jj workspace add` warns about both.
* `RUSTFLAGS` set differently than when the base was built changes every unit's fingerprint.
* The warm build may still be running, or it may have failed. `jj aivs status` shows `warming` or
  `failed`, and `<home>/warm-<base>.log` has cargo's output.
* Dependencies changed in the workspace are not in the warm build. They compile once per workspace
  that makes the change (unless `aivs.cargo.reuse-from-workspaces` is on).

### `jj land` refused with `land_includes_working_copy`

The workspace's commits include another workspace's `@`, usually your checkout's. That happens
after `jj workspace add -r @`, `--from`, or with workspaces made by an older aivs. The error suggests
a command that rebases only the workspace's own commits onto trunk. `--allow-working-copies` lands
anyway.

### `jj aivs init` fails because of the volume

The home must be on the same APFS volume as the checkout. Pass `--home <dir>` with a directory on
that volume.

## Limitations

* **No stable path on macOS.** Each workspace has its own absolute path. Cargo builds are made
  path-independent, but other caches keyed on absolute paths stay per workspace: rustc's
  incremental cache (the first edit in a new workspace recompiles each edited crate in full),
  `tsbuildinfo`, node tooling.
* **Workspace creation on macOS costs time per file.** It took about 50 µs per entry in a real
  monorepo, and about 15 µs per file in a flat synthetic tree. APFS runs clones one at a time per
  volume, so parallel clones don't help.
* **`jj st` on macOS scans the whole tree**, as upstream jj does. For big repositories set
  `fsmonitor.backend = "watchman"`.
* **Overlap on macOS** sees committed and snapshotted changes, not edits no jj command has seen.
* **One volume.** The checkout, its bases and its workspaces must be on one APFS volume.
* **Dedup is macOS-only.** On Linux the FUSE store shares content by itself. Reflink file systems
  on Linux have no dedup in aivs (`duperemove` can do it).
* **The Linux reflink backend is untested.** `--backend reflink` works on btrfs, XFS (reflink=1) and
  bcachefs, without the maintenance daemon. The cargo wrapper would apply there too, but this
  combination has not been run.
* **macFUSE is untested.** `cargo build --release --features macfuse` builds a macOS binary with the
  FUSE backend. It needs macFUSE's kernel extension, which the user must allow (Reduced Security on
  Apple Silicon). The path compiles but has not been run. See
  [jj-dist.md §12](jj-dist.md#macfuse-optional-untested).
* **`jj undo` of a `workspace forget`** restores the jj entry but not the deleted files. Create the
  workspace again.
* **`jj workspace rename`** renames the jj workspace only. The directory keeps its old name.
* `--sparse-patterns` is refused for aivs workspaces (use `--plain`).
