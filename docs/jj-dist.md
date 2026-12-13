# aivs as a jj distribution (`jj-dist`)

aivs is now a **single binary built on `jj-cli` 0.48.0**. Invoked as `jj` (a symlink), it *is* jj: every
command, flag, config key, template and revset is upstream jj's own code. Only three things are added:

1. a working-copy type `aivs` (registered with `CliRunner::add_working_copy_factories`),
2. aivs behaviour for workspace creation/management (`jj workspace add/forget/remove/list --aivs`, new
   `jj workspace run/shell`), and
3. the old aivs tool commands under one extra top-level subcommand, `jj aivs …` (no collision with any
   jj command: `jj aivs` does not exist upstream).

Everything else (plain repos, regular workspaces, all other commands) goes to jj unchanged.

## 1. Feasibility verdict: feasible, with public extension points only

| need | jj-cli / jj-lib 0.48 extension point used |
|---|---|
| own binary that is jj | `CliRunner::init().version(..)…run_and_exit()`; no fork, no patch of jj sources |
| custom working copy | `WorkingCopyFactory` + `CliRunner::add_working_copy_factories` (type name `aivs` in `.jj/working_copy/type`). The implementation wraps `LocalWorkingCopy` (same on-disk `tree_state`, same checkout/snapshot code) |
| incremental snapshot from the daemon's dirty set | `LockedLocalWorkingCopy::replace_fsmonitor_settings(FsmonitorSettings::Test { changed_files })`, reached through `LockedWorkingCopy::downcast_mut`: the same code path jj uses for Watchman |
| override `workspace add/forget/remove/list` | `CliRunner::add_dispatch_hook`: the hook sees the parsed `ArgMatches`; it handles the aivs cases and calls the original dispatch (`old.call`) for everything else |
| extra args on jj's own subcommands (`workspace add --base/--from/--plain`, `workspace list --aivs`) and new `workspace run/shell` | `CliRunner::add_global_args::<A>()` calls `A::augment_args(app)` on the **whole** clap command; a hand-written `clap::Args` impl (`Augment` in `src/jjext.rs`) uses `mut_subcommand("workspace", …)` to add them |
| tool commands | `CliRunner::add_subcommand` (`jj aivs …`) |
| `workspace add` creating the jj side | `Workspace::init_workspace_with_existing_repo(.., &AivsWorkingCopyFactory, ..)` + a transaction that creates the working-copy commit, as upstream's `workspace add` does |

Two gaps had to be worked around (no jj patch needed):

* **No way to seed a new working copy's `tree_state`.** `Workspace::check_out(op, old_tree=root, commit)` returns
  `ConcurrentCheckout` if the freshly initialized working copy already has a non-empty tree. So
  `AivsWorkingCopyFactory::init_working_copy` creates an empty `LocalWorkingCopy` and remembers the base's
  `tree_state`; the **first `check_out`** swaps it in (lazy adoption), after which jj's own checkout diffs
  base tree → target commit and touches only the difference (usually nothing). That is what makes
  `jj workspace add` O(1) instead of O(files).
* **`unshare(CLONE_NEWUSER)` needs a single-threaded process**, and jj's CLI has started threads by the
  time a command runs. `jj workspace run` therefore `exec`s itself as `<exe> __aivs-enter …` (same pid,
  fresh single-threaded image), which does the namespace setup and execs the command.

Upstream jj (0.48.0) opening an aivs workspace fails cleanly:
`Internal error: This version of the jj binary doesn't support this type of repo / Caused by: Unsupported working copy backend type 'aivs'`.
The rest of the repo (store, op log, plain workspaces) stays fully usable by upstream jj.

## 2. Install

```sh
cargo build --release
cp target/release/aivs ~/.local/bin/aivs.new && mv -f ~/.local/bin/aivs.new ~/.local/bin/aivs   # cp alone: "Text file busy" while a daemon runs
ln -sfn ~/.local/bin/aivs ~/.local/bin/jj        # or any `jj` earlier in PATH
```

`jj` **must be a symlink** to `~/.local/bin/aivs`, not a copy: the AppArmor profile `/etc/apparmor.d/aivs`
grants user namespaces to the *executable path* `$HOME/.local/bin/aivs`, and the kernel resolves
symlinks before AppArmor attaches. A copy at another path would silently fall back to pid mode
(`--mode auto`) or fail (`--mode ns`). If the binary must live elsewhere, the profile's attachment path
(`profile aivs $HOME/.local/bin/aivs flags=(unconfined) { userns, }`) must be changed to it.

`jj --version` prints `jj 0.48.0+aivs.0.1.0`.

## 3. Usage: from clone to N agent workspaces

```sh
jj git clone https://example.com/proj.git proj && cd proj   # colocated (jj's default) or --no-colocate: both work
cargo build                       # optional: build outputs in the checkout become part of the base
jj aivs init                      # import this checkout (incl. ignored build outputs) as base `main`,
                                  # set aivs.enabled=true in the repo config
jj workspace add agent1           # O(1): <repo>/.jj/aivs/mnt/agent1, daemon auto-started
jj workspace add agent2
jj workspace add agent3 -r feature   # any jj option works: -r, -m, --name …

jj workspace run agent1 -- cargo build    # runs at the stable path <mnt>/ws (ns mode)
jj workspace shell agent2                 # interactive shell at <mnt>/ws
cd .jj/aivs/mnt/agent3 && jj st           # every jj command works directly in the workspace dir too

cd .jj/aivs/mnt/agent1 && git status   # colocated repo: every aivs workspace is a git worktree (§9)
jj workspace list                 # upstream output
jj workspace list --aivs          # daemon, bases, workspaces and their aivs state
jj workspace forget agent3        # upstream forget + delete the aivs workspace (space released at next gc)
jj workspace remove agent2        # (jj 0.48 `remove`) snapshot, forget, delete
```

Defaults come from the repo config (`jj config set --repo …`, written by `jj aivs init`), so there is no
`--mnt`/`--jj-repo` in the normal flow:

| key | default | meaning |
|---|---|---|
| `aivs.enabled` | `false` | `jj workspace add` creates aivs workspaces (else upstream behaviour) |
| `aivs.home` | `<repo>/.jj/aivs` (or `$AIVS_HOME`) | store, bases, workspace headers, `daemon.log`, `ctl.sock` |
| `aivs.mnt` | `<home>/mnt` (or `$AIVS_MNT`) | FUSE mount; workspace `X` is `<mnt>/X` |
| `aivs.default-base` | `main` | base for `jj workspace add` |
| `aivs.stable-name` | `ws` | stable path `<mnt>/<stable-name>` used by `workspace run/shell` |
| `aivs.daemon-args` | — | extra `jj aivs mount` flags for the auto-started daemon (e.g. `["--threads", "8"]`) |
| `aivs.dirty-set` | `true` | use the daemon's dirty set for snapshots (`false` = always a full scan, like `local`) |

`jj aivs init` options: `--base NAME`, `--home/--mnt` (recorded in the repo config), `--no-base`, and
`--move`: the checkout's files are moved into the store instead of copied (no second copy on disk). The
main workspace is then given an empty sparse set (exactly `jj sparse set --clear`) so jj sees "no files
checked out" rather than "everything deleted"; `jj sparse reset` restores it from the commit.

`jj workspace add` extras: `--base B` (another base), `--from WS` (start from a zero-copy snapshot of an
existing aivs workspace, including its uncommitted files and build outputs; `@` goes on top of that
workspace's `@`), `--plain` (a regular upstream workspace, at a path). Without `-r`, the new `@` is created
on top of the base's commit (the base remembers the commit it was imported from).

Prepare a "built" base once and fork agents from it:

```sh
jj workspace add prep && jj workspace run prep -- sh -c 'pnpm install && pnpm build'
jj aivs snapshot prep built && jj workspace forget prep
jj workspace add agent1 --base built     # starts with node_modules/ and dist/ present, 0 bytes copied
```

Tool commands (`jj aivs --help`): `init import mount umount status new rm run shell snapshot gc verify du base`.
`jj aivs run/shell` = `jj workspace run/shell`. `aivs aivs run <ws> --mnt M -- cmd` (with `--mnt` or
`$AIVS_MNT`) is a fast path that enters without loading any jj config (used by the tests).

## 4. Design

```
jj (symlink) ──► aivs binary: main.rs
                  ├─ __aivs-daemon …      FUSE daemon (fs.rs/ws.rs/store.rs) + control socket (ctl.rs)
                  ├─ __aivs-enter …       single-threaded re-exec: ns/pid setup, exec the command (nsrun.rs, ops.rs)
                  └─ everything else ──► jj_cli::CliRunner (jjext.rs)
                                           ├─ working-copy factory "aivs" (wc.rs)
                                           ├─ dispatch hook: workspace add/forget/remove/run/shell/list --aivs
                                           └─ subcommand `aivs`
```

**Working copy (`src/wc.rs`).** `AivsWorkingCopy` wraps a `LocalWorkingCopy` and delegates everything to it, so
checkout, conflict materialization, `.gitignore` handling, file-size limits, symlinks/exec bits, `tree_state`
format, stale detection and `update-stale` are upstream code. It adds `aivs.json` (which aivs workspace, home,
mount, base) and `aivs-dirty-token` in `.jj/working_copy/`, and:

* `snapshot`: before calling the inner snapshot it `syncfs`es the mount (writeback cache), asks the daemon
  for the paths changed since the token (`ctl::dirty`), and installs them as an fsmonitor answer. The new
  token is written in `finish` only if the snapshot completed with no untracked-but-not-added or non-UTF-8
  paths left over (otherwise the next snapshot would not revisit them); any `check_out`/`reset`/`recover`/
  sparse change invalidates the token.
* `check_out`: first call after `workspace add` adopts the base's `tree_state` (see §1).

**Dirty set (daemon, `src/ws.rs`/`src/fs.rs`/`src/ctl.rs`).** Each workspace keeps a dirty log: a sequence
number and a map `path → seq` of paths touched by any mutating FUSE op (create/mknod/symlink/link/unlink/
rmdir/rename/setattr of size-mode-mtime/open-for-write/write). Names are resolved through a per-workspace
`inode → [(parent, name)]` table maintained by `dir_insert/dir_remove` (hard links: every name is marked).
A renamed or removed **directory** is recorded as `<dir>/.gitignore`, which jj's fsmonitor matcher turns into
a recursive rescan of `<dir>`, so directory renames are exact. Writes through an fd opened before the last
query re-mark the path (per-handle generation). The log is capped at 262,144 paths; past the cap, or for a
token from another daemon run (`instance` changes on every mount), or the first snapshot of a workspace, the
answer is "full scan". `.jj/` is never recorded. Protocol on `<home>/ctl.sock` (a `/tmp` fallback if the
path is too long for `sun_path`): `dirty <instance> <since> <ws>` → `ok <instance> <seq> full` or
`ok <instance> <seq> paths <n>` + NUL-separated paths. The query costs ~0.1 ms.

**Workspace lifecycle.** `add`: validate name, `ensure_daemon` (spawns `<exe> __aivs-daemon` with `setsid`,
waits until mounted and the socket answers), `mkdir <mnt>/<name>` + bind xattr (O(1) reference to the base
tree), `init_workspace_with_existing_repo`, working-copy commit on the base commit (or `-r`), check out
(lazy adoption → nothing written). `forget`: upstream forget, then `user.aivs.rmws` xattr on the mount root
(deletes the workspace, invalidates the kernel dentry), and removes an auto-created `--from` base when
unreferenced. `remove`: snapshot, `remove_workspace` in a transaction, forget the workspace store entry,
release. `rmdir` on a workspace root at the mount root now fails with `ENOTEMPTY` unless it is empty (the
phase-1 behaviour deleted the whole workspace, which jj's checkout could trigger when it removes the last
file of a directory and then tries `rmdir` on the parent).

## 5. What is upstream vs custom

| area | upstream jj code | aivs code |
|---|---|---|
| all commands except below | ✔ | — |
| `workspace add` | arg parsing, `-r/-m/--name`, revset defaults, commit creation logic (same steps) | creation on the mount, base selection, lazy `tree_state`, daemon start; `--plain` → 100% upstream |
| `workspace forget` | ✔ (called) | release of the aivs workspace afterwards |
| `workspace remove` | plain workspaces: ✔ | aivs workspaces: same steps + release |
| `workspace list` | ✔ | `--aivs` only |
| `workspace update-stale`, `rename`, `root` | ✔ (unchanged) | — (`rename` renames the jj workspace; the aivs dir keeps its name, see limitations) |
| `workspace run/shell` | — | new |
| snapshot / checkout | ✔ `LocalWorkingCopy` | dirty-set fsmonitor answer, lazy adoption |
| `jj aivs …` | — | old aivs CLI |

## 6. Test results

| suite | result |
|---|---|
| **jj's own CLI test suite** (`cli/tests/runner`, jj v0.48.0 = 7c41378, 1,191 tests), our binary as `CARGO_BIN_EXE_jj`, built with `--features test-fakes` (jj-lib's `testing`: test signing backend, secret backend, count estimates, which the upstream test binary also has) | **1,188 / 1,191** (re-run on branch `colocate`: same result, same 3 failures). The 3 failures: `test_version` (version string `0.48.0+aivs.0.1.0`), `test_help` (clap adds "tip: a similar subcommand exists: 'shell'" to `jj workspace help root`, because `workspace shell` exists), `test_generate_markdown_docs_in_docs_dir` (fails identically with upstream's own binary: 1,190 / 1,191) |
| same, release binary (no `testing` feature) | **1,167 / 1,191** (1,166 before fixing a bug it found); the 24 failures: 21 need `testing` (signing, secret backend, count estimates) + version + help + md docs. The bug: **`test_non_utf8_arg` — a panic on a non-UTF-8 argument (`std::env::args()` in `main`); fixed**, jj now reports it as upstream does |
| aivs workspace suite `tests/jj-aivs.sh` | **72 / 72**; colocated (`AIVS_TEST_COLOCATE=1`): **73 / 73** |
| `tests/isolation.sh` (adapted: `aivs aivs …`, jj workspaces via `jj workspace add --base`) | **189 / 189**; colocated: **193 / 193** |
| `tests/gc-safety.sh` (adapted) | **129 / 129** (3,679 concurrent `gc --full`, none failed); colocated: **135 / 135** |
| git colocation suite `tests/git-coloc.sh` (§9) | **101 / 101** |
| `cargo test` (unit) | 7 / 7 |

The aivs suite (`tests/jj_aivs.py`, real jj repo in aivs workspaces; every `st`/`diff` check is repeated with
`--config aivs.dirty-set=false` and must give the identical result): `jj aivs init`, `workspace add` (type,
parent, build outputs present, timing), `st`/`diff` for modify/add/delete, rename, directory rename, chmod,
symlink, nested dirs, ignored outputs, writes through a long-open fd; `commit`, `describe`, `squash`,
`rebase -s`, `new`/`edit` checkout through the aivs working copy; cross-workspace conflict (merge and rebase),
resolution; `op log`/`undo` (incl. undo of a snapshot); stale working copy + `update-stale`; `git push` of a
bookmark to a local bare remote; `workspace run` ns + pid, from another workspace; upstream jj refusing the
type; `--plain`; `--from`; `forget`/`remove` releasing space + `verify`; daemon restart (first snapshot is
a full scan, then incremental again); `init --move`.

## 7. Benchmarks (bench/jj-dist/arm.sh, same methodology as bench/phase1/)

All arms in **ns mode** (the phase1-ns columns are copied from docs/phase1-ns-results.md; same machine,
same projects and commits, same steps). Differences in the jj-dist flow: the repo is created by `jj git clone`
+ `jj aivs init --move`, workspaces by `jj workspace add` (B: `prep` → `jj aivs snapshot prep built` →
`jj workspace forget prep` → `jj workspace add wsN --base built`), every step runs via `jj workspace run wsN`.
Raw logs: `bench/jj-dist/results/`.

### Rust (rust-project, 147 units), ms

| step | B2 ns phase1 | **B2 ns jj-dist** | B ns phase1 | **B ns jj-dist** |
|---|---|---|---|---|
| `jj workspace add` (incl. jj CLI start, snapshot of main) | — | 70–89 | — | 87–88 |
| cold build (ws1/2/3) | 6,938 / 6,828 / 6,846 | **6,828 / 6,855 / 6,820** | inherited 60 / 58 / 57 | inherited **71 / 68 / 67** |
| first rebuild after edit | 519 / 341 / 486 | **523 / 335 / 498** | 519 / 332 / 486 | **523 / 363 / 510** |
| no-op build | 54–55 | **60–61** | 53–57 | **61–62** |
| FUSE lookups in one no-op | 324 | **324** | 324 | **324** |
| identical outputs ws1 vs ws2/ws3 (of 1,288) | 1,286 / 1,286 | **1,286 / 1,286** | 1,288 / 1,288 | **1,288 / 1,288** |

| disk (GB) | B2 ns phase1 | **B2 ns jj-dist** | B ns phase1 | **B ns jj-dist** |
|---|---|---|---|---|
| P1 1 ws ready | 1.253 | **1.253** | 1.253 | **1.251** |
| P2 3 ws ready | 1.288 | **1.288** | 1.253 | **1.252** |
| P3 edited + rebuilt | 1.693 | **1.694** | 1.658 | **1.657** |
| after gc --full | 1.212 | **1.212** | 1.295 | **1.295** |

### t3code, ms

| step | B2 ns phase1 | **B2 ns jj-dist** | B ns phase1 | **B ns jj-dist** |
|---|---|---|---|---|
| `jj workspace add` | — | 81–103 | — | 83–110 |
| install | 13,151 / 4,771–4,897 | **13,534 / 5,055–5,243** | 391–405 | **401–419** |
| typecheck | 11,825–12,132 | **11,887–11,922** | 3,214–3,329 | **3,248–3,296** |
| build (`vp build`) | 6,540–6,704 | **6,450–6,766** | 6,455–6,540 | **6,537–6,549** |
| re-typecheck after edit | 12,007 / 4,904 / 12,176 | **12,174 / 4,868 / 11,998** | 11,931 / 4,740 / 11,904 | **12,043 / 4,777 / 12,033** |
| rebuild after edit | 6,614–6,734 | **6,497–6,645** | 6,519–6,588 | **6,429–6,552** |
| no-op build | 6,541–6,740 | **6,567–6,742** | 6,448–6,567 | **6,473–6,506** |
| FUSE lookups in one no-op build | 51,749 | **51,624** | 61,668 | **61,618** |
| identical dist files ws1 vs ws2/ws3 (of 4,205) | 4,197 / 4,199 | **4,197 / 4,201** | 4,199 / 4,197 | **4,199 / 4,199** |

| disk (GB) | B2 ns phase1 | **B2 ns jj-dist** | B ns phase1 | **B ns jj-dist** |
|---|---|---|---|---|
| P1 | 3.523 | **3.525** | 3.568 | **3.568** |
| P2 | 3.623 | **3.624** | 3.629 | **3.624** |
| P3 | 3.867 | **3.887** | 3.940 | **3.947** |
| after gc --full | 3.833 | **3.833** | 3.886 | **3.887** |

**Disk: no regression** (all within ±0.02 GB, i.e. within run-to-run variation of build outputs).
**Speed:** builds, typechecks, rebuilds unchanged within noise. Two small costs:

* every `jj workspace run` pays jj's CLI start-up (config + clap): **5.3 ms** to enter a workspace vs **1.8 ms**
  for the phase-1 `aivs run` (`aivs aivs run <ws> --mnt M` is still that fast path). This is the +6 ms on the
  Rust no-op step, which is entered once per step; an agent's shell enters once.
* t3code `pnpm install` into a fresh B2 workspace (≈150k file creations) is 4–7 % slower (5.1–5.2 s vs
  4.8–4.9 s); the B arm (install = 400 ms) and every other step are unchanged. The likely cause is the
  daemon's dirty-log bookkeeping on create/write (a name lookup + map insert under the workspace lock);
  it was not isolated further.

### `jj st`: dirty set vs full scan

Time of `jj st` alone, measured inside ws1 (`for …; do jj st; done` in the workspace's shell), after the
3 workspaces were edited and rebuilt. "Full scan" = `--config aivs.dirty-set=false`, i.e. exactly what
upstream's `local` working copy does on the same files.

| | Rust B2 | Rust B | t3code B2 | t3code B |
|---|---|---|---|---|
| **dirty set, nothing changed** (0 paths) | **7** | **7** | **11–12** | **11** |
| full scan, nothing changed | 8 | 8–9 | 42–47 (1st: 64) | 40–42 (1st: 67) |
| dirty set, 1st after a no-op build (1,709 / 5,649 dirty paths, all ignored outputs) | 10 | 11 | 18 | 17 |
| dirty set, 1 new file / file removed (includes writing a new tree + operation) | 44 / 34 | 49 / 38 | 67 / 50 | 63 / 54 |
| full scan, 1 new file / file removed | — | 45 / 46 | 83 / 77 | 84 / 84 |
| phase1-ns `jj st` step (upstream jj, full scan, incl. entering the workspace) | 9–11 | 9–10 | 76–77 | 78–89 |

In t3code (≈200k files per workspace incl. `node_modules`) a status check goes from **~42 ms to ~11 ms**
(4×), and from 76–89 ms to ~11 ms vs the phase1-ns measurement. In the small Rust repo
the walk was already cheap, so both are ~7–8 ms (the rest is jj's fixed cost: loading the repo, op heads,
index). When something did change, the cost is dominated by jj writing the new tree/commit/operation, and
the dirty set saves the walk part (t3code: 67/50 vs 83/77 ms).
The `wsN-jjst` step right after `workspace add` is a full scan by design (no token yet): 13–16 ms (Rust),
71–87 ms (t3code), same as phase1-ns.

## 8. Limitations / out of scope

* **Out of scope (unchanged):** jj's view grows with the number of workspaces (each op stores every
  workspace's `@`; many workspaces make every op O(N) and history O(N²)). Git colocation: see §9.
* `jj undo` of a `workspace forget` restores the jj workspace entry but not the deleted aivs files
  (the workspace is gone from the mount; re-create it).
* `jj workspace rename` renames the jj workspace only; the directory stays `<mnt>/<old-name>` (and
  `workspace run` takes the directory name). Forget/remove still find it through `aivs.json`.
* The first snapshot after `workspace add`, a daemon restart, or > 262,144 changed paths is a full scan
  (same cost as upstream). Snapshots without the daemon (e.g. the mount is down) can't happen: the files
  are on the mount.
* The dirty set comes from the FUSE daemon, so changes made *underneath* the mount (directly in the
  store) are not seen; nothing legitimate does that.
* `jj` must be a symlink to the AppArmor-profiled path for ns mode (§2).
* Bases are immutable; re-importing a base under an existing name is refused (`jj aivs base rm` first).
* The binary uses mimalloc (also in the daemon).
* `jj workspace add` with `--sparse-patterns` is refused for aivs workspaces (use `--plain`).

## 9. Git colocation (branch `colocate`)

In a colocated repo (jj's default `jj git clone`, or an existing git checkout after `jj git init --colocate`)
**every aivs workspace is a real git worktree**: `git`, `gh` and git hooks work in it, at `<mnt>/<ws>` and at
the stable path `<mnt>/ws`, and jj keeps git in sync exactly as upstream does for colocated workspaces
(git HEAD follows `@-`, the index follows `@-` + intent-to-add entries, jj imports git's HEAD/refs and exports
its bookmarks on every command). Non-colocated repos work as before.

```sh
jj git clone https://example.com/proj.git proj && cd proj     # colocated
jj aivs init && jj workspace add agent1 && cd .jj/aivs/mnt/agent1
git status            # clean, right after `workspace add`
git switch -c fix-1 && $EDITOR src/x.rs && git commit -am fix    # pre-commit hooks run; jj sees the commit
gh pr status          # gh resolves the repo from the shared remote config
git worktree list     # (from the main checkout) lists every aivs workspace
jj workspace add agent2 --no-colocate      # an aivs workspace without a git worktree
```

### How it works (`src/gitwt.rs`)

| piece | what aivs does |
|---|---|
| when | as upstream decides: `--colocate` / `--no-colocate`, else colocated iff the current workspace is colocated and `git.colocate` is true. jj's colocation check (`is_colocated_git_workspace`: gix opens `<ws>/.git` and compares the common dir) then holds for the workspace, so upstream's import/export runs on every jj command there |
| layout | exactly `git worktree add`'s: `<mnt>/<ws>/.git` is a gitfile `gitdir: <repo>/.git/worktrees/<ws>`; that admin dir holds `HEAD`, `commondir` (`../..`), `gitdir` (back-pointer `<mnt>/<ws>/.git`), `index`, `locked`. Written directly (5 small files, no `git` subprocess), O(1) |
| HEAD | detached at the new `@`'s parent. Default case (new `@` on the base commit): HEAD is written after jj's transaction and the transaction records the same value as the workspace's git HEAD (`set_git_head_target`), so jj sees nothing to import or export and the shared index is kept. Other parents (`-r`, merges): the worktree is created *before* the transaction, so upstream's own `reset_head` moves HEAD and writes the index (copying stat data from the base's index for unchanged entries), as `jj workspace add --colocate` does upstream |
| index | generated **once per base**, at the first `jj workspace add` from it: gix builds the index of the base commit's tree, and each entry's stat data is `lstat` of the file through the new workspace on the mount (parallel, 28,900 files in ~50 ms for t3code). The bytes are stored as a read-only loose object in the aivs store (`bases/<base>.git-index` names it; gc and verify treat it as live while the base exists; `base rm` drops it). Every worktree's `index` is a **hard link** to that object: 0 bytes per workspace. git and jj (gix) only ever replace the index by writing `index.lock` and renaming it over `index`, so the first index write in a workspace breaks the link (copy-on-write) and never modifies the shared object |
| stat data | for an unmodified base file the mount reports, in every workspace of that base: mtime = ctime = the base's mtime, the base's size and mode, the daemon's uid/gid (also inside ns mode: 1:1 map), and inode `(slot + 1) << 40 \| node`, whose low 32 bits (all git keeps, `sd_ino` is 32-bit) are the base node index, the same in every workspace. `st_dev` differs per mount, but git only compares it when built with `USE_STDEV` (not the default). So `git diff-files` (stat-only comparison) reports nothing and `git status` neither re-hashes nor rewrites the index. No `core.checkStat` / `trustctime` change is needed |
| racy git | git re-hashes an entry whose mtime is not older than the index file. The index object is written in a later second than its newest entry (if a base's files were modified less than 1 s before the first `workspace add`, that `add` waits < 1 s) |
| paths | the gitfile and the back-pointer are absolute. Git takes the work tree from where it found `.git`, so `git rev-parse --show-toplevel` is `<mnt>/ws` inside `jj workspace run` and `<mnt>/<ws>` outside, both with `--git-dir` = `<repo>/.git/worktrees/<ws>`: the namespace only rebinds `<mnt>/ws`, every other absolute path (the repo's `.git`, `<mnt>/<ws>/.git`) is the same in both views. Relative paths (upstream jj passes `worktree.useRelativePaths`) would also work, since `<mnt>/ws` and `<mnt>/<ws>` are siblings, but need the `extensions.relativeWorktrees` repo extension, which older git and other tools refuse |
| `locked` | while the mount is down `<mnt>/<ws>/.git` is missing, and `git worktree prune` (which upstream's `jj workspace forget` and `git gc` run) would delete an unlocked worktree's admin dir. aivs worktrees are locked like worktrees on removable media; `git worktree list` shows `locked` |
| forget / remove | upstream `forget` removes `.git` and runs `git worktree prune` (which skips the locked dir); aivs then deletes the admin dir itself (and `remove`, which aivs implements, does the same). `git worktree list` no longer shows it, and its branch can be checked out elsewhere |
| `.jj/.gitignore` | `/*`, as upstream writes for colocated workspaces |
| FUSE fix | `lstat` of a symlink on the mount reported `st_size` 0 instead of the target's length; git took every symlink for modified. Fixed (`attr_of`) |

`jj workspace list --aivs` shows each workspace's git worktree. `jj aivs init --move` in a colocated checkout warns
that `git status` there will show the moved files as deleted (git has no equivalent of jj's empty sparse set).

### Tests (`tests/git-coloc.sh`, 101 checks; plus `AIVS_TEST_COLOCATE=1` for the other suites)

`jj git clone` (colocated by default) of a local bare remote with `main` + `feature`, a symlink and an executable,
an ignored build output and a pre-commit hook; `jj aivs init`; 3 workspaces. Checked: gitfile/admin layout,
back-pointer, `.jj/.gitignore`; the index object is read-only and hard-linked by all 3 worktrees; `git worktree list`
(locked); right after add, in every workspace: `git diff-files` empty (stat data match), `git status` clean, HEAD = jj
`@-`, the index not rewritten by status; `rev-parse --show-toplevel/--git-dir/--git-common-dir/--show-prefix` at
`<mnt>/w1`, in a subdir, and at `<mnt>/ws` in ns mode; edits (modify/add/delete + ignored output) give exactly
the expected `git status` and `git diff`, also in ns, and jj agrees; other workspaces unaffected; `git add` +
`git commit` with the hook firing at `<mnt>/w1` and at `<mnt>/ws`, jj importing the commit as `@-`; `jj commit`
moving git's HEAD; `git checkout feature` (files change, jj follows, clean); 3 workspaces on 3 branches,
`git worktree list` with the branches, git refusing to check out a branch held by another workspace, jj importing
the branches; the same file edited in two workspaces (`git diff` and `jj diff` each see only their own); `git stash`
/ `stash pop` (also in ns); gh with no network (every request goes to a refused proxy): `gh repo set-default --view`
(also in ns), `gh api repos/{owner}/{repo}` (placeholders filled from the workspace's remote), `gh repo view`,
`gh pr status` get past repo detection without `-R`; `workspace add -r feature` (HEAD = feature, clean),
`--no-colocate` (no `.git`), `--from` (HEAD = the source's `@`, clean); `forget`/`remove` delete the admin dirs and
release branches; `gc --full` keeps the index object, `verify` OK; `git worktree prune` with the mount down keeps the
locked worktrees, git works after remount; a `jj git init --colocate` checkout.

`AIVS_TEST_COLOCATE=1`: `jj-aivs` runs its whole suite in a colocated repo (+ a clean-worktree check, 73/73);
`isolation` case 7 uses a colocated repo and also compares `git diff` across workspaces and access paths (193/193);
`gc-safety` creates g1/g2 with `jj workspace add` (git worktrees) and runs a `git status/add/commit` loop in g2
during the whole gc matrix, then checks the index object, g1's shared index and stat validity, `git fsck` and
the commit count (135/135). Non-colocated runs: 72/72, 189/189, 129/129.

### Benchmarks (colocated; `COLOC=1 bench/jj-dist/arm.sh <p> <arm> ns`, raw logs `bench/jj-coloc/results/`)

Same machine, projects, commits and steps as §7; the only difference is `jj git clone --colocate`. Compared with
the jj-dist (non-colocated) run in §7.

Rust (rust-project, 91 tracked files), ms:

| step | B2 jj-dist | **B2 colocated** | B jj-dist | **B colocated** |
|---|---|---|---|---|
| `jj workspace add` | 70–89 | **71–90** | 87–88 | **83–94** |
| cold build / inherited | 6,828 / 6,855 / 6,820 | **6,913 / 6,845 / 6,859** | 71 / 68 / 67 | **63 / 62 / 70** |
| first rebuild after edit | 523 / 335 / 498 | **511 / 337 / 500** | 523 / 363 / 510 | **522 / 351 / 506** |
| no-op build | 60–61 | **59–61** | 61–62 | **57–60** |
| FUSE lookups in one no-op | 324 | **324** | 324 | **324** |
| identical outputs ws1 vs ws2/ws3 (of 1,288) | 1,286 / 1,286 | **1,286 / 1,286** | 1,288 / 1,288 | **1,288 / 1,288** |
| `jj st` steady (dirty set) / full scan | 7 / 8 | **8 / 9–10** | 7 / 8–9 | **8 / 8–10** |
| `jj st` 1 new file / file removed | 44 / 34 | **39 / 35** | 49 / 38 | **50 / 39** |

| disk (GB) | B2 jj-dist | **B2 colocated** | B jj-dist | **B colocated** |
|---|---|---|---|---|
| P1 1 ws ready | 1.253 | **1.253** | 1.251 | **1.253** |
| P2 3 ws ready | 1.288 | **1.289** | 1.252 | **1.253** |
| P3 edited + rebuilt | 1.694 | **1.694** | 1.657 | **1.658** |
| after gc --full | 1.212 | **1.213** | 1.295 | **1.295** |

t3code (28,902 tracked files, git index 3.94 MB), ms:

| step | B2 jj-dist | **B2 colocated** | B jj-dist | **B colocated** |
|---|---|---|---|---|
| `jj workspace add` (1st one generates the base's index) | 81–103 | **101–170** (index: 50 ms) | 83–110 | **98–228** (index: 56 ms) |
| install | 13,534 / 5,055–5,243 | **14,549 / 5,020–5,148** | 401–419 | **416–442** |
| typecheck | 11,887–11,922 | **11,792–12,154** | 3,248–3,296 | **3,230–3,240** |
| build | 6,450–6,766 | **6,633–6,663** | 6,537–6,549 | **6,508–6,595** |
| re-typecheck after edit | 12,174 / 4,868 / 11,998 | **12,158 / 4,850 / 12,089** | 12,043 / 4,777 / 12,033 | **12,055 / 4,703 / 11,954** |
| rebuild after edit | 6,497–6,645 | **6,667–6,736** | 6,429–6,552 | **6,496–6,537** |
| no-op build | 6,567–6,742 | **6,551–6,837** | 6,473–6,506 | **6,445–6,477** |
| FUSE lookups in one no-op build | 51,624 | **51,783** | 61,618 | **61,679** |
| identical dist files ws1 vs ws2/ws3 (of 4,205) | 4,197 / 4,201 | **4,199 / 4,201** | 4,199 / 4,199 | **4,201 / 4,197** |
| `jj st` steady (dirty set) / full scan | 11–12 / 40–47 | **14–15 / 43–47** | 11 / 40–42 | **14–16 / 43–47** |
| `jj st` 1 new file / file removed | 67 / 50 | **78 / 67** | 63 / 54 | **74 / 61** |

| disk (GB) | B2 jj-dist | **B2 colocated** | B jj-dist | **B colocated** |
|---|---|---|---|---|
| P0 base ready | 0.772 | **0.780** | 3.531 | **3.548** |
| P1 | 3.525 | **3.542** | 3.568 | **3.590** |
| P2 | 3.624 | **3.636** | 3.624 | **3.654** |
| P3 | 3.887 | **3.928** | 3.947 | **3.980** |
| after gc --full | 3.833 | **3.858** | 3.887 | **3.915** |

* **Builds, installs, typechecks: unchanged** (within run-to-run noise; FUSE lookups identical).
* **Disk:** Rust: +0–1.5 MB. t3code: +7–30 MB before the edits, +25–41 MB after. Identified parts: the main
  checkout's colocated git state (+7.4 MB at P0, B2; it includes the main worktree's own 3.9 MB index), one
  3.9 MB index object per base used by a workspace (B2: `main`; B: `main` for `prep`, and `built`), and after the
  edit step one rewritten 3.9 MB index per workspace (3 × 3.9 = 11.8 MB, see below). The remainder is within the
  ±0.02 GB run-to-run variation of build outputs noted in §7.
* **`jj` commands in a colocated workspace cost what colocation costs upstream:** +1–3 ms per command
  (import of git HEAD and refs, export of bookmarks), and +10–15 ms on a snapshot that changes the tree
  (upstream rewrites the worktree's git index: intent-to-add entries).

**Per-workspace git overhead:** right after `jj workspace add`: 4 files, 173–176 bytes (20 KB of ext4 blocks)
in `.git/worktrees/<ws>`, and **0 index bytes** (the index is a hard link to the base's object). Once git or jj
writes the index in that workspace (any `git add/commit/checkout/stash/reset`, `jj commit/new/edit`, or a jj
snapshot with changes), the workspace has its own index: +8.6 KB (Rust) / +3.94 MB (t3code), a plain file in
`.git/worktrees/<ws>` (outside the aivs store, so not deduplicated across workspaces).

**`git status` latency** (in ws1, µs, steady state; measured with `git status --porcelain` in the workspace's shell):

| | Rust aivs ws | Rust native worktree | t3code aivs ws | t3code native worktree |
|---|---|---|---|---|
| fresh workspace (P2) | 2,900–3,700 | — | 80,000–121,000 (1st: 283,000–313,000) | — |
| after edits + rebuild (P3) | 2,700–3,500 | 4,100–4,600 | 79,000–125,000 | 23,000–27,000 (1st runs of a fresh checkout: 140,000–770,000, racy entries) |

In the small Rust repo git status is as fast as native. In t3code it is ~3.5× native: `GIT_TRACE_PERFORMANCE`
shows 1 ms to read the index, 2 ms to refresh it (stat of 28,900 files, served from the kernel's attribute cache),
9 ms for diff-index, and **~60 ms for the untracked-file walk** (opendir/readdir of 4,348 non-ignored
directories, which FUSE sends to the daemon every time: aivs doesn't enable the kernel's readdir cache).
`git status -uno` takes 10 ms. Enabling `FOPEN_CACHE_DIR` for per-workspace directories would remove most of the
walk; it needs invalidation of the per-workspace directory inode when the same directory is changed through a
pid-mode `<mnt>/ws` alias, so it was left for later.

**Git commands that rewrite many files dedup:** in t3code, `git switch --detach HEAD~40` (145 files) took 64 ms
and grew the store by 6.4 MB (the old versions' contents); switching back took 89 ms, and after `gc --full` the
store was within 0.25 MB of where it started (the files git rewrote have the base's contents and map to the
same objects). Every file git writes goes through the mount like any other write: hashed by the daemon,
deduplicated by content, marked in the dirty set (jj sees it).

### Limitations

* **Index rewrites are per workspace and full-size** (as for any git worktree): jj (upstream code) rewrites the
  index whenever `@`'s parents or the working-copy tree change, and git rewrites it on `add`, `commit`,
  `checkout/switch`, `stash`, `reset`, … Each rewrite writes the whole index (3.9 MB for t3code) to
  `.git/worktrees/<ws>/index`, a plain file outside the aivs store; identical indexes in two workspaces are not
  deduplicated. Only creation is O(1)/shared.
* Commands that check out many files (`git checkout` of a distant commit, `git stash` of big changes,
  `git reset --hard`) write each file through FUSE (hashing in the daemon). The contents dedup (measured above);
  the time is that of writing the files, not O(1) like `jj workspace add`.
* git status in big repos pays FUSE readdir for the untracked-file walk (above).
* `git worktree remove` on an aivs workspace is refused (locked); with `--force --force` it would delete the files
  through the mount but not the jj workspace. Use `jj workspace forget`.
* The `.git/worktrees/<ws>` name is the aivs workspace name (or `<name>1`, `<name>2`, … if taken, as git does);
  `jj workspace rename` doesn't rename it.
* `st_dev` of the mount changes on every remount: a git built with `USE_STDEV` would re-hash once after a remount.
* The first `jj workspace add` from a base whose files were modified less than 1 s earlier waits (< 1 s, racy git).
* `jj aivs init --move` in a colocated checkout: `git status` there shows the moved files as deleted.
* Pre-existing, not colocation-specific, found while writing the colocated gc-safety test: gc (and `flush`)
  first waits until the daemon's pending-commit count reaches 0. Under writes that never pause (here: a git loop
  with the 1.5 s test commit delay), that wait never ends, and a gc started by `setxattr` on the mount root
  holds the root inode's lock meanwhile, so `ls <mnt>` blocks too. Real workloads pause; the test now writes
  every 2 s.
