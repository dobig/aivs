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

The paths below are the FUSE backend's (Linux). With the reflink backend (macOS, §12) a workspace is
`<repo-parent>/<repo-name>.aivs/workspaces/<ws>`, and `workspace run/shell` run there (no stable path).
`jj workspace root --name <ws>` prints the path in both cases.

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
| `aivs.enabled` | `false` | `jj workspace add` creates aivs workspaces (else upstream behaviour); reflink: the maintenance daemon runs only while it is true (the next command stops it). `forget`/`remove` release aivs workspaces whatever it says (by the working copy's `aivs.json` under `<mnt>`, in any repository `jj aivs init` set up: `aivs.backend` is set) |
| `aivs.home` | FUSE: `<repo>/.jj/aivs`; reflink: `<repo-parent>/<repo-name>.aivs` (or `$AIVS_HOME`) | store, bases, workspace headers, `daemon.log`, `ctl.sock`, `maint.json`, quarantine, trash |
| `aivs.home-layout` | `sibling` (written by `jj aivs init`, reflink) | without `aivs.home`: `sibling` = `<repo-parent>/<repo-name>.aivs`, `jj` = `<repo>/.jj/aivs`; a reflink repo without the key keeps `.jj/aivs` if it exists (§12, layout) |
| `aivs.mnt` | FUSE: `<home>/mnt`; reflink: `<home>/workspaces` (or `$AIVS_MNT`) | FUSE mount, or the reflink workspace directory; workspace `X` is `<mnt>/X` |
| `aivs.default-base` | `main` | base for `jj workspace add` |
| `aivs.stable-name` | `ws` | stable path `<mnt>/<stable-name>` used by `workspace run/shell` |
| `aivs.daemon-args` | — | extra `jj aivs mount` flags for the auto-started daemon (e.g. `["--threads", "8"]`) |
| `aivs.dirty-set` | `true` | use the daemon's dirty set for snapshots (`false` = always a full scan, like `local`) |

Every `aivs.*` setting (also the macOS daemon, dedup and cargo keys of §12 and the agent keys) is listed in
the [configuration reference of the user guide](guide.md#configuration-reference).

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

Tool commands (`jj aivs --help`): `init warm import mount umount status new rm overlap land run shell snapshot gc op-prune dedup verify du base`.
`jj aivs run/shell` = `jj workspace run/shell`. `shell` has no command argument (it starts `$SHELL`;
`run <ws> -- cmd` runs a command). `aivs aivs run <ws> --mnt M -- cmd` (with `--mnt` or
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

* jj's view lists every workspace's `@`, so every operation costs O(N) with N workspaces (format of
  upstream jj, unchanged). Creation in batches, a bounded operation log and a quieter default `jj log`
  are in §10. Git colocation: see §9.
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
jj aivs init && jj workspace add agent1 && cd "$(jj workspace root --name agent1)"   # FUSE: .jj/aivs/mnt/agent1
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
* ~~git status in big repos pays FUSE readdir for the untracked-file walk~~: fixed in §10 (kernel readdir cache).
* `git worktree remove` on an aivs workspace is refused (locked); with `--force --force` it would delete the files
  through the mount but not the jj workspace. Use `jj workspace forget`.
* The `.git/worktrees/<ws>` name is the aivs workspace name (or `<name>1`, `<name>2`, … if taken, as git does);
  `jj workspace rename` doesn't rename it.
* `st_dev` of the mount changes on every remount: a git built with `USE_STDEV` would re-hash once after a remount.
* The first `jj workspace add` from a base whose files were modified less than 1 s earlier waits (< 1 s, racy git).
* `jj aivs init --move` in a colocated checkout: `git status` there shows the moved files as deleted.
* ~~gc waits until no commit is pending (starves under nonstop writes) and blocks `ls <mnt>`~~: fixed in §10;
  the colocated gc-safety git loop is back to its original speed.

## 10. Hardening (branch `hardening`): gc under load, readdir cache, many workspaces

Three commits on top of `colocate`: `867fa56` (gc), `f92d62b` (directory-listing cache), `48bac9a` +
follow-up (many workspaces). Install unchanged (§2). New suites: `tests/gc-stress.sh`, `tests/dircache.sh`,
`tests/oplog.sh`; benchmarks in `bench/hardening/`.

### 10.1 gc never starves and never blocks the mount

Before: gc (and `flush`) first waited until the daemon had no pending commit; under writes that never pause
the wait never ended, and a gc started through the mount root's xattr held the root inode meanwhile (`ls <mnt>`
hung). Now gc is **epoch-based mark & sweep**:

* `begin_gc_epoch` (under the gc write lock, microseconds): from then on every object that is written,
  adopted, hard-linked into a workspace, or only *referenced* again (the store's `touch` runs before its
  existence check, so a dedup hit counts too) is recorded in the epoch's `gc_new` set;
* mark: the bases' trees, the git index objects, each workspace's own blobs (copied under that workspace's
  lock, then walked without locks), open handles and pinned files;
* sweep: only objects unreachable at the epoch **and** not touched during it (checked per object under the
  `gc_new` mutex, so a concurrent write either is seen or happens after the delete and re-creates the object).
  Pack compaction copies the live records into its own new pack (no writer lock), and moves an index entry only
  if it still points where it did;
* `flush` waits only for commits queued **before** it was called (tickets), not for the queue to be empty;
* `jj aivs gc` uses the daemon's control socket (`gc` / `flush` requests); the root xattr only starts a
  background gc and returns at once, so no FUSE request on the root waits for a gc.

Also fixed (pre-existing): the daemon died with SIGBUS when a file it was hashing with mmap was truncated
concurrently; large files are now hashed with `read()`.

| | before (`colocate`) | after |
|---|---|---|
| gc under nonstop writes (`tests/gc-stress.sh`, 4 workspaces, writes/renames/unlinks with open handles) | never completes (killed after 120 s; 179,833 pending commits) | 30 s: **58,274 gcs**, median 0 ms, p95 1 ms, **max 4 ms**; 27,310 file ops/s; 429,177 objects freed, 96,921 kept by the epoch; **verify OK**, remount + verify OK, model comparison: 0 lost or corrupt files |
| `ls <mnt>` / `stat` during gc | blocks for the whole gc | median 0.13 / 0.01 ms, **max 1.49 / 0.14 ms** |
| real store, t3code (2.9 GB, 3 workspaces × 2 writers copying real source files, 25,500 ops/s) | — | 30 full gcs: **median 79 ms, max 463 ms**; `ls <mnt>` median 0.10, max 16 ms; verify OK |
| real store, Rust (1.2 GB, same load, 24,200 ops/s) | — | 30 full gcs: **median 12 ms, max 113 ms**; `ls <mnt>` median 0.09 ms; verify OK |
| `tests/gc-safety.sh` | 129/129; colocated 135/135 **with the git loop slowed to one write per 2 s** | **129/129** (7,201 concurrent gcs); colocated **135/135 with the original fast git loop** (7,098 gcs, 2,586 git status/add/commit rounds) |

(`bench/hardening/gc-load.py <home> <mnt> <ws>...`.)

### 10.2 Directory listings cached by the kernel

`--dir-cache` (daemon option, `jj aivs mount --dir-cache …`, or `aivs.daemon-args`):

* **`full`** (default when user namespaces work, i.e. ns mode is available): `opendir` answers `ENOSYS`, so the
  kernel caches every directory listing and sends no OPENDIR/RELEASEDIR at all. Every create, unlink, rename,
  mkdir, rmdir, symlink and link invalidates the directory's cached listing and attributes (`notify_inval_inode`)
  and the name (`notify_inval_entry`) before the reply. The ns-mode stable path is a bind mount of
  `<mnt>/<ws>` (same inodes), so it is covered. pid mode's `<mnt>/ws` (one set of "vid" inodes whose contents
  depend on the calling process) can't be cached this way: in this mode it is refused with a hint.
* **`perws`** (default when ns mode is unavailable): `FOPEN_CACHE_DIR|FOPEN_KEEP_CACHE` on per-workspace
  directories only, pid-mode directories uncached; pid mode works.
* `off`: as before.

Also: failed lookups under a workspace are cached by the kernel (negative entries, `--neg-ttl`, default 60 s;
invalidated by the same notifications), and `FLUSH` answers `ENOSYS` (the kernel stops sending it on every
`close`). Measured and dropped: longer attr/entry TTLs (3600 s: no change).

t3code, ns mode, ws1 vs a native `jj workspace add --plain` checkout of the same commit (median of 11; vp build
median of 3; `bench/hardening/fsbench.sh`):

| ms | before: aivs ws | **after: aivs ws** | native |
|---|---|---|---|
| `git status` | 81.4 | **31.2** | 32.4–33.6 |
| `git status -uno` | 14.8 | **14.5** | 14.2–14.4 |
| `jj st` | 14.5 | **14.2** | 17.0–17.3 |
| `vp build` | 6,519 (+11.7 %) | **6,358 (+8.3 %)** | 5,838–5,871 |

One `git status` used to cost 4,090 OPENDIR + 8,180 READDIR + 4,090 RELEASEDIR + 4,246 GETATTR requests; now
149 GETATTR + 148 OPEN. Lookups in a no-op `vp build`: 61,700 → 4,800 (negative entries). Steps tried one at a
time: per-workspace dir cache alone 81 → 47.5 ms; + no FLUSH 48.1 (build −1 %); + negative entries 45.5
(build −1.6 %); full cache 31.2 ms. In the 3-workspace benchmark (below) `git status` in an aivs workspace is
31–36 ms (before: 79–125 ms; native 23–27 ms).

Tests: `tests/dircache.sh` (**167 checks**; in each mode, after every mutation, from long-lived processes with
warm caches, through `<mnt>/<ws>`, pid-mode `<mnt>/ws` and the ns bind: listings and lookups equal the model;
same names with different types in two workspaces; negative entry then create through another path; a
600-entry directory listed in chunks; the mount root after workspace add/remove; mutation test: with the
invalidation removed the stable-path cases fail). `tests/jj-aivs.sh` checks that pid mode is refused under
`full` and works after `jj aivs mount --dir-cache perws`.

### 10.3 Many workspaces

jj stores one view per operation, listing every workspace's working-copy commit (protobuf in
`.jj/repo/op_store/views`, content-addressed). **The format must stay upstream's** (upstream jj must open the
repo), so a more compact view store is not an option: a view can't reference another, and every operation
must have its own. What aivs changes is how many operations and views there are, how long they are kept, and
what `jj log` shows:

* **Batch registration:** `jj workspace add PREFIX --count N [--start K]` creates `PREFIX<K>`..`PREFIX<K+N-1>` in
  **one** operation (single adds cost two operations each: upstream's "add workspace" + aivs' "create initial
  working-copy commit"). Name clashes and `-r` are refused before anything is created; the workspace store is
  written once (upstream's `WorkspaceStore::add` rewrites the whole file per workspace).
* **Bounded operation log** (`src/oplog.rs`), automatic after every successful command in an aivs repo, or
  `jj aivs op-prune [--max-size] [--min-ops] [--dry-run]`: keep the newest operations whose views total
  `aivs.op-log.max-size` (default 512M), at least `aivs.op-log.min-ops` (default 200); prune once the log
  exceeds 1.5 × max-size and min-ops/2 operations were added since the last prune. Pruning is upstream's
  `jj op abandon ..X` (rewrite the kept operations onto the root operation) + `jj util gc`'s
  `OpStore::gc` (unreachable operations/views older than `aivs.op-log.gc-grace`, default 600 s), plus what
  upstream leaves out:
  * **every** workspace's working-copy operation id is remapped under its working-copy lock (upstream remaps
    only the current workspace; the others fail with "operation not found");
  * a workspace whose operation was cut off is mapped to the oldest kept operation if that operation shows the
    same working-copy commit for it (an idle workspace: jj's staleness check is then exactly what it would have
    been), else that operation is kept ("pinned") below the kept range; so a workspace whose `@` was rewritten
    elsewhere is reported stale and `jj workspace update-stale` fixes it, as upstream;
  * the index segments are linked to the rewritten ids (no reindexing).
  The check after a command only reads the operations created since the previous check (`.jj/repo/aivs_op_log`).
  `jj undo` works within the kept operations; `aivs.op-log.max-size = 0` disables pruning.
* **Default `jj log`:** `jj aivs init` sets the repo's `revset-aliases.'builtin_log()'` to upstream's
  definition minus other workspaces' working-copy commits that are empty, undescribed leaves (agents that haven't
  done anything yet). They show again as soon as they have changes or a description; `jj log -r 'working_copies()'`
  lists all. A user `revsets.log` still overrides it.

Measured with `bench/hardening/scale.sh` (Rust repo, colocated, workspaces created for real, no builds; each
checkpoint adds 3 more single `workspace add`s); before = `colocate` + items 1–2 with single adds:

| N | | `.jj/repo` | views (files) | newest view | create N | `jj st` | `jj new` | `workspace add` | default `jj log` |
|---|---|---|---|---|---|---|---|---|---|
| 10 | before | 75 KB | 37 KB (33) | 1.5 KB | 1.5 s | 9 ms | 36 ms | 74 ms | 11 ms, 37 lines |
| | **after** | **38 KB** | 17 KB (14) | 1.5 KB | **0.6 s** | 10 | 36 | 74 | 12 ms, **11 lines** |
| 100 | before | 1.4 MB | 1.1 MB (222) | 9.5 KB | 6.7 s | 15 | 46 | 79 | 18 ms, 229 lines |
| | **after** | **194 KB** | 113 KB (24) | 9.5 KB | **0.6 s** | 17 | 48 | 82 | 19 ms, **17 lines** |
| 1,000 | before | 94 MB | 91 MB (2,031) | 89 KB | 89 s | 46 | 112 | 112 | 93 ms, 2,041 lines |
| | **after** | **1.6 MB** | 1.0 MB (34) | 89 KB | **5.2 s** | 58 | 120 | 127 | **66 ms, 23 lines** |
| 10,000 | before | **9.0 GB** | 9.0 GB (20,040) | 899 KB | 2,939 s | 403 | 827 | 523 | **4,265 ms, 20,053 lines** |
| | **after** | **16 MB** | 10 MB (44) | 899 KB | **54 s** | 532 | 954 | 691 | **593 ms, 29 lines** |

* Repo size and creation time: O(N²) → O(N) (9.0 GB → 16 MB at 10,000; 49 min → 54 s).
* **Per-operation latency stays O(N)** (each command reads the 899 KB view, each operation writes one): that
  is upstream's format. The difference between the two 10,000 rows is the repo, not the code: on the *same*
  repo the `colocate`+items 1–2 binary and the final one give `jj st` 529 vs 530 ms; with pruning disabled,
  526 ms. The auto-prune check costs nothing measurable.
* Churn at 10,000 workspaces (300 `jj describe` in w1, max-size 64M): one prune (kept 200 operations, remapped
  10,013 workspaces in 2.3 s, then ~1 s with the fixes below), op latency median 952 ms, p99 993 ms (max 3.3 s =
  the prune); once the grace period passed, op_store 280 MB → 180 MB (200 views). Without pruning it grows by
  0.9 MB per operation forever.
* Prune cost at 10,000 workspaces: 4.7 s → **0.93 s** after reading the workspace store once (its API re-reads
  the whole file per lookup) and remapping in parallel.

Tests: `tests/oplog.sh` (**34 checks**: batch add incl. git worktrees and `--no-colocate`, refusals with
nothing created; the log alias; automatic pruning with every workspace working without `update-stale`, `@`
described from another workspace, `@` rewritten from another workspace → stale exactly as upstream, then
`update-stale`; `jj undo`; op log ends at the root; upstream jj reads the pruned repo; `op-prune`; `util gc`;
`aivs verify`).

### 10.4 Final regression

| suite | result |
|---|---|
| jj's own CLI suite (§6 method) | **1,188 / 1,191**, the same 3 known failures (version string, help tip, md docs) |
| `tests/git-coloc.sh` | **101 / 101** |
| `tests/jj-aivs.sh` | **73 / 73**; colocated **74 / 74** (pid-mode check is now two checks: refused under `full`, works under `perws`) |
| `tests/isolation.sh` | **189 / 189**; colocated **193 / 193** |
| `tests/gc-safety.sh` | **129 / 129**; colocated **135 / 135** (fast git loop) |
| `tests/gc-stress.sh` (new) | **12 / 12** |
| `tests/dircache.sh` (new) | **167 / 167** |
| `tests/oplog.sh` (new) | **34 / 34** |
| `cargo test` | **9 / 9** |

3-workspace benchmarks, colocated, ns mode (`COLOC=1 bench/jj-dist/arm.sh <p> <arm> ns`), vs §9:

| Rust, ms | B2 §9 | **B2 now** | B §9 | **B now** |
|---|---|---|---|---|
| `jj workspace add` | 71–90 | **66–91** | 83–94 | **68–79** |
| cold build / inherited | 6,913 / 6,845 / 6,859 | **7,023 / 6,934 / 6,880** | 63 / 62 / 70 | **66 / 67 / 63** |
| first rebuild after edit | 511 / 337 / 500 | **504 / 338 / 491** | 522 / 351 / 506 | **544 / 339 / 491** |
| no-op build | 59–61 | **55–61** | 57–60 | **57–59** |
| `jj st` steady / 1 new file / removed | 8 / 39 / 35 | **8–9 / 39 / 35** | 8 / 50 / 39 | **8–9 / 45 / 35** |
| `git status` (µs) | 2,700–3,700 | **2,200–2,700** | | **2,200–2,900** |
| disk after gc --full (GB) | 1.213 | **1.213** | 1.295 | **1.295** |

| t3code, ms | B2 §9 | **B2 now** | B §9 | **B now** |
|---|---|---|---|---|
| install | 14,549 / 5,020–5,148 | **13,445 / 4,841–5,073** | 416–442 | **409–427** |
| typecheck | 11,792–12,154 | **11,680–11,828** | 3,230–3,240 | **3,030–3,137** |
| build | 6,633–6,663 | **6,452–6,482** | 6,508–6,595 | **6,378–6,501** |
| rebuild after edit | 6,667–6,736 | **6,403–6,444** | 6,496–6,537 | **6,333–6,393** |
| no-op build | 6,551–6,837 | **6,313–6,639** | 6,445–6,477 | **6,318–6,354** |
| FUSE lookups in one no-op build | 51,783 | **16,126** | 61,679 | **35,767** |
| `jj st` steady / 1 new file / removed | 14–15 / 78 / 67 | **14–15 / 60 / 59** | 14–16 / 74 / 61 | **14–16 / 68 / 60** |
| `git status` P3 (native 23–27) | 79–125 | **32–36** | | **31–37** |
| disk P0 / P3 / after gc (GB) | 0.780 / 3.928 / 3.858 | **0.780 / 3.910 / 3.857** | 3.548 / 3.980 / 3.915 | **3.554 / 3.990 / 3.911** |

No regression: t3code is 1–4 % faster everywhere and `git status` is near native; Rust is within run-to-run
noise (the largest difference, B2's first cold build +1.6 %, is below the spread between §7 and §9 runs of the
same code); disk within the ±0.02 GB run-to-run variation of §7.

### 10.5 Limitations

* `--dir-cache full` (the default with ns mode) refuses pid mode; restart the daemon with `--dir-cache perws`
  (`jj config set --repo aivs.daemon-args '["--dir-cache","perws"]'`) to use it (directory listings of
  per-workspace paths are still cached then).
* Changes made underneath the mount (directly in the store) are not seen by the kernel caches; nothing
  legitimate does that (same as the dirty set, §8).
* t3code's `vp build` is still +8 % vs native (remaining FUSE getattr/open of the build's ~34,000 output files).
* Every jj operation is O(N) in the number of workspaces (upstream's view format); at 10,000 workspaces
  `jj st` takes ~0.5 s and `jj new` ~1 s.
* Pruning is `jj op abandon`: history older than the kept operations is gone (`jj op restore` to it fails); a
  workspace whose `@` was rewritten elsewhere pins one old operation (its view) until it is updated. A jj command
  that loaded the repo before a prune and commits after it creates a second op head whose ancestry is the old,
  cut-off chain; jj merges it with the pruned head like any concurrent operation (base: the root operation;
  identical changes merge cleanly), as with upstream `jj op abandon` run concurrently. The window is the prune
  itself (~1 s at 10,000 workspaces, a few ms with tens).
* Single `jj workspace add` still costs two operations (upstream's `init_workspace_with_existing_repo`); use
  `--count` for many.

## 11. Agent-native jj (branch `agent-native`)

Agent mode (no terminal, or `AIVS_AGENT=1`): no editors, prompts or pager; errors as one JSON object on stderr
with a fixed exit code per category; global `--json`; automatic, lossless recovery of stale working copies;
`jj aivs overlap`; `jj land`. Usage, schemas and error codes: [agent.md](agent.md).

Also fixed: concurrent commands that all found the daemon stopped (agents adding workspaces at the same time)
each started one, and the second mounted over the first. Starters now take `daemon-start.lock`, and a daemon
holds `daemon.lock` for its lifetime (one daemon per aivs home).

### Tests

| suite | result |
|---|---|
| `tests/agent-native.sh` (new) | **93 / 93** (every call with stdin closed and a timeout; editors and pager configured as `sleep 120`) |
| jj's own CLI suite (§6 method, binary run as `jj` with `AIVS_AGENT=0`) | **1,188 / 1,191**, the same 3 known failures |
| `tests/jj-aivs.sh` | **73 / 73**; colocated **74 / 74** |
| `tests/isolation.sh` | **189 / 189**; colocated **193 / 193** |
| `tests/gc-safety.sh` | **129 / 129**; colocated **135 / 135** |
| `tests/git-coloc.sh` | **101 / 101** |
| `tests/gc-stress.sh` | **12 / 12** |
| `tests/dircache.sh` | **167 / 167** |
| `tests/oplog.sh` | **34 / 34** (the stale check now sets `aivs.auto-update-stale=false` to see upstream's error) |
| `cargo test --release` | **9 / 9** |

jj's CLI suite runs jj without a terminal, which would turn agent mode on. Its tests check human output
(error text, editor behaviour), so the suite runs with `AIVS_AGENT=0`. With agent mode on, 405 of its
tests differ, as designed: errors become JSON and editors are blocked.

### End to end (`bench/agents-e2e.sh`)

8 concurrent agents on a colocated JS project: no terminal, stdin closed, 60 s timeout on every jj call.
Each agent does `workspace add`, then edits (its own feature file plus the shared registry, which
conflicts on every land; agents 0 and 1 also edit different lines of `util.js`), then `describe -m`,
`aivs overlap --ws --json`, and `land --json`. On `land_conflict` it rebases, regenerates the registry
and lands again.

| | result |
|---|---|
| hangs / human input / failed agents | **0 / 0 / 0** |
| wall clock, 8 agents (26 land attempts, 18 conflict retries) | **1.0 s** |
| final main | all 8 features, registry complete, both `util.js` edits merged, 8 linear commits, no conflicts or divergence, project test passes, git `main` = jj `main`, `git status` clean, no worktrees or workspaces left, one daemon |
| per command, median (max) | `workspace add` 610 (first one starts the daemon; the others wait for it), `describe` 60 (70), `aivs overlap` 20 (30), `land` 20 (50), `rebase` 20 (40), `st` 20 (30) ms |
| `jj aivs overlap` at 1,001 workspaces | **110 ms** cold (1,000 small tree diffs, 68 ms) and warm (all cached, 58 ms); correct: `util.js` (3 live), `new5.js` (2 committed) |
| `jj st` at 1,001 workspaces | 60 ms; 170 ms with the overlap warning on |

### Limitations

* Lands are serialized per repo by the land lock: one land takes about 20–50 ms, so roughly 20–50 lands
  per second. Waiting lands time out after `--lock-timeout` (default 300 s).
* A land retries at most 5 times when non-land commands keep moving trunk while it runs. A bookmark made
  conflicted by something outside the lock is reported (`land_race`), not fixed.
* Automatic stale recovery is on by default only in agent mode. Humans opt in with
  `aivs.auto-update-stale=true`, so upstream behaviour and upstream's tests stay unchanged.
* `--json` on a command without its own JSON form returns that command's text output wrapped in a
  document (`stdout`, `messages`), not structured fields.
* Live overlap needs aivs workspaces with the daemon running. Plain workspaces, or no daemon: only
  committed (snapshotted) changes count. A workspace whose last snapshot was under an earlier daemon run
  reports everything written since the daemon started (`since-daemon-start`).
* `overlap` still walks every workspace once, with an index query and a cache lookup each: about
  0.06 ms per workspace.

## 12. macOS: reflink backend, optional macFUSE

On macOS aivs builds without FUSE by default and makes workspaces with APFS clones. FUSE is opt-in
(`--features macfuse`). Linux keeps FUSE always built and `auto` means FUSE, so nothing changes there.

### Build

| build | FUSE daemon | needs |
|---|---|---|
| `cargo build --release` (Linux) | yes (pure-Rust mount, fusermount3) | as before |
| `cargo build --release` (macOS) | no | nothing |
| `cargo build --release --features macfuse` (macOS) | yes | macFUSE (libfuse via pkg-config: `PKG_CONFIG_PATH=/usr/local/lib/pkgconfig`) |

`build.rs` sets `cfg(aivs_fuse)` (Linux, or the `macfuse` feature). `src/sys.rs` holds the OS calls that
differ:

| Linux | macOS |
|---|---|
| `pipe2(O_CLOEXEC)` | `pipe` + `FD_CLOEXEC` |
| `syncfs` | `fsync` |
| `/proc/<pid>/stat` (ppid, start time) | `proc_pidinfo(PROC_PIDTBSDINFO)` |
| `/proc/<pid>/environ` | `sysctl(KERN_PROCARGS2)` |
| `/proc/self/mountinfo` | `getfsstat(MNT_NOWAIT)` |
| `fusermount3 -u` | `umount` |

ns mode (user and mount namespaces) is Linux-only. Elsewhere the probe fails at once, so `auto` is pid
mode and `--mode ns` is refused.

### Backends

`jj aivs init --backend auto|fuse|reflink` writes `aivs.backend` to the repo config. `auto` means reflink on
macOS when the filesystem can clone, otherwise fuse; on Linux it means fuse. A repo without the key
(made before this setting existed) uses fuse wherever FUSE is built.

| | **reflink** (macOS default) | **fuse** |
|---|---|---|
| base | `<home>/bases/<name>.tree`: a CoW clone of the checkout (no `.jj`/`.git`); `--move` not needed | content-addressed store |
| workspace | `<home>/workspaces/<name>`: a plain directory, one `clonefile(2)` of the base directory (Linux: per-file FICLONE); `<home>` = `<repo-parent>/<repo-name>.aivs` by default | `<home>/mnt/<name>` on the FUSE mount (`<home>` = `<repo>/.jj/aivs`) |
| creation | O(files), in the kernel | O(1) |
| space | shared copy-on-write by APFS; a written file's blocks diverge | shared through the store |
| daemon | maintenance daemon (dedup, warm), auto-started, background priority; nothing serves files | yes (auto-started), serves the mount |
| `jj st` | jj's full scan (or Watchman with `fsmonitor.backend`); `tree_state` adopted from the base as in §1 | dirty set from the daemon |
| `workspace run/shell` | in `<home>/workspaces/<name>`; **no stable path** | at `<mnt>/ws` (ns or pid mode) |
| git worktree | yes; its index is built per clone (clones have their own inodes and ctimes) | yes; one index per base, hard-linked |
| `aivs snapshot`, `--from` | clone of the workspace becomes a base | store snapshot |
| `aivs gc` / `du` | `aivs dedup` (below) / use `df` | store gc / usage |
| `aivs verify` | bases have files and a tree_state; workspaces have a directory and an existing base | store integrity |
| `aivs mount/umount` | refused | daemon |
| `aivs overlap` | committed and snapshotted changes (no live dirty set), plus trunk's changes since the fork point | live + committed, plus trunk's |

Adopting the base's `tree_state` also works for clones: `clonefile` keeps each file's mtime and size, so
after `jj workspace add` the first `jj st` reports a clean working copy without rewriting anything
(`tests/reflink-backend.sh` checks this). `git status` is clean too.

### Measurements (Apple Silicon, macOS 26, APFS)

The project was this repository (Rust, built on jj-cli 0.48), cloned to `/tmp` with
`target/release` built in place: 6,894 files, 1.8 GB.

| step | result |
|---|---|
| `jj aivs init` (clone checkout → base, file by file) | 1.03 s, +2.5 MB on disk (`df`) |
| `jj workspace add wsN`, N = 1..5 | 156–177 ms each: directory `clonefile` 69–85 ms, jj 73–82 ms, git index 1–2 ms |
| disk for 5 workspaces (`df` before/after) | **+13.2 MB** (`du` reports 9.1 GB) |
| first `jj st` in a new workspace | 30 ms, clean; then 10–20 ms |
| `git status` in a new workspace | 10 ms, clean |
| `cargo build --release` in a new workspace | **no-op** (0.55 s, nothing compiled, +0 MB) |
| edit one file, `cargo build --release` | 50.5 s (only the `aivs` crate; 54 s in the base checkout), +62 MB |

Cargo's fingerprints survive the path change because they use the mtimes, which the clone keeps.
Dep-info paths are relative for files in the package. A copy of the same checkout with *new* mtimes
(`git clone`) recompiles the local crate once. Outputs that embed absolute paths (`OUT_DIR`, debug info,
`tsbuildinfo`) still name the base's path. Cargo rebuilds a crate whose tracked env (`env!`) changed;
other tools may not.

Test: `tests/reflink-backend.sh` (41 checks since the field fixes; 32 then: init, add, mtimes, clean `st`/`git status`, run, edits,
isolation between workspaces and from the base, commit, list, snapshot, `--base`, `--from`, `--count`, verify,
gc, mount refused, forget, remove with snapshot, base rm refused while in use, land) passes on macOS.
`cargo test --release`: 12/12 (with the dedup unit tests). The Linux-only suites (`jj-aivs`, `isolation`, `gc-safety`, `git-coloc`,
`dircache`, `oplog`, `agent-native`, `fuse-integration`) need fusermount3, `/proc` and an installed
`~/.local/bin/aivs`; they were not run on macOS. The Linux build was type-checked
(`cargo check --target x86_64-unknown-linux-gnu`, with and without `--tests`) but not run.

### Dedup: `jj aivs dedup`

A workspace shares the base's blocks only until it writes. Files written later never share blocks,
even when they are identical: two agents making the same edit, or building the same dependencies into
their own `target/`. `jj aivs dedup` (macOS/APFS) finds those files across every base
(`<home>/bases/*.tree`) and workspace (`<home>/workspaces/*`). It replaces each duplicate with a clone
of one copy, so they share one set of blocks again. It never uses hard links, so later writes to either
file stay private (copy on write).

```
jj aivs dedup [--dry-run] [--json] [--min-size 4K] [--quiet-period 30] [--grace 600] [--include-busy] [--all]
jj aivs dedup --watch [--quiet-period 30] [--min-size 4K]      # foreground; Ctrl-C stops
jj aivs dedup --recover [--restore ID]... [--discard ID]...    # the quarantine: list, resolve
jj aivs gc [--no-dedup]                                         # reflink repos: runs dedup
```

Defaults come from `aivs.dedup.min-size`, `aivs.dedup.quiet-period` and `aivs.dedup.grace`. The output reports files
scanned, duplicates, files replaced, bytes reclaimed (an estimate) and files skipped, with reasons.
`--dry-run` also lists the groups. `--json` is documented in docs/agent.md.

**How a pass works** (`src/dedup.rs`)

1. Walk the roots. It never enters `.jj` or `.git` (in a workspace, at any depth), so jj and git
   metadata are never touched. It ignores symlinks, special files and files below `--min-size`.
2. Group the files by size. For each group of two or more, read each file's physical extents with
   `fcntl(F_LOG2PHYS_EXT)`. Files with the same extent list already share all their blocks. A group
   that is a single such cluster is finished without reading any data. This is why a re-run is cheap
   and a no-op.
3. BLAKE3-hash the rest. Hashes are cached in `<home>/dedup-index.json`, keyed by
   (dev, inode, size, mtime, ctime). Any write changes mtime or ctime, and a replaced file gets a new
   inode, so a stale entry can't match. The cache keeps one version per file; a full pass prunes it to
   the files it used, and the watcher drops the entry of a file that is gone.
4. Within each set of identical files, pick one cluster as the source. Preference goes to the cluster
   with the most files that can't be replaced (open, busy, hard-linked), then the largest, then one with
   a base file. Every file in the other clusters is then replaced.

**One replacement, and what it guarantees**

* Not a candidate: files whose mtime or ctime is newer than the quiet period, files with more than one
  link, `uchg`/`uappnd`/`schg`/`sappnd`/compressed files, files that any process we can inspect has
  open (libproc: every vnode fd of every process of the user), and files in a workspace where a
  process has its working directory (a `workspace run`/`shell`, an agent's shell or build). Files in
  those last three groups can still be the *source*. `--include-busy` drops the working-directory
  rule. The open-file rule always applies.
* Sequence (`dedup::replace_batch`, up to 64 files per batch; details and the safety argument
  in **Safety** below): `fclonefileat(src)` into the quarantine directory
  (`<home>/.aivs-dedup-quarantine/<id>`), check that `dst` is still the inode, size, mtime and ctime
  that were hashed, **compare clone and `dst` byte for byte**, copy `dst`'s xattrs (exactly: the
  clone's own are removed first), ACL, uid/gid, mode, atime and mtime, creation time and flags onto
  the clone and check them; journal the batch (fsync); then per file re-check `dst` and
  `renameatx_np(RENAME_SWAP)` the clone and `dst` (through directory fds). The old file is now in
  quarantine; it is checked at once and again after one holder enumeration for the batch
  (safeguard 1), and deleted only after the grace period (safeguard 2). Any failure leaves `dst`
  unchanged and reports a reason.
* What changes: the inode number and ctime of `dst`, and the mtime of its directory. jj's
  `tree_state` compares mtime and size, so `jj st` stays clean and fast. Git also compares inode and
  ctime, so `git status` re-reads the replaced tracked files once, finds them unchanged, prints the
  same output, and refreshes its index. Cargo compares mtimes, so builds stay fresh.
* Concurrency: passes and quarantine sweeps are serialized by `<home>/dedup.lock` (gc, manual run,
  watcher, `--recover`). SIGINT and SIGTERM stop after the current batch. A killed run is recovered
  from the journal by the next pass or sweep (below). No temporary file is ever created next to a
  user's file any more (earlier versions used `.aivs-dedup.<pid>.<n>` there and deleted such names
  when their pid was gone; a user's own file of that name is now an ordinary file, never deleted).

**Safety: what a process in the window can do, and what happens** (`src/dedup.rs`,
`src/quarantine.rs`, `tests/reflink-dedup-safety.sh`)

Before, a replacement checked the open files once per pass, swapped, compared the old file's size
and mtime, and unlinked it at once: a process that opened `dst` after that check and before the swap
wrote into an unlinked inode, and the write was lost from the path. Two safeguards close this.

1. *After the swap* (safeguard 1). The old inode is now reachable only in the quarantine directory
   and through file descriptors and mappings made before the swap; nobody can newly open it by its
   path. Right after each swap its full metadata (size, mtime, mode, owner, flags, link count,
   xattrs and ACL, digested) and its content hash are compared with what was checked: a write that
   landed between the last check and the swap (also a same-size one with the mtime put back:
   the rename changes the ctime, so only the hash can tell) is seen at once. Then one enumeration
   for the batch (libproc: every vnode fd of every process with its open flags,
   `PROC_PIDFDVNODEPATHINFO`, and every file mapping, `PROC_PIDREGIONPATHINFO2`) finds the holders;
   then metadata and hash once more, to see writes by writers that were gone before the
   enumeration. Changed, or held by a writer (an fd open for writing, or a mapping whose maximum
   protection allows writing that is not copy-on-write: `VM_INHERIT_COPY` marks `MAP_PRIVATE`) →
   the files are swapped back, if `dst` is still exactly the clone (same inode, metadata and ctime)
   and nobody holds the clone (checked before the swap back and again after it). Read-only holders
   (readers, `tail -f`, running executables, read-only or private mappings) don't stop a
   replacement: they read identical bytes from the old inode, which stays in quarantine while they
   hold it. A hard link made in the window raises the link count: swapped back, so the path and
   the link stay one file.
2. *Deferred deletion* (safeguard 2). The old file waits in quarantine. A sweep (the daemon every
   2 s while the quarantine has entries; every `jj aivs dedup` before its pass) stats every entry;
   once the grace period (`aivs.dedup.grace`, 600 s) is over it enumerates holders and deletes an
   entry only if no process holds it (else the grace is extended and the log says so) and its
   content hash and metadata are still the replaced ones. If it changed at any time (a writer that
   safeguard 1 couldn't see, e.g. a process of another user): when `dst` is still exactly the clone,
   the two are swapped back (the writer's data wins; the clone takes its place in quarantine for a
   new grace period); when `dst` changed too, it is a **conflict**: nothing is overwritten, both
   versions are kept, the log says so, and `jj aivs status`, `jj workspace list --aivs`,
   `jj workspace list --json` (`dedup_quarantine`) and `maint.json` show it until
   `jj aivs dedup --recover --restore ID` (exchange: the quarantined version goes to the path, what
   was there takes its place in quarantine; again to swap back) or `--discard ID` resolves it.
   Conflicts are never resolved automatically.
3. *Journal and crashes.* `journal.jsonl` in the quarantine directory: every replacement is
   recorded (`swapping`: both inodes, their metadata, the hash) and fsynced before its swap; later
   states are appended (the last record of an id wins; compacted when mostly obsolete). After a
   crash at any point the next pass or sweep finds: a file without a record (created, never
   swapped: a clone) → deleted; a `swapping` record → the file in quarantine is the clone or the old
   file, recognized by inode, and becomes a normal entry (ctimes unknown, so the hash decides);
   a record whose file is the other side's inode (killed in the middle of a swap back) → sides
   exchanged; a record without its file → dropped; files of another epoch (the journal was lost) →
   orphans, listed, never deleted automatically. Paths are stored relative to their root (workspace,
   base, warm build, checkout), so a moved repository keeps a valid journal.
4. *Where.* The quarantine is `<home>/.aivs-dedup-quarantine` (in the aivs home: `<repo>.aivs/` by default,
   `.jj/aivs` in repositories set up before the field fixes; outside every workspace and the checkout's
   tracked files, so neither jj nor git sees it; never a dedup root; a directory of that name is never entered by a scan). Clones are
   made there and swapped across directories (same volume), so the old file never sits next to the
   user's. A file on another volume than the aivs home is never replaced (`other_volume`; clones and
   renames can't cross volumes, so nothing is ever copied or EXDEV-renamed): with the default layout
   all roots are on one volume. Quarantined bytes still use space: the status shows how much; when
   the volume has less than 2 GiB or 5 % free the grace period is cut to 60 s (holders and hashes
   are still checked). `jj workspace forget` and `jj aivs base rm` drop the entries of the tree they
   remove (or, while a pass holds the lock, the sweep does once they are unchanged).
5. *Test hooks.* `AIVS_DEDUP_TEST_HOOK` pauses (`<stage>=wait:<dir>`), delays, or SIGKILLs a
   replacement or a sweep at a named stage (`after_clone`, `before_check`, `before_swap`,
   `after_swap`, `after_holder`, `sweep`, `before_restore`, `after_restore_swap`, `before_delete`),
   or makes process inspection `blind` (as for processes of other users). Unset, it costs nothing.

What is guaranteed now: a write through any file descriptor or mapping of a process that libproc can
inspect (all processes of the user) is never lost: before the swap it is seen by the checks right
after it, during the holder enumeration by the check after it, later the writer is a holder
(swapped back) or the sweep restores it; only if the path was written too in that moment are both
kept as a conflict (below). Metadata changes (chmod,
chgrp, xattrs, ACLs, flags) count the same. A replaced file is never deleted while held or changed,
never before the grace period, and never lost by a crash.

What remains:
* *Conflicts instead of one file*: a process that opens or maps the file in the instant before its
  swap (after the batch's look at holders, i.e. within milliseconds), writes through that
  descriptor or mapping *and* then writes to the path again, all before the holder check after the
  swap (tens of milliseconds; up to ~0.5 s for the daemon at background priority on a loaded
  machine): both versions are kept and reported (never lost, but no longer one file). The file must
  have been unchanged for the quiet period (30 s) first. The stress oracle, which does exactly this
  on purpose with a 0.2 s quiet period and widened windows, sees about one such conflict per 5–10
  minutes; the content of every path still matched in every run since the fixes below.
* *Processes that can't be inspected* (other users' processes without root; access through
  `/.vol/<dev>/<ino>` or file descriptors passed between processes in a way the enumeration
  misses): their writes are still caught by the sweep's hash (restored, or a conflict) as long as
  they land before the grace period ends; a write that lands after the old file was deleted (the
  writer kept an fd open longer than the grace period while staying invisible) is lost from the
  path, as with any deleted file.
* A shared mapping whose inheritance was changed to copy with `minherit` is taken for a private one.

**Tests** (`tests/reflink-dedup-safety.sh`; `ONLY="1 2"` runs sections, `STRESS=1` the long stress):
every window driven with the test hooks, each checking that the writer's data ends up at the path
with the right metadata and that nothing is left behind:
1. a writer opening `dst` right before the swap with `O_RDWR`, `O_WRONLY`, `O_APPEND`, `O_TRUNC`, or
   a shared writable mapping, writing afterwards: swapped back, the write at the path;
2. the same writer invisible (`blind`), and one opening the quarantined file after the holder check:
   restored from quarantine by the next sweep;
3. a same-size write with the mtime put back, after the swap (restored) and entirely inside the
   window (seen by the hash right after the swap);
4. a shared writable mapping made in the window, fd closed, written later;
5. readers (fd, read-only mapping, `tail -f`, a running executable): replaced, read the same bytes,
   kept in quarantine while they run, deleted after;
6. a hard link made in the window: swapped back, path and link one file;
7. chmod, chgrp, xattr set/removed, `nodump`, an ACL entry in the window, and the same through a
   descriptor held from the window after the swap: the user's latest metadata at the path;
8. `dst` moved away, deleted, replaced by an editor's save, a symlink or a directory, at two stages:
   untouched, no clone or entry left;
9. parent directory renamed or deleted, a workspace forgotten and a base removed mid-pass;
10. a conflict (both versions changed): listed by `jj aivs status`, `jj workspace list --aivs`,
    `jj workspace list --json`, `--recover`; `--restore` both ways, `--discard`;
11. SIGKILL at every stage of a replacement and of a sweep (also of the daemon, restarted by the next
    jj command): the right content, the restore done exactly once, nothing left;
13. a full disk (200 MB APFS image filled with data, then metadata: `no_space`), the 60 s grace on a
    nearly full volume, a read-only directory (`permission`), mode 0444, `uchg` (`flags`), a sticky
    directory;
14. a 255-byte name, NFC/NFD names, case, a user's `.aivs-dedup.123.4` file, a user's directory
    named like the quarantine;
15. a volume mounted inside a workspace, and a workspace root on another volume (`other_volume`);
16. the daemon and manual passes racing while a workspace runs `git checkout` of 150 files back and
    forth, an editor saves, 200 files are created and deleted in a loop, and jj snapshots;
17. the stress oracle (`tests/dedup_stress.py`): 8 processes doing random operations on 48 files
    (16 per workspace, contents from 6 templates, so mostly duplicates) — writes through descriptors
    held up to 1.2 s (`O_RDWR`/`O_WRONLY`/`O_APPEND`/`O_TRUNC`), same-size writes with the mtime put
    back, writes through shared mappings whose fd was closed, atomic saves, truncation, chmod, hard
    links that come and go, rewrites to a template — against the daemon with a 0.2 s quiet period,
    2 s grace and random delays of up to 25 ms before every swap; each path belongs to one process,
    which knows what it must contain; after the daemon is idle and the quarantine empty, every
    path's content and mode must match and no other file may exist. Plus `cargo test` units for the
    batch path (writers, mappings, readers, undetected writes, conflicts and `--recover`, metadata
    before and after the swap, removed workspaces, editor saves, journal recovery).

The stress oracle found five real bugs before it passed: the swap back of a file changed right
around its swap waited for the whole batch and the holder enumeration (~1.5 s under load), so a
write to the path in the meantime made a conflict; a restore enumerated holders *before* its swap
(~0.15 s), so a write to the path then went into quarantine under a stale baseline and could later
be overwritten; the baseline of a quarantined file was taken after the swap (a change already
in it was invisible to quick sweeps); a look at holders right before the swaps that skipped
mappings (for speed) missed a mapping made since the pass started; and checking each file right
after its own swap delayed the following swaps, and the holder check, by seconds under load.

**Cost** (`bench/dedup-cost.sh`, one pass replacing 2,000 duplicate files of 4 KiB–16 MiB, 5.7 GB,
hashes cached; M3 Ultra, 3 rounds, load 1.5): before the safeguards 3.1–4.0 s wall, 2.1–2.7 s CPU
(500–640 files/s); with them 9.1–9.8 s wall, 7.7–8.1 s CPU (204–220 files/s, about 3x): re-hashing
each old file once after its swap 2.7 s (from the page cache; a second time only if its ctime
moved), 96 process enumerations 2.8 s (per batch of 64: descriptors and mappings before the swaps
and after them, ~60 ms each, descriptors alone in between, ~5 ms), journal fsyncs 0.16 s, the rest
metadata digests (xattrs, ACL). Hashing to find duplicates, which a pass mostly spends its time on,
is unchanged. In the daemon flow (`bench/reflink-auto.sh default`, as in the table of the maintenance daemon
below; load 4 at the start): caught up 405 s after the last build (353 s / 455 s before), the
daemon's own CPU time 4 min 44 s (3 min 22 s before), 3,389 files replaced, none swapped back, no
conflict; the quarantine peaked at 4.2 GB, still held when the daemon caught up (`df`: +6.7 GB then
instead of +2.45 GB, until the grace period ends 10 minutes after each replacement). Builds,
binaries, `jj st` and `git status` afterwards as before. The replaced copies stay on disk for the grace period: here 5.7 GB for 10 minutes.

Since the maintenance daemon (below) the roots also include the warm builds
(`<home>/bases/*.warm`) and the user's own checkout (the jj workspace holding the repository, never its
`.jj` or `.git`), and the default minimum size is 4 KiB, APFS's block size (a smaller file can't
share less than one block).

**`--watch`** (`src/dedupwatch.rs`): an FSEvents stream (CoreServices through FFI, file-level
events, 0.5 s latency; no extra crate) on the aivs home and the workspace directory. Each path is
debounced by the quiet period, then the normal pass runs on that path's size group only, using an
in-memory index of candidates by size. An idle watcher costs nothing. Files skipped as open, busy or
not yet quiet are retried. New and removed workspaces are picked up. Dropped events
(`MustScanSubDirs`, `UserDropped`, `KernelDropped`) trigger a full rescan. It prints `idle` when it
has caught up. The maintenance daemon runs the same watcher in the background, so `--watch` is only
needed with the daemon turned off.

**Limits**

* The space is used twice until a pass runs: with the daemon, until the files have been quiet for
  the quiet period (and the workspace idle, see below).
* Writes in the window of a replacement: see **Safety** above (what is guaranteed, what remains).
* Busy detection is by working directory, so it covers `jj workspace run/shell` and agents started in
  the workspace. A process that works in a workspace from elsewhere is caught only by the open-file
  check.
* Small files (< `--min-size`, default 4 KiB) are skipped: they can't share less than a block.
* `bytes_reclaimed` is an estimate: it counts copies all of whose files were replaced. Blocks that
  are also shared with something outside the scan (the original checkout, or a file in another
  directory) are not freed.
* Extents that the filesystem can't report (data not yet allocated) count as unshared. That costs at
  most a redundant replacement, never a missed check.
* macOS only. On Linux (btrfs/XFS) the analogue is `FIDEDUPERANGE`, which the kernel verifies
  itself. It is not implemented here: the command explains this and points to `duperemove`.

**Measurements** (M3 Ultra, macOS 26, APFS, release build)

Two reflink workspaces of this repository, each running `cargo build` (debug profile):

| step | result |
|---|---|
| two `cargo build`s (60 s, 47 s) | +5.87 GB on disk (`df`); 2.84 GB `target/` each |
| `jj aivs dedup --dry-run`, cold (nothing cached) | 4,420 candidates, 4,012 hashed (5.89 GB) in **11.2 s**: 1,472 duplicates, ~1.38 GB reclaimable |
| `jj aivs dedup` (hashes cached by the dry run) | 1,472 files replaced in **1.95 s** wall; `df`: **1,316 MiB reclaimed** |
| re-run | 0 replaced, 0.29 s (0.1 s once the hash cache is warm) |
| `cargo build` in both workspaces afterwards | no-op (0.59 s, 0.33 s): mtimes kept |
| `jj st`, `git status` | unchanged |

Most of the remaining 1.4 GB per workspace differed by content, not just by layout: rustc embeds the
workspace's absolute path. Path-independent builds (next section) fix that: the same two builds now
dedup by 2.4 GB, and with dependency reuse (from a warm base) a workspace doesn't write the copy at all.

Test: `tests/reflink-dedup.sh` (39 checks), which passes on macOS. It covers two workspaces writing the
same 192 MiB artifact and 64 MiB tracked file; `df` reclaimed about 256 MiB; content, mode, mtime (cargo
style), owner, size and xattr unchanged; `jj st` and `git status` unchanged; `.jj` files and small files
untouched; quiet period skipped; dry run changes nothing; re-run is a no-op (nothing hashed); copy on
write after dedup; hard links kept; open file skipped; busy workspace used as source only; gc runs
dedup and `--no-dedup` skips it; `--min-size`; `--watch` dedups new duplicates and stops cleanly on
SIGINT; verify. `cargo test` adds 4 unit tests (metadata kept, re-run no-op, quiet/open skips, changed
and content-differs refusals, path exclusions).

### Path-independent cargo builds, dependency reuse

Without a stable path, every reflink workspace builds at its own absolute path, and rustc writes
that path into what it builds. Two workspaces compiling the same code wrote 2.9 GB each, and dedup
found only 1.3 GB of it identical.

**What differs, and why** (two workspaces, clean `cargo build` of this repository, debug profile,
rustc 1.100.1; 5,275 files, 2.98 GB per `target/`; compared file by file)

| outputs | identical / total | what differs |
|---|---|---|
| rlibs | 251 / 381 (902 MB differ) | 16 bytes, at 3 places in `lib.rmeta`: the crate hash (SVH). Cargo runs rustc in the workspace root, and the working directory is a tracked option that goes into the hash. Every dependent records its dependencies' hashes. The object code is identical |
| rmeta | 252 / 381 (129 MB differ) | same |
| proc-macro dylibs | 0 / 30 (96 MB) | `LC_ID_DYLIB`: ld's default install name is the absolute output path. The UUID and code signature follow from it |
| binaries | build scripts 47 / 52; `aivs` 0 / 2 (2 × 168 MB) | the debug map (`OSO`) names objects by absolute path. The incremental crate's objects also get a new random suffix per compile session |
| objects | 1,028 / 1,030 named the same; 256 (64 MB) named differently | names: the incremental session suffix. The 2 that differ are C objects from `cc` (mimalloc) |
| incremental cache | 0 / 279 (121 MB) | session directories and file names are random per session; 53 % of the content is identical |
| dep-info (`.d`) | 0 / 465 (2.5 MB) | absolute paths; almost all below dedup's minimum (16 KiB then, 4 KiB now) |
| `.fingerprint`, `-C metadata`, file names | identical | cargo hashes path packages relative to the workspace root |

**What works, and what doesn't**

| technique | result |
|---|---|
| `--remap-path-prefix=<ws>=.` | every rlib and rmeta byte-identical across workspaces (762 / 762). Rebuilt objects are identical by content |
| `--remap-path-scope=object` (keeps paths in diagnostics) | not enough: the crate hash still differs |
| `profile.*.trim-paths` | refused by cargo 1.100.1 ("not stabilized") |
| `RUSTFLAGS` / `build.rustflags` | changes every unit's fingerprint, so the first build in each workspace (cloned from a built base) recompiles everything |
| `build.rustc-wrapper` adding the flags | **not in cargo's fingerprint**: a fresh workspace's build stays a no-op (0 units) |
| ld `-oso_prefix <ws>/` | binaries of non-incremental crates byte-identical; lldb finds the objects when started in the workspace |
| `-install_name @rpath/<file>` for proc-macros | proc-macro dylibs byte-identical (30 / 30) |
| same output as a build in the main checkout (remap to its path) | impossible: a remapped build differs from an unremapped one even at the same path |
| incremental crates (workspace members, dev profile) | binaries never identical: rustc names the objects per session. `CARGO_INCREMENTAL=0` makes them identical but costs 4.0 s instead of 1.5–2.6 s per edit of the `aivs` crate. Incremental is kept |
| a relocatable incremental cache | not possible on stable rustc (phase 0: the remap is a tracked option, so the cache from another path is invalid) |

**Design** (`src/cargowrap.rs`)

* `jj aivs init` and every `jj workspace add` (reflink) write `<mnt>/.cargo/config.toml` with
  `build.rustc-wrapper = "<mnt>/.cargo/aivs-rustc"`. `<mnt>` is `<home>/workspaces`, by default
  `<repo-parent>/<repo-name>.aivs/workspaces` (`.jj/aivs/workspaces` in repositories set up before).
  Cargo reads `.cargo/config.toml` from every parent directory, so any cargo run in a workspace (by
  `jj workspace run`, an agent's shell or an IDE) uses it. The file is outside every workspace, so
  `jj st` and `git status` stay clean, and outside the main checkout, which builds as before. No
  tracked file, `~/.cargo/config.toml` or environment variable is changed. `aivs-rustc` is a shell
  script: it runs `aivs __aivs-rustc <mnt> <mode> rustc …`, or plain rustc if the aivs binary is
  gone. A `config.toml` that aivs didn't write is never overwritten.
* **Remap.** For a compile in workspace `<ws>`, the wrapper adds `--remap-path-prefix=<ws>=.`. When
  linking for Apple targets, it adds `-Wl,-oso_prefix,<ws>/`, and for proc-macros
  `-Wl,-install_name,@rpath/lib<crate><extra>.dylib`. The target is `.`, not the main checkout's
  path. Outputs can't match the main checkout's build anyway (see the table), and relative paths
  resolve to the workspace's *own* sources: lldb started in the workspace shows its files, never
  a different version in the main checkout. Elsewhere, set `settings set target.source-map . <ws>`.
  Diagnostics for the workspace's crates were relative already.
* **Reuse.** Remapped outputs no longer depend on the workspace. A dependency compiled in one
  place is therefore exactly what a workspace would compile from the same inputs. A unit
  qualifies when it is non-local (`--cap-lints`, source outside the workspace: registry and git
  dependencies), not incremental, in cargo's per-unit directory (`target/<profile>/build/<pkg>/<hash>/out`),
  without `-l` native libraries, and not linked with native search paths or linker arguments.
  * When the wrapper compiles such a unit, it records `.aivs-rustc-<crate><extra>.json` next to the
    outputs. It holds a key (BLAKE3 of the rustc path, every argument and the cwd, with the workspace
    path normalized, plus the environment variables cargo sets for rustc (`CARGO`, `CARGO_PKG_*`,
    `CARGO_MANIFEST_*`, `CARGO_CRATE_NAME`, `CARGO_BIN_*`, `CARGO_CFG_*`, `CARGO_FEATURE_*`,
    `CARGO_PRIMARY_PACKAGE`, `CARGO_TARGET_TMPDIR`, `CARGO_RUSTC_CURRENT_DIR`, `CARGO_ENCODED_RUSTFLAGS`,
    `OUT_DIR`) and the documented ones that change rustc's or the linker's output (`SDKROOT`,
    `*_DEPLOYMENT_TARGET`, `RUSTC_BOOTSTRAP`, `RUSTUP_TOOLCHAIN`, `RUST_TARGET_PATH`, `LIBRARY_PATH`,
    `AIVS_RUSTC_WRAPPER`), and the content of the target specification: a `--target <spec>.json`, or a
    `<name>.json` that rustc would find on `RUST_TARGET_PATH`. Cargo's own settings (`CARGO_TERM_*`,
    `CARGO_NET_*`, `CARGO_HTTP_*`, registry tokens, `CARGO_HOME`) are not in the key: they never reach
    the compile, and agents with different ones still share units. It also holds the BLAKE3 of every input: each file in the dep-info (sources,
    `include!`/`include_bytes!` and generated `OUT_DIR` files), the crate root, every `--extern`
    crate, and for linking units (proc macros, build scripts) every crate file in the per-unit
    `-L dependency=` directories, which are the transitive dependencies the linker can pull code
    from. It also holds the values of the `env!`/`option_env!` variables, the outputs (name, size,
    mtime), the dep-info itself with the workspace path replaced by a placeholder, rustc's
    stderr, and, for a crate with a build script, a hash of every file in the build script's
    `OUT_DIR` (names and contents, the workspace path normalized). The outputs are the notified artifacts plus this unit's own object files. Any other new
    file in the directory means nothing is recorded. If native search paths were present, it is
    recorded only when the rlib holds nothing but rustc's own members (no bundled static library).
  * **Nothing is recorded** when an output (other than the dep-info) contains the workspace path,
    in any spelling: as cargo passed it, canonical, and with or without macOS's `/private`. That is a
    crate that embeds a path the remap doesn't cover: `env!("OUT_DIR")`, a `cargo:rustc-env`
    variable naming a file in `OUT_DIR`, a path a build script wrote into generated code. Reusing
    such a unit would make the other workspace's binary use this workspace's files, and fail once
    this workspace is gone. Nothing is recorded either when the crate root, an `--extern` crate or a
    linked transitive crate changed while rustc ran (hashed before and after), or any input's mtime
    is newer than the compile's start.
  * Before compiling a unit, the wrapper looks for the same directory in the **donors** (below). A
    donor is used only if the key matches, the env-deps have the same values (only `OUT_DIR`, which
    names the unit's own directory, is compared with the workspace path normalized; it can only
    reach the outputs by being embedded, which the record check refuses), every recorded input hashes
    the same in *this* workspace now, the build script's whole `OUT_DIR` hashes the same (when the
    build script ran differently here, for example with another environment variable, it may have
    written files that no dep-info names and a proc macro reads), every output name is a plain file name (no `/`, `..`, NUL,
    `.aivs-tmp*`), and the donor's outputs still have the recorded size and mtime before and after
    cloning. Then the outputs are cloned (APFS: no space), the dep-info is written from the record
    with this workspace's path (so cargo's next build is a no-op, whatever workspace or base the donor
    was made from), all outputs are touched (as a compile would) and rustc's stderr is replayed
    (artifact notifications keep cargo's pipelining working). Any mismatch, or any error, means rustc
    runs as usual.
  * Workspace members (incremental, edited by the agent) are never reused, and build-script *runs*
    aren't either (cargo runs them, not rustc).
* **Trust: who may be a donor.** A record and its outputs were written by whoever ran that build.
  The checks above compare a donor's record with the donor's own files and this workspace's inputs;
  they can't tell whether the donor's outputs came from those inputs. An agent could compile other
  code into its own unit directory and write a matching record, and every workspace reusing from it
  would run that code (at build time, too, for build scripts and proc macros). So by default only
  **trusted donors** are used:
  * A base is trusted when the user made it from their own checkout: `jj aivs init` (the checkout it
    runs in, never an aivs workspace) or `jj aivs import --trust <dir>`. Only `init` trusts
    implicitly; `import` without `--trust` makes an untrusted base. Both refuse trust for a directory
    in an aivs workspace or an aivs home: every directory above it is compared by device and inode
    (not by path) with this repository's workspace directory and home, and checked for the marks of
    any aivs workspace, workspace directory or home. So an alias such as the firmlink
    `/System/Volumes/Data/<path>`, a symlink or another letter case doesn't make an agent workspace
    look like the user's checkout. The base's metadata (`<home>/bases/<name>.base`, `"trusted": true`)
    records that, and only these commands set it. `jj aivs snapshot <ws>`, `jj workspace add --from` and bases made
    by an older aivs are untrusted.
  * `jj aivs warm [--base <name>] [--tests] [-- <cargo args>]` (or `jj aivs init --warm`) gives a
    trusted base its dependency builds. The maintenance daemon (below) does this by itself whenever a
    trusted base with a `Cargo.toml` has no warm build or a stale one; the command is for doing it by
    hand (or with other cargo arguments, which the daemon then keeps). It clones the base's files to `<home>/tmp/warm-<pid>/<name>`
    (without `target/`), runs `cargo build` (with `--tests` also `cargo test --no-run`) there through
    the wrapper, and keeps the unit directories that hold a record in `<home>/bases/<name>.warm/`,
    replacing the previous ones atomically. Its outputs always go to that clone's `target/`
    (`--config build.target-dir/build-dir`, which win over a `build.target-dir` in the user's cargo
    config). A warm build that records no unit (no registry or git dependencies, or outputs sent
    elsewhere) fails and keeps the previous one. Warms of one home are serialized
    (`<home>/warm.lock`), and each removes the temporary trees of warms that were killed
    (`warm-<pid>` whose process is gone). Run it again after the base changes, or to add a profile
    (`-- --release`). The default base is `aivs.default-base`, else `main`. It refuses an untrusted
    base; `--trust` marks it trusted first, for a base you vouch for (warming runs its build scripts
    and proc macros as you). Run it in the environment the agents build in: the `CARGO_*` variables are
    part of the key. `jj aivs base list` shows `trusted` and `warm`; `jj aivs base rm` removes the
    warm builds too.
  * Donors: the warm builds of trusted bases, after checking each base's metadata. Agents can't
    write them: they are in `<home>/bases`, outside every workspace (the wrapper uses no trusted
    donor if `<home>/bases` is inside `<mnt>` or the workspace). This assumes that agents are confined
    to their workspace (they can't write `<home>`, or run `jj aivs warm`/`init`/`import` as the user
    outside the sandbox), and that the toolchain and `$CARGO_HOME` (registry sources, git checkouts)
    are not writable by them; cargo itself trusts those too.
  * `aivs.cargo.reuse-from-workspaces = true` (opt-in) also makes every other workspace and every base
    tree (`<home>/bases/*.tree`) a donor, as before this change. Use it only where **every workspace
    must trust every other one** (one agent, or agents whose code you would run anyway): a planted
    unit is reused (`tests/reflink-cargo.sh` checks that it is, with the setting, and isn't without).
    An untrusted donor's stderr is not replayed as it is: only its artifact notifications for the
    unit's own outputs, re-encoded (no escape sequences reach the terminal).
  * Remapping is on regardless, so dedup shares remapped outputs between workspaces either way.
* Settings: `aivs.cargo.remap-paths` (default true; false removes `<mnt>/.cargo`),
  `aivs.cargo.reuse` (default true) and `aivs.cargo.reuse-from-workspaces` (default false). They take
  effect at the next `jj workspace add` (the wrapper script is shared by all workspaces).
  `AIVS_RUSTC_WRAPPER=sccache` chains another wrapper. `AIVS_RUSTC_DEBUG=1` logs each reuse and record
  decision to stderr (`AIVS_RUSTC_DEBUG=key` also writes each unit's key material next to it, with
  secret-looking values redacted). An environment `RUSTC_WRAPPER` takes precedence over aivs'
  wrapper, and so does a **repository** `.cargo/config.toml` that sets `build.rustc-wrapper`: every
  workspace gets a copy of it, and cargo prefers the config nearest to the build. Then aivs' wrapper
  does not run in the workspaces at all (builds are path-dependent, dedup can't share their outputs,
  nothing is reused). Conversely aivs' config replaces a `build.rustc-wrapper` from
  `~/.cargo/config.toml` (or a config above the workspaces that isn't part of the base) in the
  workspaces. `jj aivs init` and `jj workspace add` warn about each case (for a repository config:
  that aivs' wrapper does not run) and suggest `AIVS_RUSTC_WRAPPER`, which aivs runs for every compile.

**Measurements with trusted donors** (same machine and benchmark, `bench/reflink-cargo.sh clean
<mode>`, this repository at `7dbe92f`, debug profile; load average 8–14 from other jobs). The machine
was slower than for the tables below (a clean build took 80 s instead of 45 s), so compare within a
table. *default* = no warm base (nothing trusted to reuse: like *remap*); *warm* = `jj aivs warm`
once after `init`, before the workspaces; *workspaces* = `aivs.cargo.reuse-from-workspaces = true`
(the default before this change):

| | off | default | warm (default + `jj aivs warm`) | workspaces (opt-in) |
|---|---|---|---|---|
| `jj aivs warm` (once per base state) | – | – | 74.2 s, 2.4 GB in `main.warm` | – |
| a1 build | 79.7 s | 82.6 s | **61.5 s** | 79.1 s |
| a2 build | 79.0 s | 79.9 s | **62.4 s** | 59.1 s |
| disk added by a1 / a2 (`df`) | 2,691 / 1,994 MiB | 2,727 / 2,731 MiB | **346 / 298 MiB** | 2,696 / 848 MiB |
| `jj aivs dedup` | 1,472 files, 1,210 MiB | 1,762 files, 2,397 MiB | 13 files, 8 MiB | 13 files, 13 MiB |
| rebuild afterwards, binary, `jj st`, `git status` | no-op, runs, clean | no-op, runs, clean | no-op, runs, clean | no-op, runs, clean |

With a warm base, *every* workspace's first build reuses the dependencies (a1 too, not only the
second workspace), and none of them writes its own copy. All 458 dependency units of this
repository were reused (`AIVS_RUSTC_DEBUG=1`: none refused by the path check; their reuse checks
took 4 s in total). The binary of the build before this change, run in the same conditions with
its all-donor reuse, took 93 s for a1 and 69.6 s for a2.

What the remaining 60 s are: the `aivs` crate itself (27 s, incremental, as before) and running
the build scripts. On this machine macOS spends about 0.5 s on the first run of any new executable
file (a clone or a copy alike; the next run takes 3 ms), and a workspace runs about 55 build scripts
(cargo's `--timings` showed each build-script run taking about 18 s at once). A reused build script
is a new file in each workspace, so this cost stays. The earlier measurements below (a2 23.0 s with
reuse from workspaces) were taken on a less busy day, when a clean build took 43–48 s.

**Earlier measurements** (M3 Ultra, macOS 26, APFS; `bench/reflink-cargo.sh`, this repository at `7dbe92f`,
debug profile; *off* = `aivs.cargo.remap-paths=false`, the behavior before remapping;
*remap* = `aivs.cargo.reuse=false`; *reuse* = reuse from every workspace, the default before trusted
donors, now `aivs.cargo.reuse-from-workspaces = true`. Other jobs shared the machine (load 10–20), so times vary by
about ±10 %, and `df` by a few hundred MB.)

Two workspaces with no `target/` in the base, `cargo build` in a1 then a2, then `jj aivs dedup`:

| | off | remap | reuse (from workspaces) |
|---|---|---|---|
| a1 build | 48.0 s | 40.4 s | 42.9 s |
| a2 build | 44.7 s | 38.8 s | **23.0 s** |
| disk added by a2 (`df`) | 2,910 MiB | 2,704 MiB | **303 MiB** |
| `jj aivs dedup` | 1,472 files, 1,288 MiB reclaimed (44 % of a2's) | 1,762 files, **2,425 MiB** (90 %) | 13 files, 15 MiB (nothing left to do) |
| after dedup, a2 costs | 1,622 MiB | 279 MiB | 288 MiB |
| rebuild afterwards, `jj st`, `git status` | no-op, clean | no-op, clean | no-op, clean |

What dedup can't share after remapping (per workspace): the `aivs` binary (168 MB, the incremental
crate's binary; its two copies within a workspace do dedup), about 57 MB of incremental cache, and
files below 16 KiB (the minimum then). By content, 86.6 % of `target/` is identical between the workspaces, against
1.38 of 2.98 GB before.

The base's `target/` built in the main checkout (42–48 s); then both workspaces make the same
dependency change (a `serde_json` feature: 5 packages, including jj-lib and jj-cli) and one edit of
the `aivs` crate:

| | off | remap | reuse (from workspaces) |
|---|---|---|---|
| first build in a1, a2 (cloned `target/`) | no-op (1.7 s, 1.5 s) | no-op (2.0 s, 1.6 s) | no-op (1.9 s, 1.7 s) |
| dependency change, a1 | 28.1 s | 27.8 s | 26.8 s |
| dependency change, a2 | 31.6 s | 27.4 s | **12.9 s** |
| disk added by a2's dependency change (`df`) | 299 MiB | 786 MiB | **276 MiB** |
| first member edit, a1 / a2 | 5.2 s / 3.7 s | 4.0 s / 2.8 s | 4.0 s / 3.0 s |
| `jj aivs dedup` afterwards | 234 MB (estimate) | 529 MB | 0.5 MB |

What remains in a2's dependency change with reuse is the `aivs` crate itself: incremental, and its
first compile in a workspace can't use the cache from the base's path. The `df` numbers for a2 in
the *off* run are too low (outside activity); the dedup estimate shows what was duplicated.

Correctness: `tests/reflink-cargo.sh` (102 checks, passes on macOS; `AIVS_BIN=<binary>` runs it
against another build: 27 of the checks fail with the binary before the trust model, `eb450ba`)
uses a synthetic project with two `file://` git dependencies. `dep` has a build script that writes
code into `OUT_DIR` and an `option_env!`. `odep` embeds its workspace's paths: `env!("OUT_DIR")`,
and a `cargo:rustc-env` path to a file in `OUT_DIR` that it reads at run time. It checks:
* the config is written outside the workspaces; `jj st` and `git status` are clean in the main
  checkout and the workspaces; the base made by `init` is trusted;
* `odep` is never recorded (in a workspace or a warm base), and every workspace's binary names its
  own `OUT_DIR` and reads its file, also after the workspace that compiled first is forgotten;
* by default a2 doesn't reuse a1's units (untrusted), and the outputs are byte-identical anyway and
  contain no workspace path; debug info and the debug map are relative; records hold the dep-info
  normalized;
* with `aivs.cargo.reuse-from-workspaces`: a3 reuses, gives the same output, rebuilds as a no-op;
  a changed env-dep, a changed generated `OUT_DIR` file, and a donor output changed after it was
  recorded each make the wrapper compile instead (the outputs show the new values);
* trust: a workspace plants a unit (outputs built with `DEP_MODE=fancy`, under a genuine record of
  the plain build). By default another workspace doesn't reuse it and prints `plain`; a snapshot of
  that workspace is an untrusted base, which `jj aivs warm` refuses and which is no donor either;
  with the opt-in the planted unit *is* reused (`fancy`), which is what the opt-in means. A record
  with an output named `../escape` is rejected;
* reuse from a base snapshotted from a workspace that was then forgotten: the dep-info names the
  reuser's files, and the next two builds are no-ops (before, they rebuilt every time);
* `jj aivs warm`: the warm base holds the `dep` unit, not `odep`; a new workspace reuses from it
  (`(trusted)` in the log, nothing from workspaces), prints `plain` (not the planted unit),
  is byte-identical, builds again as a no-op and passes `cargo test`; warming again reuses the
  previous warm build; `jj aivs base rm` removes it;
* warnings for `RUSTC_WRAPPER` and for `build.rustc-wrapper` in `$CARGO_HOME/config.toml`, none
  otherwise; a repository whose own `.cargo/config.toml` sets `rustc-wrapper` gets the warning that
  aivs' wrapper does not run in its workspaces (and its workspace build is indeed path-dependent);
* trust of imports: `import` without `--trust` is untrusted; `import --trust` of an agent workspace
  is refused also when it is named through the firmlink `/System/Volumes/Data/...` or a symlink;
* warm: a `build.target-dir` in `$CARGO_HOME/config.toml` doesn't divert it; a warm that records
  nothing fails and keeps the previous warm build (and a repository without dependencies gets
  none); a killed warm's `tmp/warm-<pid>` is removed by the next one;
* `CARGO_TERM_COLOR`, `CARGO_NET_RETRY`, `CARGO_HTTP_TIMEOUT` and a registry token in the environment
  don't prevent reuse, and the token doesn't appear in an `AIVS_RUSTC_DEBUG=key` dump;
* a build script that reran with `DEP_EXTRA` (a file in `OUT_DIR` that no dep-info names) prevents
  reuse; back in the base state the unit is reused again;
* a member edit rebuilds only in its workspace;
* `reuse=false` keeps identical bytes, `remap-paths=false` removes the config (path-dependent
  again), and the script runs plain rustc without aivs.

`tests/reflink-backend.sh` (32) and `tests/reflink-dedup.sh` (39) still pass. `cargo test`: 30,
including the wrapper's unit tests (argument and dep-info parsing, path normalization and
spellings, `ar` member names, config install/remove, setting round-trip, output names, no ld64
arguments with a custom linker, `rustc-wrapper` in cargo configs, untrusted stderr filtering).

Concurrency: `tests/reflink-cargo-concurrent.sh` builds many workspaces at once. Its project uses
vendored crates.io dependencies (serde with derive, serde_json, itoa, memchr; made once with
`cargo vendor --offline`) and two `file://` git crates (`dep`, with a build script, an
`option_env!`, a feature and a v2 branch; `mid`, which depends on it; `odep`, which embeds its
`OUT_DIR` and must never be reused: every binary checks that `odep`'s `OUT_DIR` is in its own
workspace and its file readable). The reference is a second
repository with `aivs.cargo.reuse=false`, one workspace for each of the 6 dependency states: base,
a feature, another version (git branch), a `[patch]` path dependency, an `option_env!` variable,
and a build-script variable. Each scenario runs `ITER` rounds with `NWS` workspaces (default 2 × 6,
about 4 min; `STRESS=1`: 5 × 8):
1. clean `cargo build` in all workspaces at once;
2. the workspaces in different dependency states at once, rotating every round;
3. a donor cleans and rebuilds (`cargo clean -p`, other states) while another donor is
   `jj workspace forget`-ten during the builds;
4. `cargo build`, `cargo test --no-run` and `cargo check` at once in one workspace;
5. `jj aivs dedup` in a loop plus `dedup --watch` during the builds;
6. builds interrupted with SIGINT to the process group (Ctrl-C) at random moments, then rebuilt;
7. the default trust: `jj aivs warm`, then new workspaces in rotating states build at once while
   the base is warmed again (its warm build replaced under them). A workspace that built two
   states stays around; nothing may be reused from it, only from the warm base.

Scenarios 1–6 run with `aivs.cargo.reuse-from-workspaces = true` (they test reuse between
workspaces under concurrency).

After each round, every workspace's binary must print the expected line for *its* state; every
dependency rlib, rmeta and dylib must be byte-identical to the reference for that state; a rebuild
must be a no-op; and `cargo test` must pass. At the end, every record and `dedup-index.json` must
parse, list outputs with the recorded size and mtime, and no temporary files may be left. The
`AIVS_RUSTC_DEBUG` logs must show reuse in every scenario, so a pass can't come from compiling
everything. Scenario 6 found that an interrupted reuse left `.aivs-tmp.*` files behind. Now the
wrapper removes its own leftovers from the unit's directory before running the unit (cargo's build
lock means no other wrapper is working there). It also removes the unit's own record before
replacing its outputs. Results: default 95/95 in 217 s; stress 203/203 in 840 s, with about 160
units reused per round of 8 builds (load average 25–37 from other jobs on a 28-core machine). With
`odep` and scenario 7: default 114/114 in 413 s (load 13–21), 116 units reused from the warm base
per round of 6 builds, none from a workspace; `odep` was refused 247 times ("contains the
workspace path"), and was never reused.

**Limits**

* Rust/cargo only. `tsbuildinfo`, `node_modules/.cache` and other tools that record absolute paths
  are unchanged (the same approach would need a per-tool hook).
* C/C++ built by build scripts (`cc`) is not remapped (0.6 MB here), and build-script runs are not
  reused.
* Reuse needs cargo's per-unit layout (`build/<pkg>/<hash>/out`, the default in cargo 1.100).
  Older layouts get the remap only.
* Incremental crates: their binaries and incremental caches differ per workspace, and the first edit
  in a new workspace recompiles each edited crate in full (as before).
* Debuggers: paths in debug info are relative to the workspace root (start lldb there, or set a
  source map). Panic messages name workspace crates' files relative (as before) and dependencies by
  their registry path.
* Keys include the variables cargo sets for rustc and the few that change rustc's output (above), not
  cargo's own settings. `cargo build -p <dep>` doesn't share that dependency (cargo sets
  `CARGO_PRIMARY_PACKAGE`).
* A reused unit's files are clones of the donor's. Deleting or rebuilding the donor doesn't affect
  them.
* By default only warm bases are donors, so dependency builds are shared only for the dependency
  state of a warmed base (and the profiles and commands it was warmed with). A dependency change
  made in a workspace compiles in each workspace that makes it, as without reuse, unless
  `aivs.cargo.reuse-from-workspaces` is on.
* Residual risks of a reuse that was checked: a proc macro that reads environment variables, or
  files outside the build script's `OUT_DIR`, that it doesn't declare (not in the dep-info) can
  produce different outputs from the same recorded inputs. Cargo, in one workspace, recompiles such a
  crate when its build script reran (and a build script reruns when a `rerun-if-*` input changed);
  across workspaces aivs compares the whole `OUT_DIR` instead, so files a build script wrote there
  are covered, but an undeclared read elsewhere (or of an environment variable no `env!` names) is
  not. A build script that reads undeclared inputs is not rerun by cargo either.
  A crate whose output depends on the *length* of its `OUT_DIR` (`env!("OUT_DIR").len()`) without
  embedding it is not caught by the path check. Trusted donors rely on agents not being able to
  write `<home>`, the toolchain or `$CARGO_HOME` (see Trust above).
* Linux: the wrapper works for the reflink backend (btrfs/XFS), minus the Apple link arguments; not
  run there. The FUSE backend (stable path `<mnt>/ws`) doesn't need it and is unchanged.

### Maintenance daemon: dedup and warm without commands

With the reflink backend nothing serves the workspaces, so before this nothing shared the blocks of
files written after a workspace was created unless someone ran `jj aivs dedup`, and a workspace
reused dependency builds only after someone ran `jj aivs warm`. Now the default on macOS needs only
`jj aivs init` and `jj workspace add`: a maintenance daemon (`src/maint.rs`) does both in the
background.

**Lifetime.** Every jj command in a repository with `aivs.backend = "reflink"` (and `jj aivs init`)
makes sure that exactly one daemon runs for the aivs home, the same way as the FUSE daemon: one
non-blocking `flock` on `<home>/maint.lock` tells whether one runs (the cost per command), starters
serialize on `<home>/maint-start.lock` and check again, and a daemon that finds the lock held exits
at once. A command whose settings (`aivs.auto.*`, `aivs.dedup.*`) or aivs binary differ from the
running daemon's replaces it; with `aivs.auto.dedup = false` and `aivs.auto.warm = false`, or
`aivs.enabled = false`, it stops it (and no command starts one while that holds; the daemon does
not re-read the settings itself, so `jj config set` alone doesn't stop it, the next command does).
The daemon runs outside the command (below; cwd `/`, so it never makes a workspace look busy), stops on
SIGTERM/SIGINT and by itself once the aivs home or the repository is gone or being deleted, and
the next command starts it again after a crash or a reboot.

**Started by launchd** (`src/launchd.rs`). The daemon used to be a child of the jj command that started
it. `setsid` doesn't take it out of that command's process tree, nor clear its environment, so an agent
harness that kills everything its session started (by a record of the process tree, or by a marker in
the environment) killed the daemon all sessions share, and the next one had to scan everything again.
Now launchd is its parent from the start:

* *Domain:* always `user/<uid>`. It exists in desktop, ssh and background sessions (`gui/<uid>` only
  while the user is logged in at the screen), so one home never gets jobs in two domains. No root.
* *Label:* `io.github.dobig.aivs-maint.<hash>`, the hash of the home's canonical path. `maint.json`
  (`launchd`) and the "started" line in `maint.log` name the job.
* *Lifecycle:* the command that holds `maint-start.lock` writes `<home>/maint.plist` (mode 0600), runs
  `launchctl bootstrap` and deletes the file. `RunAtLoad`, no `KeepAlive`, nothing in
  `~/Library/LaunchAgents`, so nothing starts at login. A daemon that exits removes its own job
  (`launchctl bootout`) while it still holds `maint.lock`, so it can't hit a successor's. One killed with
  SIGKILL leaves a dead label, which the next start for that home replaces; if the home was deleted, the
  next daemon to start for any home removes it.
* *Environment:* an allowlist (`launchd.rs` `allowed`): `HOME`, `USER`, `PATH`, `TMPDIR`, locale; the
  settings of cargo, rustc, rustup, the C toolchain and common build scripts, among them all that are
  in the reuse key; proxies; `AIVS_RUSTC_*` and `AIVS_DEDUP_*`. Names that look like secrets and URLs
  with a password are left out even then. A variable outside the list that a crate reads with
  `option_env!` is compared as before: if it differs, that unit is compiled, not reused. The caller's
  `SSH_AUTH_SOCK` is not passed: a private git dependency that isn't in `$CARGO_HOME` yet may fail to
  download in a warm build, until a build of yours has fetched it.
* *Limits:* the caller's open-files limit and umask are kept (launchd's default is 256 files).
  `ProcessType` is `Interactive`, meaning no limits of launchd's own; the daemon then enters the
  background band itself, exactly as before (**Priority** below).
* *Fallback:* if launchd refuses or is missing, or the job exits at once or isn't up within 10 s, the
  command removes the job, spawns the daemon itself (`setsid`, same environment) and writes
  `launchd did not start the maintenance daemon (<why>)` to `maint.log`. The job checks first that it may
  read the home and the repository, since macOS privacy protection (`~/Documents`, external disks) can
  refuse launchd's child what the terminal may read.

A start costs a command about 60-80 ms either way; `launchctl` takes 5-10 ms of it. Commands that find
the daemon running don't call it. `tests/reflink-launchd.sh` checks all this, with
`tests/agent_session.py` in the harness's role. The trash helper is still a child of the command: if it
is killed, the daemon starts it again within a minute.

**Deletion.** `rm -rf` of the repository and its home while the daemon runs must work the first
time, so the daemon never adds an entry to a directory being emptied (`rm` would fail with
"Directory not empty"). At start it records sentinels that live as long as the home and the
repository: the home's `.aivs-home` marker, its own `maint.lock`, `maint.log` and `maint.json`, the
home and the workspace directory, the repository and its `op_heads`, `op_store` and `store`, and the
checkout's `.jj` and `.jj/working_copy` (`dedup::set_daemon_sentinels`; only those that existed).
Before every file or directory it creates (the status file, `dedup.lock`, the hash cache, the
quarantine directory, journal and each clone in it, `<home>/bases`, a warm's log and lock, starting
the trash helper) it checks all of them afresh (`dedup::daemon_may_write`, a dozen `lstat`s); once
one is missing it creates nothing more, not even its final status, and exits (the main loop checks
every turn, at most 500 ms apart; passes check `dedup::interrupted`). It never creates a missing
parent directory. What remains: the microseconds between that check and the create, and the time
`rm` spends before it unlinks the first sentinel (it deletes in directory order, so a workspace or
base that comes before every sentinel of the home is deleted first; the repository's sentinels cover
the other order). A warm build that is running when the deletion starts is killed within 500 ms;
cargo may write in that time. `tests/reflink-rmrf.sh` (20 rounds by default: init, add, writes, `rm
-rf` of the parent at a random moment) failed 3 of 20 rounds before and passed 40 of 40 after. Under
heavy load it still failed now and then, because the check came before a slow, throttled write; the
daemon now checks again before the rename that adds the entry. `jj aivs status` and `jj workspace list --aivs` show it; `<home>/maint.json` holds its
state for scripts (`caught_up`, `pending`, `retry`, `blocked`, totals, warm state per base,
`quarantine_files`/`quarantine_bytes`/`quarantine_conflicts`; `caught_up` is not reported in the
1.5 s after a warm build finishes, before its files reach the watcher), and
`<home>/maint.log` its log (cargo's output of a warm in `<home>/warm-<base>.log`).

**Priority.** The daemon puts itself in the Darwin background band (`setpriority(PRIO_DARWIN_PROCESS,
0, PRIO_DARWIN_BG)`, what `taskpolicy -b` does: lowest CPU priority, efficiency cores, throttled
disk I/O) plus `nice 19` and `setiopolicy_np(IOPOL_THROTTLE)`. The cargo build of a warm inherits
that (its rustc processes run in the background band too), runs in its own process group, and is
**paused** (SIGSTOP) while a build tool (`cargo`, `rustc`, a linker or C compiler, a build script)
runs with its working directory in a workspace or the checkout, or while files there change; it
continues (SIGCONT) when they have been quiet for 5 s. So a warm uses only idle time. A pause lasts
at most 10 s, then the warm build runs for at least 3 s: a paused cargo can hold a lock (cargo's
package cache) that the very builds it yields to wait for, which deadlocked a test run once. (Pausing on
file activity alone was not enough: a long single-crate compile writes nothing for tens of seconds.)

**Memory.** It follows the number of files, not time or the number of changes: per candidate file the
index keeps the path (once), size and inode, and the hash cache one fixed-size entry. Before, the
index kept every path twice and the cache two strings per hash; and the hashes of removed files and
workspaces, and the sizes of files that had changed, stayed until a later hourly rescan. Two daemons
side by side on a copy of the same synthetic repository (300,000 files of 4–5.6 KB in 5 roots, paths
of about 175 bytes, every file hashed; macOS 26, M3 Ultra; `vmmap --summary`):

| | before | now |
|---|---|---|
| live heap | 245.8 MB, 1,243,586 allocations | **157.2 MB, 342,085 allocations** |
| physical footprint, peak | 469.9 MB | **201.3 MB** |
| three full rescans (without the walk) | 69.2 / 109.7 / 61.7 s | 69.2 / 109.7 / 62.4 s |
| one-shot dry-run pass with the walk, all hashes cached (median of 5, foreground) | 10.1 s, 10.0 s CPU | 10.7 s, 9.6 s CPU (within the noise) |
| CPU time, start to third rescan | 280.9 s | 274.3 s |
| allocations left per 10,000-file workspace added and forgotten | about 30,000 | 0 |

The peak was the rescan building a second index beside the first. RSS says little here: macOS
compresses and swaps out an idle daemon. `malloc_zone_pressure_relief` after each pass returned
nothing (0 bytes in 22 calls), so it is not used. `tests/reflink-memory.sh` counts live allocations
over rounds of adding and forgetting a workspace and of creating, growing and deleting files.

**Dedup** (`aivs.auto.dedup`, default on): the watcher of `jj aivs dedup --watch` over the bases,
the warm builds, the workspaces and the user's checkout, with every safety check of a dedup pass
(above: quiet period, byte comparison, metadata copied and checked, atomic swap, open files, hard
links, flags, `.jj`/`.git` never touched). A full pass at the start, then each changed file once it
has been quiet for `aivs.dedup.quiet-period` (30 s), a full rescan when FSEvents drops events and
every `aivs.auto.rescan-interval` (1 h). A root that appears (a new workspace, a warm build renamed
into place) is deduplicated as a whole. One difference from a manual pass: a workspace (or the
checkout) where some process has its working directory is not "busy" once no file in it changed for
the quiet period, so an agent idling in its shell, or the user's terminal in the checkout, doesn't
keep it at two copies forever; while files change there, it stays busy (its files only serve as
sources). `jj aivs dedup` still works next to the daemon: passes are serialized by
`<home>/dedup.lock`, and it says when it waits for the daemon's pass.

**Warm** (`aivs.auto.warm`, default on; needs `aivs.cargo.reuse`): every trusted base with a
`Cargo.toml` is warmed (as `jj aivs warm`, same trust rules, same command it was last warmed with)
when its warm build is missing or was made from other inputs: the base itself (re-imported), its
`Cargo.toml`, `Cargo.lock`, `rust-toolchain{,.toml}` and `.cargo/config{,.toml}`, `rustc -vV` in the
base (so a toolchain update, checked every 10 min), and the wrapper's key version. The inputs are
recorded in `<warm dir>/.aivs-warm.json` (also by a manual `jj aivs warm`). A failed warm is retried
when the inputs change, or after an hour. Builds started before a warm finishes compile as usual;
their dependency outputs are byte-identical to the warm build's (remapped), so dedup then shares
them. Untrusted bases are never warmed.

Since the field fixes a base needs no root `Cargo.toml`: the warm builds every Cargo project of the
base (`cargowrap::cargo_roots`): the root one, else the shallowest directories with a `Cargo.toml`
at most 4 levels down, never in `node_modules`, `target` or hidden directories, never below another
project, at most 8 (a pnpm monorepo's `native/resource-monitor`). Each is built in place in the warm
tree with its own `target/`, and its recorded units are kept at the same relative path
(`<home>/bases/<base>.warm/native/resource-monitor/target/...`), which is where a workspace's build
of that crate looks for them. A nested project that fails to build doesn't stop the others; the
inputs (`Cargo.toml`, `Cargo.lock`, toolchain files, `.cargo/config`) of every project are part of
the warm's inputs. `tests/reflink-cargo.sh` (nested crate section) checks that a workspace build of
the nested crate reuses its dependency from the warm base.

**What is guaranteed, and what is not**

* Identical files of at least 4 KiB in the checkout, the bases, the warm builds and the workspaces
  end up stored once, after they have been unchanged for the quiet period and their workspace is
  not being written to (and, for a file the daemon missed, at the latest at the hourly rescan).
  `tests/reflink-auto.sh` checks this with an independent F_LOG2PHYS_EXT scan.
* Never shared: files below 4 KiB, files with several hard links (cargo hard-links the binaries of
  workspace crates; rustc hard-links incremental work products), files open in a process when a pass
  looks, `.jj` and `.git`, compressed/immutable/append-only files. Content that differs is not shared
  either: the incremental caches and binaries of workspace crates differ per workspace (see the
  limits of path-independent builds).
* Residual risks are those of dedup (above, **Safety**: conflicts kept when a file is written
  through an old descriptor and through its path within ~0.1 s of its replacement; processes that
  can't be inspected and write after the grace period) and of reuse (a proc macro reading
  undeclared inputs). The daemon adds no new kind: it runs the same passes, more often, and sweeps
  the quarantine every 2 s while it has entries.
* Linux: no daemon (dedup is macOS-only; the FUSE backend is unchanged).

**Test** (`tests/reflink-auto.sh`, 30 checks; quiet period 2 s, nothing else configured): a project
with two git dependencies, built in the main checkout; then only `jj aivs init`, `jj workspace add`
×3, `cargo build` (two workspaces at once with the same dependency change and edit, one from
`cargo clean`) and `jj st`. Once `maint.json` says caught up: the base was warmed automatically, the
daemon replaced duplicates, every group of identical files (>= 4 KiB) across checkout, bases, warm
build and workspaces shares one extent list (checked by `tests/shared_blocks.py` with
`F_LOG2PHYS_EXT`, not by aivs), `jj st` and `git status` are unchanged, every rebuild is a no-op and
the binaries print what they should, the main checkout's files are unchanged, and a new workspace
reuses the warm build. Also: background priority (nice 19, background band), `jj aivs dedup` next to
the daemon has nothing left to replace, a `kill -9`ed daemon is replaced by the next `jj st`, 8
concurrent `jj st` with the daemon stopped start exactly one, `aivs.auto.dedup/warm = false` stop it
and nothing starts it again, dedup-only, a settings change restarts it, and it stops when the
repository is moved away. `tests/reflink-dedup.sh` now waits for the watcher's own `watching` and
`idle` messages instead of fixed sleeps (its `--watch` checks failed under load before), and checks
that a root renamed into place is deduplicated.

**Measurements** (M3 Ultra, 28 cores, macOS 26, APFS; `bench/reflink-auto.sh <mode>`, this
repository at `7dbe92f`, debug profile; other jobs shared the machine: load average 3–8 at the start
of each run, up to 26 while a warm build ran, and other processes wrote to the volume, so `df` deltas
are ±0.5 GB and times ±10 s; two rounds per mode). The main checkout's `target/` is built; then
`jj aivs init`, `jj workspace add` a1 a2 a3, and: B, `cargo build` in all three at once (a no-op: 1.0–
1.3 s each); C, at once, a1 and a2 make the same dependency change (a `serde_json` feature: 5
packages including jj-lib and jj-cli) while a3 runs `cargo clean` and builds from scratch; D, one
edit of the `aivs` crate in each (1.3–2.0 s). *default* = nothing configured; *daemon off* =
`aivs.auto.dedup = aivs.auto.warm = false` (the behaviour before the daemon).

| | default (daemon) | daemon off |
|---|---|---|
| C: a3 from clean / a1, a2 dependency change (at once) | 43.9 / 51.0 s; 39.4 / 44.0 s | 38.0 / 44.5 s; 50.4 / 55.7 s |
| disk after the builds (`df`, all three) | +4.3 GB | +4.3 GB |
| daemon caught up (dedup done, base warmed) | 353 s / 455 s after the last build | – |
| disk then | **+2.45 GB, including the 2.4 GB warm build** | +4.3 GB (stays) |
| files replaced by the daemon | 3,389 (~4.2 GB of duplicates) | – |
| of the workspaces' 10.2 GB (logical), stored only once | **352 MiB** | 3,758 MiB |
| E: a new workspace a4, `cargo clean` + build afterwards | 23.9 s / 37.4 s, **+0.3 GB** (reused from the warm build) | 34.7 s / 33.2 s, +2.7 GB |
| afterwards: rebuilds, binaries, `jj st`, `git status` | no-op, run, only the edits | same |

What the 352 MiB are (`bench/unshared.py`: files whose extent list no other file has): 184 MiB of
hard-linked files (the incremental `aivs` binary, which cargo hard-links into `target/debug/`, and
rustc's hard-linked incremental work products: never replaced; 61 MiB of them happen to be
identical), 154 MiB of incremental cache (different per workspace), 12 MiB of dependency outputs
that differ by content (one proc-macro dylib, `pest_derive`, 4.6 MiB; mimalloc's C objects, which
`cc` builds without the remap; dep-info files and the wrapper's records, which name the workspace), 1.5 MiB of files
below 4 KiB. Everything else, including a3's from-scratch build of 404 dependency units (it ran
before the warm build finished, so it compiled them itself), shares blocks with one copy.

How long: the warm build dominates. At background priority, paused while the workspaces built, it
took 367 s and 462 s (74 s in the foreground). Dedup alone (`aivs.cargo.reuse = false`, so no warm)
caught up 134 s after the last build: 30 s quiet period, then hashing about 5 GB at throttled I/O.
The `df` timeline of a default run: +4.3 GB after C; +3.2 GB 40 s later (the workspaces' identical
dependency changes shared); back up to +5.0 GB while the warm build wrote its 2.4 GB; +2.45 GB once
it finished and dedup collapsed a3's copy onto it. The daemon's own CPU time over a run was 3 min 22 s
(hashing and comparing), on efficiency cores.

Impact on builds: with the warm build paused while a build tool runs in a workspace, phase C took
44–51 s with the daemon and 45–56 s without, the same within this machine's noise. Before the pause
existed (first round, warm build at background priority but running), C took 63.7 s against 48.0 s
without the daemon: the background band alone was not enough on a 28-core machine running three
builds. Lowering `--min-size` from 16 KiB to 4 KiB added 1,919 candidates (+12.5 %, 17 MiB) here and
made a cached full pass 504 ms instead of 375 ms.

### Field fixes: a 260k-file pnpm monorepo

A field test on a real pnpm/Tailwind/Vite monorepo with a nested Rust crate (36k tracked files,
260k including `node_modules`, `dist` and `target`) found the problems below. What changed:

**Layout: the home next to the repository.** Tailwind v4's scanner (`@tailwindcss/oxide`) stops
honouring `.gitignore` when the scanned path has a `.jj` or `.git` component: with workspaces at
`.jj/aivs/workspaces/<ws>` it scanned 2,062,298 files (147 s, 44 GB RSS, different CSS) instead of
2,463 (0.3 s). (Synthetic: the same tree at `/t/C` gives 1 file, at `/t/D/.jj/x` 2.) So the
reflink default is now a sibling directory, `<repo-parent>/<repo-name>.aivs/`:

| path | what |
|---|---|
| `<repo>.aivs/workspaces/<ws>` | the workspaces (`jj workspace root --name <ws>`) |
| `<repo>.aivs/workspaces/.cargo/` | the rustc wrapper config: an ancestor of every workspace, of nothing else |
| `<repo>.aivs/bases/` | base trees, warm builds, tree_states, `.fork`, `.links.json` |
| `<repo>.aivs/.aivs-dedup-quarantine/`, `trash/` | replaced files (journal), trees being deleted |
| `<repo>.aivs/maint.json`, `maint.log`, `dedup-index.json`, locks, `.aivs-home` | daemon state, logs |

No path that tools see as inside `.jj` or `.git` holds workspace sources, and nothing else in
`<repo-parent>` is affected (cargo walks up from a workspace through `<repo>.aivs/workspaces/`, then
`<repo-parent>` as for the checkout itself; node's module resolution no longer reaches the main
checkout's `node_modules` from a workspace, as it did from `.jj/aivs/workspaces/<ws>`). `jj aivs
init` records `aivs.home-layout = "sibling"` (relative, so a moved repository and its `.aivs` move
together) and writes `.aivs-home` (the trust check, base.rs `aivs_owned`, treats a directory with
it as an aivs home, as it did `.jj/aivs`; devices and inodes are still compared). It checks that the
home is on the checkout's volume (`st_dev`, clones can't cross volumes) and can be created, and
otherwise fails with a hint for `--home <dir>` (or `--home <repo>/.jj/aivs`, the old layout). A
repository without `aivs.home-layout` whose `.jj/aivs` exists keeps it: nothing is migrated. The
FUSE backend keeps `.jj/aivs` (its workspaces are on the mount; Linux is unchanged).
`tests/reflink-backend.sh` checks the default path (no `.jj`/`.git` component), the recorded
setting, the cargo config's place, a legacy repository and an unwritable parent, and with
`AIVS_TEST_OXIDE=<@tailwindcss/oxide package dir>` runs the oxide scanner on a workspace.

**Workspaces start from committed work.** jj doesn't apply `.gitattributes eol=crlf`, so a fresh
clone showed `gradlew.bat` modified; `init` imported that `@`, every workspace forked from it, and
`jj land agent1` put the CRLF diff on main (and `overlap` reported `gradlew.bat` in every
workspace). Now a base imported from an `@` with changes records `@-` (`<home>/bases/<base>.fork`):
new workspaces (also `--count`) start there; the base's files and tree_state are still `@`'s, and
the workspace's first checkout writes `@-`'s versions of the changed files (jj's own checkout
diff), so `jj st` and `git status` are clean there. `-r`, `--base` and `--from` stay explicit.
`jj land` refuses (`land_includes_working_copy`, exit 1, docs/agent.md) to move another workspace's
`@` or such a dirty base commit onto trunk; `--allow-working-copies` overrides; the suggested
command rebases the workspace's own commits. `jj aivs overlap` starts a workspace's committed set at
the newest shared starting point that is not on trunk (a plain workspace's `@`, a dirty base), so
inherited changes aren't overlaps, and it reports paths trunk changed since the workspace forked
that the workspace changes too (`kind: trunk`: after agent3 landed, `overlap --ws agent2` said
nothing and `land agent2` then conflicted on `main.rs`). With the reflink backend it no longer
says "daemon not running" (that was the FUSE daemon's dirty set): it says that live edits are not
included. `tests/reflink-fork.sh` (26 checks).

**The daemon after removing a big workspace.** `Watcher::step` removed each vanished path with
`Index::remove_under`, which scanned every key of the index: after `jj land`/`forget` of a
260k-file workspace, 300k pending paths × 750k keys kept a core busy for many minutes, and since the
stop checks ran only between steps it ignored SIGTERM and kept running 7+ minutes after the
repository was deleted. Now the index is a `BTreeMap` ordered by path (a subtree is one range);
vanished paths are sorted and collapse to their topmost missing directory (one range removal; the
rest of the tree is skipped without a stat); a step handles at most 50k due paths; and scans, size
groups, event loops and removals check a stop flag and whether the home still exists every few
thousand items (`dedup::interrupted`). The watcher watches `<home>/bases` and the workspace
directory, not the whole home, so the quarantine and the trash send it nothing. While a command
clones or imports a tree it holds `<home>/fg.lock` and the daemon pauses its scans (a precaution:
in the field re-test a raw `clonefile` of the base took 17.2 s with the daemon scanning and 17.5 s
with it stopped, so the daemon was not what made creation slow). `tests/reflink-daemon-scale.sh`
(250k files; 20 checks): the daemon drops a removed 250k-file subtree from its index about 3 s
after the `rm` (quiet period 2 s), a SIGTERM in the middle of that storm stops it in well under a
second, the status shows a running pass's progress, `forget` of the 250k-file workspace returns in
well under 3 s with nothing pending afterwards, a crash's leftover trash is emptied by the next
daemon, and deleting the home stops the daemon within seconds.

**Removal in the background** (trash.rs). `forget`/`remove`/`land` and `jj aivs base rm` rename the
tree into `<home>/trash/` (one rename, same volume) and start a detached helper (`aivs
__aivs-trash`, own session, nice 10) that deletes it, pausing while `fg.lock` is held. jj's view, the
git worktree metadata, the workspace header and the quarantine entries are updated before the
command returns, as before. The trash survives crashes; the daemon restarts the helper when it
starts and every minute while there are entries. A `--mnt` on another volume than the home falls
back to deleting in place.

**Never caught up: kernel-managed xattrs.** Files written by processes under macOS app management
carry `com.apple.provenance`; setting or removing it succeeds but the kernel keeps its own value,
so every clone failed the metadata check (`metadata`) and 782 groups (~95 MiB) were retried every
round. `dedup::KERNEL_XATTRS` (`com.apple.provenance`, `com.apple.rootless`) are now neither copied
nor compared (a clone gets aivs' own provenance; nothing else uses it). `com.apple.quarantine`
(Gatekeeper's download flag) stays copied and compared: a downloaded executable must keep its flag.
When aivs itself runs in a quarantine-tracked process the kernel rewrites any quarantine value it
sets on a clone, so such files are refused (`metadata`) and left as they are. Replacements that fail
for a lasting reason (`metadata`, `clone_failed`, `permission`) are remembered by inode and version
and not tried again until the file changes or the next full rescan (`Pass::failed`). Unit tests:
`kernel_managed_xattrs_are_neither_copied_nor_compared` (files this test process writes carry
provenance), `lasting_failures_are_not_retried_until_the_file_changes`.

**Status during long passes.** `maint.json` used to be written only between passes, so it showed
"first full pass; replaced 0 files" for minutes while the quarantine already held thousands. A
status thread now writes it every 2 s while a pass runs, with `progress` (`phase`, files scanned,
size groups done/total, hashed bytes, replaced and reclaimed so far, the quarantine, `paused`), and
`trash_entries`; `jj aivs status` shows it.

**Creation speed.** Import (`init`, `import`, `snapshot`) cloned file by file from user space
(clone, chmod, utimes: 55 s for 260k files); it now makes one `clonefile(2)` per top-level entry
(`reflink::clone_tree_fast`), plus a parallel `lstat` walk for hard links (below): 27 s in the
field re-test (clone 15.7 s, link scan 10.9 s, under load 8–11). `workspace add` was already one
`clonefile` of the base directory, and that kernel call is nearly all of it: 13.6–24.6 s of the
15–26 s (git index of the 36k tracked files 0.6–0.8 s, jj 0.2 s; the first add ran next to the
daemon's first full pass and warm build). The tree has 301k entries, 30k of them directories and 7k
symlinks: about 50 µs per entry, against 15 µs per file for a synthetic tree of 255k files in 2.5k
directories (4.2 s). Cloning the top-level directories from 4 or 8 threads at once was slower (5.5 s
and 9.5 s for the synthetic tree; per file from 8 threads 74 s): APFS serializes clones on a volume,
so aivs can't make this faster; the earlier "10 µs per file" holds only for flat trees of files.

**Hard links in a tree** (pnpm `file:` packages: the module's sources hard-linked into
`node_modules/.pnpm`). `clonefile` gives every path its own inode (checked: a hard-linked pair is
two files in a directory clone), so editing the module source in a workspace no longer updated the
injected copy. Import now records the tree's hard-link groups (paths of one inode, two or more inside
the tree; links into pnpm's store outside it don't count) in `<home>/bases/<base>.links.json`, and
`workspace add` recreates them after the clone (a link and a rename per extra path; directory
mtimes put back; content and mtime are the same, so `jj st` stays clean). Costs one `lstat` walk of
the tree at import. Tools that replace files instead of writing them (an editor's atomic save, `git
checkout`) break such links in a workspace, as they do in the main checkout. `tests/reflink-backend.sh`
checks the link and that an edit reaches the injected copy in that workspace only.

**Nested Cargo projects**: see Warm above.

**Temporary directories of the tests.** Unit tests used `$TMPDIR/aivs-<tag>-<pid>` and removed it
only when they passed; a failed assertion (more often under load) left `aivs-dedup-mmap-*`,
`aivs-dedup-reader-*` behind. `sys::test_dir` registers each directory in a thread-local whose
destructor removes it after the test, passed or not, and removes directories of earlier runs whose
process is gone. The shell suites remove their work directory (kept with `KEEP=1` or, for some,
on failure). `$TMPDIR/aivs-cargo-vendor` and `/tmp/aivs-cargo-vendor` are intentional: the vendored
crates.io sources of `tests/reflink-cargo-concurrent.sh`, made once (`cargo vendor --offline`) and
reused by later runs; delete them to rebuild.

**Suites after the field fixes** (all on macOS, this machine): `cargo test --release` 46,
`tests/reflink-backend.sh` 41, `tests/reflink-fork.sh` 26 (new), `tests/reflink-daemon-scale.sh` 20
(new; ~12 min), `tests/reflink-dedup.sh` 43, `tests/reflink-dedup-safety.sh` 139,
`tests/reflink-cargo.sh` 105 (with the nested crate), `tests/reflink-cargo-concurrent.sh` 114,
`tests/reflink-auto.sh` 30: all pass. Linux type-checks (`cargo check --target
x86_64-unknown-linux-gnu`, with and without `--tests`, `zig cc` as the C compiler) and
`cargo check --features macfuse` pass; the Linux FUSE layout is unchanged and nothing was run on
Linux.

**Suites after the rough-edge fixes** (`aivs.enabled = false` stops the daemon and no longer keeps
`forget`/`remove` from deleting aivs workspaces; `workspace shell` has no command argument; the
daemon writes nothing into a home or repository being deleted): `cargo test --release` 46,
`tests/reflink-backend.sh` 41, `tests/reflink-fork.sh` 26, `tests/reflink-auto.sh` 42 (12 new: `shell`
help and behaviour, `aivs.enabled = false` stops the daemon, nothing restarts it, `forget` and
`remove` delete the directories, re-enabling starts it), `tests/reflink-rmrf.sh` 60 (new: 20 rounds of
`rm -rf` of repository and home at a random moment while the daemon runs; must succeed the first
time, no aivs process left after 5 s), `tests/reflink-daemon-scale.sh` 20, `tests/reflink-dedup.sh`
43, `tests/reflink-dedup-safety.sh` 139, `tests/reflink-cargo.sh` 105,
`tests/reflink-cargo-concurrent.sh` 114: all pass (`reflink-dedup`'s "CoW after dedup" failed once in
a full sequential run and passed in two reruns). Linux type-checks (with and without `--tests`, `zig
cc`) and `cargo check --features macfuse` pass.

**Field re-test** (M3 Ultra, 28 cores, macOS 26; a fresh `git clone --no-local` of the monorepo,
`pnpm install --frozen-lockfile`, 301k entries; other jobs shared the machine, load 5–12 when idle,
up to 80 with three workspaces building; `jj` = this build). Before = the first field test with the
earlier binary (home in `.jj/aivs`):

| step | before | now |
|---|---|---|
| `jj aivs init` (base clone) | 55.4 s | **27.1 s** (clone 15.7 s, hard-link scan 10.9 s: 365 groups) |
| `jj workspace add` ×3 | 17.1 / 14.8 / 14.6 s | 26.1 / 15.1 / 19.6 s (kernel clone 13.6–24.6 s, see above) |
| web build (`vp run --filter @t3tools/web build`) in a workspace, alone | 179 s (163 s with the daemon off) | **20.0 s** fresh workspace, 15.0 s again (42.5 s during the daemon's first full pass and warm build); main checkout 16.1 s |
| web build, three workspaces at once | 399–404 s each | **17.7–19.3 s** each |
| CSS output vs the main checkout's | different | **identical** (all 12 CSS files) |
| Tailwind oxide scanner on `apps/web` of a workspace | 2,062,298 files, 147 s | **2,463 files, 0.3 s** |
| `vp run check`, three at once | 23–39 s | 42–43 s (load 7→55) |
| package tests, three at once | 2 of 3 failed (timeouts at load 33; also with the daemon off) | 3 of 3 failed (test timeouts at load 55–80); they passed in the main checkout (16.5 s) |
| `cargo build` of `native/resource-monitor` in each workspace | 1.1–2.2 s | 0.1–1.2 s (no-op; the warm now builds the nested crates: 188 units) |
| `jj land agent1` | 26.6 s; landed `default@`'s CRLF `gradlew.bat` | **1.2 s**; only agent1's commit (workspaces start on `@-`) |
| `jj aivs overlap --ws agent2` after agent3 landed `main.rs` | nothing reported; `land agent2` then conflicted | **`main.rs`: agent2 (committed), main (trunk)**; `land agent2` conflicts there (exit 5) |
| `jj land` of a workspace made with `-r default@` | – | refused, `land_includes_working_copy` (exit 1) with a rebase command |
| `jj workspace forget` (260k-file workspace) | 25.5–29.6 s | **0.3–1.0 s** (trash emptied in the background in ~35 s) |
| daemon caught up | never (`metadata` retries, 300k-path backlogs) | **yes**: 14 min after start (first full pass over 5 roots 476 s, 11,732 files replaced, warm 238 s at once); again 1.5 min after the three forgets (a full rescan after FSEvents dropped events under load 80), CPU 0 % 3.7 min after them with the quarantine drained |
| daemon after removing workspaces | 60–100 % of a core for many minutes, then stuck at 99 % after the repo was deleted, ignored SIGTERM | index dropped at once; SIGTERM → exit in **0.7 s** during a full pass (1.0 s idle); deleting the repository stopped it as the `rm` finished |
| `df` | – | 143.26 GB free before the clone, 139.94 GB after the cleanup (the field copy and its `.aivs` are gone; the difference is other activity on the volume, including ≥1.4 GB of this worktree's new `target/` directories) |

### macFUSE (optional): untested

* macFUSE 5's libfuse has `fuse_mount_compat25` only as a stub that returns -1. fuser's own macOS mount
  calls exactly that, so the daemon mounts with `fuse_mount()` and passes `fuse_chan_fd()` to
  `fuser::Session::from_fd`.
* Only macFUSE's **kernel-extension** backend provides a device fd. FSKit mounts (`backend=fskit`) have
  none (fd -1), and fuser can't serve them. The kernel extension has to be allowed by the user: on Apple
  Silicon, enable Reduced Security in Recovery, then allow the macFUSE extension in System Settings >
  Privacy & Security, then reboot. On the development Mac it is not loaded
  (`mount_macfuse: the file system is not available`), so the FUSE path on macOS **compiles but was not
  run**. The daemon fails with that hint.
* Expected limits once it mounts: one FUSE thread (fuser supports only one outside Linux); mount options
  `volname=aivs,noappledouble,nobrowse,noatime` (more with `AIVS_MACFUSE_OPTS`); pid mode only, with the
  caller's workspace read from its environment by `sysctl(KERN_PROCARGS2)`; `--dir-cache perws`.

### Limitations (macOS)

* No stable path with the reflink backend. Each workspace has its own absolute path. Cargo builds are
  made path-independent by the rustc wrapper (above), but caches keyed on absolute paths stay per
  workspace: rustc's incremental cache (the first edit in a new workspace recompiles each edited
  crate in full), `tsbuildinfo`, node tooling.
* Workspace creation is O(files). In-kernel cloning costs about 15 µs per file for a flat synthetic
  tree (255k files in 2.5k directories: 4.2 s) and about 50 µs per entry for a real monorepo with
  many directories and symlinks (301k entries: 15–26 s per `jj workspace add`, field test above);
  APFS serializes clones on a volume, so parallel clones don't help. Re-linking the base's
  hard-link groups and building the git index of the tracked files come on top.
* `jj st` scans the whole tree, at the same cost as upstream jj. Set `fsmonitor.backend = "watchman"` for
  big repos.
* `aivs overlap` sees committed and snapshotted changes (and trunk's since the fork point), not
  edits no jj command has seen yet.
* The checkout, its base and its workspaces must be on one APFS volume (`<repo>.aivs` next to the
  repository by default; `init` checks the volume and fails with a `--home` hint otherwise). `init`
  checks that `aivs.home` can clone and is on the checkout's device (`st_dev`).

