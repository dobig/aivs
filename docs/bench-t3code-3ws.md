# Bench: 3 git worktrees vs 3 aivs workspaces on t3code

Date: 2026-12-12 · aivs `spike/phase0` @ a4fa40f (no POC changes were needed) · Raw output: `bench/t3code/arm*.txt` · Scripts: `bench/t3code/`

All numbers below were measured on this machine. None are extrapolated, except the last line of "Why it is below 90%", which is labelled as a model.
Project: t3code @ `dd14848153` (pnpm 12.14.0 monorepo, Node 26.12.1, 28,902 tracked files, 333 MB of tracked source),
cloned with `git clone --no-local` from `$HOME/t3code`, which was not modified. Machine: Ubuntu, kernel 7.0, ext4 `/home`, 32 cores.

## Result

Physical disk = `du -s -B1` (allocated blocks; hardlinks counted once) over everything the arm needs, in GB (10^9 bytes).
For aivs, `du -x` excludes the FUSE mount itself.

| | **A** git: built main + 3 worktrees | **B** aivs: built base + 3 ws | **A2** git: clean main + 3 worktrees | **B2** aivs: clean base + 3 ws, per-ws install |
|---|---|---|---|---|
| P0: before any workspace | 4.84 | 8.36 | 0.86 | 1.27 |
| P1: 1 workspace ready | 5.93 | 8.41 (**+42%** vs A) | 5.26 | 4.48 (**−15%** vs A2) |
| P2: 3 workspaces ready | 8.12 | 8.48 (**+4%**) | 7.45 | 4.61 (**−38%**) |
| P3: 3 edited and rebuilt | 8.12 | 8.85 (**+9%**) | 7.46 | 4.99 (**−33%**) |
| P3 after `aivs gc` | n/a | 8.75 | n/a | 4.85 (**−35%**) |
| B "pruned": native base copy deleted, P3 + gc + one more rebuild | n/a | **4.38 (−46% vs A)** | | |

Cost of the workspaces alone (P − P0), the number the "~90%" claim is about:

| | A git | B aivs | saving | A2 git | B2 aivs | saving |
|---|---|---|---|---|---|---|
| 1 ready (P1−P0) | 1.09 GB | 0.05 GB | **95.6%** | 4.41 GB | 3.21 GB | 27% |
| 3 ready (P2−P0) | 3.28 GB | 0.12 GB | **96.4%** | 6.59 GB | 3.34 GB | 49% |
| 3 edited + rebuilt (P3−P0) | 3.29 GB | 0.49 GB | **85.0%** | 6.60 GB | 3.72 GB | 44% |
| marginal per extra ready workspace, (P2−P1)/2 | 1.093 GB | 35 MB | **96.8%** | 1.093 GB | 67 MB | **93.9%** |
| growth from edit + rebuild of 3 workspaces (P3−P2) | 5.8 MB | 375 MB | −6,400% | 5.7 MB | 381 MB | |

**Bottom line: with 3 workspaces, aivs does *not* save ~90% of total disk.** Like for like (A2 vs B2, same order of operations),
it saves **33–38%**. Measured the way the phase-0 POC is set up (B), it uses **more** disk than git (+4–9%), because the
installed native base sits next to its own copy in the CAS. Only after removing that duplicate (B pruned) does it get to **−46%**.
The ~90%+ figure holds only for the **marginal** cost of each extra *unedited* workspace (94–97%). For an edited and rebuilt workspace it falls to about 85%.

**B vs B2 in two sentences:** B installs and builds once in the base, so each workspace inherits `node_modules`, build output and even the
warm `vp` task cache (typecheck 3.3 s instead of 11.6 s), and the pnpm store plus the native installed base stay outside the CAS as a second full copy (6.8 GB).
B2 installs in every workspace through the mount, with the pnpm store inside the mount (the top-level dir `mnt/pnpm-store`), so the dedup alone has to
collapse the store and the 3 `node_modules` trees into one copy. It does (`duplicate contents = 0`), and B2 ends up 3.9 GB smaller than B.

## Times (wall clock, ms)

| step | A / A2 git | B aivs (built base) | B2 aivs (clean base) |
|---|---|---|---|
| clone (once) | 7,104–7,625 | jj clone 8,202 | jj clone 8,104 |
| base prep (once) | install 10,266 (cold store), typecheck 12,298, build 5,945 (A only) | install 10,057, typecheck 11,672, build 5,879, **`aivs import` 2,213** | `aivs import` 328 |
| create workspace | `git worktree add` 990–1,036 | `aivs new --jj-repo` 170–259 | 120–125 |
| `jj st` in new ws | n/a | 70–77 | 73–87 |
| install | ws1: 12,018 (A2, cold store) / 653–774 | 834–884 (no-op) | ws1: **14,600** (cold store), ws2/3: **5,475–5,803** |
| typecheck | 11,596–11,772 | **3,281–3,315** (inherits base's vp cache) | 12,196–15,873 |
| build | 5,874–5,962 | 6,629–6,688 | 6,771–7,316 |
| re-typecheck after edit (ws1 / ws2 / ws3) | 11,500 / 4,621 / 11,531 | 12,016 / 4,892 / 11,868 | 12,454 / 6,375 / 13,815 |
| rebuild after edit | 5,742–5,876 | 6,520–6,691 | 6,649–6,807 |

FUSE overhead: build and rebuild +12–20%, typecheck +5–35% in B2. Installs in ws2/ws3 of B2 are about 7× slower than git (5.5 s vs 0.7 s):
pnpm hardlinks from the store, a hardlink across two top-level aivs dirs returns `EXDEV`, so pnpm silently falls back to copying
≈2.5 GB through FUSE, which the CAS then dedups.

## What the remaining aivs bytes are (B2 at P3 after gc = 4.85 GB)

| component | bytes | notes |
|---|---|---|
| CAS blob content | 3.30 GB | one copy of: npm packages (pnpm store + 3× `node_modules`, ≈2.47 GB), source (0.33 GB), build output shared by unedited workspaces, plus ≈145 MB **exclusive per edited workspace** (`aivs du`) |
| block rounding of blobs | 0.49 GB | 178,729 blobs, most of them small files, each allocated in 4 KiB blocks (3.79 GB allocated vs 3.30 GB content) |
| jj repo (`base/.jj`) | 0.44 GB | git history: the same cost as `.git` (0.45 GB) in the git arms |
| native clean base checkout | 0.42 GB | phase 0 needs a native checkout to import from and to host jj; a product would serve the base from the CAS |
| overlay metadata JSON | 0.17 GB | every `node_modules` entry is an override, ≈55 MB per workspace (B: 64 MB in total) |

For comparison, A2 at P3 (7.46 GB) = `.git` 0.45 + clean main 0.42 + pnpm store 2.92 + 3 × ≈1.09 GB per worktree
(≈0.42 GB source + ≈0.48 GB build output and caches + ≈0.18 GB `node_modules` dirs, symlinks and non-hardlinked files).

## Why it is below 90%

1. **pnpm already dedups the biggest part for git.** All worktrees hardlink the same 2.9 GB store, so a git worktree costs only about 1.09 GB,
   not the 3.3 GB apparent size. aivs can only win on that 1.09 GB, and on that it wins 94–97%.
2. **Both arms pay the fixed costs**: VCS history (0.44 GB), one copy of the npm packages (2.5–2.9 GB), one copy of source and build output.
   With only 3 workspaces, the fixed costs are most of the total.
3. **Phase-0 overheads**: 0.49 GB of 4 KiB block rounding, up to 0.17 GB of JSON overlays, and in B a full native duplicate of the installed base (6.8 GB).
4. **Edits break the dedup of bundled output.** The web and server bundles change after a one-line edit, which makes ≈145 MB exclusive per edited workspace,
   plus superseded blobs until `aivs gc` (100–142 MB). Git overwrites `dist/` in place, so its rebuild growth is about 0.
5. Linear model from the measured points (not measured beyond N=3): A2 ≈ 4.2 GB + 1.09 GB·N, B2 ≈ 4.4 GB + 0.07 GB·N (+≈0.15 GB per edited
   workspace). Even at large N, total saving tends to about 94% for idle workspaces and about 80% for edited ones. Cheap wins for Phase 1: pack small blobs
   (removes the 0.49 GB), serve the base from the CAS (removes the native copy), and GC superseded build output.

## Correctness on the FUSE mount

* `pnpm install --frozen-lockfile` works on the mount, both as a no-op over an inherited `node_modules` (B) and as a full install with the store
  inside the mount (B2). Relative symlinks inside `node_modules/.pnpm` and `.bin` shims work. Hardlinks within one workspace work. Across workspaces
  they return `EXDEV`, and pnpm falls back to copying (slower, but correct, and dedup'd).
* `vp run` typecheck (tsc-rs) and build (vite, astro, server bundler) succeed in every workspace, before and after the edit.
* `jj st` / `jj diff --stat` in every workspace show exactly the one edited file. `node_modules` and `dist` are correctly ignored.
* File watchers: Node's recursive `fs.watch` on a workspace got the same events on FUSE as on ext4 (`rename` + `change` for a new file).
* `aivs verify` at P3: **B: 178,679 blobs, mismatches 0, duplicate contents 0, dangling refs 0. B2: 178,855 blobs, 0 / 0 / 0. INVARIANT OK in both.**
  It also held in B after pruning the native base and rebuilding again.
* Not FUSE related, same in every arm: `apps/desktop` build needs `pkg-config` + `libsecret-1` headers, which are not installed and can't be installed without root,
  so the build step is `vp run --filter './apps/*' --filter '!@t3tools/desktop' build` (web, marketing, server). The
  `react-native-enriched-markdown` postinstall can't unzip an iOS-only vendor archive, which only produces a warning. `vp config` (the `prepare` hook) prints
  ".git can't be found" in jj workspaces (it installs git hooks) and continues.

## Setup and exact commands

Arms: **A** = main checkout installed + built, plus 3 `git worktree add --detach` worktrees. **A2** = clean main checkout plus 3 worktrees.
Each worktree runs its own install. pnpm store: dedicated `--store-dir` under the arm directory, counted in the total.
**B** = non-colocated jj base, installed + built natively, then `aivs import`. 3 × `aivs new --jj-repo`. pnpm store outside the mount (counted).
**B2** = clean non-colocated jj base, `aivs import`, fresh `AIVS_HOME`, pnpm store **inside the mount** (`mnt/pnpm-store`, a top-level aivs dir).
Edits, identical in every arm: ws1 `GUEST_NAME_MAX_LENGTH 40→41` (packages/contracts/src/guestShare.ts), ws2 `DEFAULT_PORT 3773→3774`
(apps/server/src/config.ts), ws3 `THREAD_SEARCH_QUERY_MAX_LENGTH 200→201` (packages/contracts/src/threadSearch.ts). Per workspace:
install → `pnpm typecheck` → build, then edit → `pnpm typecheck` → build.

```bash
B=$HOME/aivs-bench/t3; cp bench/t3code/*.sh $B/; source $B/env.sh   # PATH: Node 26.12.1 + pnpm 12.14.0 under $B/tools
# toolchain (no root): node tarball from nodejs.org into $B/tools, then: npm i -g --prefix $B/tools/pnpm pnpm@12.14.0
build() { pnpm exec vp run --filter "./apps/*" --filter "!@t3tools/desktop" build; }

# A: built main + 3 worktrees
git clone --no-local $HOME/t3code $B/a/main && cd $B/a/main && git checkout $COMMIT
pnpm install --frozen-lockfile --store-dir $B/a/pnpm-store && pnpm typecheck && build
$B/armA.sh            # worktrees, install/typecheck/build, edits, measurements  -> logs/armA.txt

# A2: clean main + 3 worktrees
git clone --no-local $HOME/t3code $B/a2/main && git -C $B/a2/main checkout $COMMIT
$B/armA2.sh

# B: built jj base + 3 aivs workspaces
jj git clone --no-colocate $HOME/t3code $B/b/base && cd $B/b/base   # @- is $COMMIT
pnpm install --frozen-lockfile --store-dir $B/b/pnpm-store && pnpm typecheck && build
AIVS_HOME=$B/b/home $AIVS import t3 $B/b/base --jj
$B/armB.sh            # mounts $B/b/mnt, aivs new ws1..3 --jj-repo, same workload
AIVS_HOME=$B/b/home $AIVS verify --mnt $B/b/mnt; AIVS_HOME=$B/b/home $AIVS du --mnt $B/b/mnt; AIVS_HOME=$B/b/home $AIVS gc --mnt $B/b/mnt

# B2: clean jj base, fresh store, pnpm store inside the mount
jj git clone --no-colocate $HOME/t3code $B/b2/base
AIVS_HOME=$B/b2/home $AIVS import t3clean $B/b2/base --jj
AIVS_HOME=$B/b2/home $AIVS mount $B/b2/mnt & mkdir $B/b2/mnt/pnpm-store
$B/armB2.sh; AIVS_HOME=$B/b2/home $AIVS verify --mnt $B/b2/mnt
fusermount3 -u $B/b2/mnt; AIVS_HOME=$B/b2/home $AIVS gc

# B pruned: delete everything in b/base except .jj, and b/pnpm-store; remount; typecheck + build in ws1; verify; du -x -s -B1 $B/b
```

Disk used by the bench at the end (everything unmounted): `$HOME/aivs-bench/t3` = **25.1 GB**
(a 8.12, a2 7.46, b 4.38 (pruned), b2 4.85, tools 0.30 GB). Safe to delete with `rm -rf $HOME/aivs-bench/t3`
(the CAS blobs are mode 0444; `rm -rf` as the owner handles that).
