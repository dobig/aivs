# aivs phase 1: results

Branch `phase1` (from `spike/phase0` @ 8293320). Same machine, projects, arms and methodology as phase 0
(`docs/bench-rust-3ws.md`, `docs/bench-t3code-3ws.md`). The git arm A2 was re-run on the same day so both columns
share conditions; it reproduced its phase-0 numbers within 1%.
Raw logs: `bench/phase1/results/`. Scripts: `bench/phase1/aivs-arm.sh <rust|t3code> <B2|B>` and the unchanged `bench/{rust,t3code}/armA2.sh`.

## 1. What was implemented

| # | item | status | notes |
|---|---|---|---|
| 1 | **Stable path per process** `<mnt>/ws` | done | `<mnt>/ws` resolves per caller. The daemon first looks for `AIVS_WORKSPACE` in `/proc/<tid>/environ`; otherwise it walks the ppid chain for a session registered by `aivs run`/`aivs shell` (pid + starttime). Directories under `ws/` get path-interned inodes shared by all workspaces; files and symlinks keep per-workspace inodes. Dentries under `ws/` use entry TTL 0, so the shared kernel dcache can't hand one workspace another's inode. `aivs run <ws> -- cmd` sets this up and cd's to `<mnt>/ws`. |
| 2 | Compact Merkle-tree manifests, binary | done | `src/tree.rs`, magic `aivsTRE1`, varints. Directory mtimes are excluded, so identical subtrees are shared between bases and workspaces. Hardlink groups are preserved. A workspace saves only its differences from the base and reloads lazily. Replaces the phase-0 JSON overlays: In t3code B2, a workspace's own tree objects are 13.7 MB (ws1) and 2.7 MB (ws2/ws3), against ≈55 MB of JSON *per* workspace in phase 0. |
| 3 | Pack small blobs | done | Objects under 64 KiB go into append-only per-process packs (`packs/*.dat` + 48-byte index records). gc compacts packs whose dead ratio passes a threshold. Removes the 4 KiB block rounding (0.49 GB on t3code in phase 0). |
| 4 | Automatic background gc | done | The daemon runs mark & sweep every `--gc-interval` (default 30 s) when something changed. `aivs gc [--full]` forces it. gc holds the write side of an RwLock, while commit/save/snapshot/cross-link hold the read side; an import lock keeps gc out during `aivs import`. |
| 5 | Import the base with no native copy left | done | `aivs import <name> <dir> --jj --move` moves files into the store and keeps only `.jj/.git`. The jj tree_state is saved as a template, so `aivs new --jj-repo` works without a checkout. `aivs snapshot <ws> <base>` freezes a workspace into a new base with zero copy; arm B uses this instead of a native prebuilt base. |
| 6 | (optional) Cross-workspace hardlinks | done, with different semantics | `link()`/`rename()` across top-level dirs no longer return EXDEV. They create a **snapshot link**: a new node pointing at the same blob, with the same mtime and mode, committing the source first if it is dirty. Later writes through one name don't show in the other (CoW, not a shared inode). This is enough for pnpm's store→node_modules links, which are never written through. |
| – | `aivs verify` / `aivs du` | extended | Reachability through trees, packs and loose objects. Re-hashes every object and reports content stored twice, dangling references, garbage, pack stats and per-workspace exclusive bytes. `du --paths <ws>` prints a TSV of the exclusive objects. |
| – | tests | added | `cargo test` (5 unit tests), `tests/fuse-integration.sh` (39 checks + 1 info), `tests/isolation.sh` (110 checks, section 3). |

Not implemented / limitations:
* **The stable path costs speed** (section 5): 8,303 FUSE lookups for a no-op cargo build at `<mnt>/ws`, against 324 at `<mnt>/ws1`.
  Fixing it properly needs per-process mount namespaces, which would make the path a real bind mount. That needs unprivileged user
  namespaces, and this machine blocks them (`kernel.apparmor_restrict_unprivileged_userns=1`), so it wasn't done.
* A process whose **cwd is a directory that is a directory in its workspace but a file in another workspace** can get
  `getcwd() = ENOENT` while the other workspace touches that path. The dentry is shared and has to be unhashed for the other workspace's
  lookup. Reads and writes through relative paths still go to the right workspace (tested). Paths that change type between workspaces are rare in practice.
* `--stable-dir-ttl N>0` lets the kernel cache stable-path *directory* dentries. It isn't the default: it reintroduces the
  type-divergence bug fixed below (EISDIR), and it bought nothing measurable (section 5).
* Callers that neither carry `AIVS_WORKSPACE` nor descend from an `aivs run`/`aivs shell` session get ENOENT under `<mnt>/ws`, by design.

## 2. Stable path: is it correct?

**Yes, for everything tested.** The functional evidence:

* **Byte-identical outputs across workspaces** (acceptance 1). Rust B2: 3 workspaces each cold-build at `<mnt>/ws`.
  **1,286 of 1,288** files in `target/debug` (excluding `incremental/`) are identical. The 2 that differ are the same
  `libapp_core.rlib` (and its copy in `deps/`), the only workspace crate built with incremental codegen. All path-dependent
  differences are gone: phase 0 had ~36% of `target/` differing. In t3code, 4,201 of 4,205 `dist` files are identical.
  The 4 that differ are `.js.map` files of two chunks, where bundler output order varies between runs. In arm B (inherited outputs) all 1,288 Rust files are identical, as expected.
* **First edit after inheriting a prebuilt base** (acceptance 2). The rustc incremental cache now matches the path, so the
  first rebuild compiles the same 2/1/2 units as git, in **785 / 532 / 704 ms**, against phase-0 B's 1,479 / 1,024 / 1,451. That is
  the same as a workspace that built its own cache (B2: 760 / 541 / 723), so **the path-mismatch penalty is gone**.
  It is **not "native speed"**, though: git takes 425 / 276 / 406. The remaining 1.7–1.9× is the cost of FUSE plus the stable path, covered in section 5.
* **Concurrency**: two workspaces hammer the same relative paths at the same time with 40,000 reads each and get 0 wrong reads.
  8-way concurrent writers to one path are covered in section 3.
* **cwd stability**: `getcwd` returns `<mnt>/ws` in every workspace. cwd (`ws` and `ws/d`) stays correct across ~3.9M checks while another
  workspace walks the same directories. The single known exception is the type-divergence case above.
* **cargo with parallel rustc**: 147 units at `-j32` in 3 workspaces, each through `aivs run` at `<mnt>/ws`. All builds rc=0.
* **jj**: `jj st` and `jj diff --stat` inside each workspace show exactly that workspace's 1-line edit. `aivs new --jj-repo` works
  from a base imported with `--move` and from a snapshot base. Conflicts work as well (section 3, case 7).
* **pnpm/node**: `pnpm install --frozen-lockfile` (cold store, store inside the mount), `pnpm typecheck` and `vp build` all rc=0 at `<mnt>/ws` in 3 workspaces.
* **Process tree**: `env -u AIVS_WORKSPACE` children resolve through the registered session (ppid chain). An exec that switches workspace in the same pid is re-resolved.

## 3. Same-path isolation suite (hard requirement)

`tests/isolation.sh` runs `tests/isolation.py`. Each "agent" is a long-lived process with its own `AIVS_WORKSPACE`, and every case is run
through both the per-workspace path `<mnt>/wsN/...` and the stable path `<mnt>/ws/...`. After each case, `aivs verify` must pass.
**Final run: 110 / 110 checks passed** (`bench/phase1/results/isolation.txt`).

| case | what | checks | result |
|---|---|---|---|
| 1 | sequential: w1 writes X, then w2 writes Y to the same path. Each sees its own content and an untouched w3 sees the original, through both path kinds; a new ws from the base sees the original | 14 | pass |
| 2 | 8 workspaces write the same path concurrently: 150 × 3,000 B, 60 × 70,000 B (loose-object size) and 3 × **104,857,600 B** each. No torn, mixed or foreign content is ever read, and after settling each ws has exactly its own last write; an untouched w9 keeps the original | 8 | pass |
| 3 | same content written by two workspaces (small and large): stored once, exclusive to neither; then w1 changes it, w2 is unaffected, and the old content is still stored once (now exclusive to w2) | 13 | pass |
| 4 | write patterns, each in one ws while others hold the same path: O_TRUNC, append, pwrite, mmap write + msync, atomic rename-over, delete while open (own and other ws), truncate shrink/extend, chmod + utime; **unlink-while-open then ftruncate/read/close** (dirty and committed) | 39 | pass |
| 5 | open handles and page cache: w7 holds an fd and an mmap of P while w8 rewrites P. w7's fd, mmap and a fresh open all still show w7's data (40 KB and 2 MB files), through both paths | 23 | pass |
| 6 | background hashing race + gc: writers rewrite the same paths while gc runs in a loop (14,849 gc runs during the case). Final contents are correct, gc never fails, an untouched ws reads the original, and there are no dangling references or duplicates | 5 | pass |
| 7 | jj: two workspaces change the same line of P.txt differently. Each `jj diff` shows only its own change and an untouched j3 has none. A merge of both commits reports a **conflict** with both sides in the markers, and rebasing j2's change onto j1's marks it conflicted; j1's file is untouched | 8 | pass |

**What broke while building this, and how it was fixed** (each fix was followed by a full re-run of both suites):

1. **EISDIR on create where another workspace has a directory.** w1 has `only1/` and w2 creates the file `only1`. The kernel held a
   positive, cached dentry for the shared directory inode and refused before asking the daemon. Fix: stable-path directory entries
   default to TTL 0 (`--stable-dir-ttl`, default 0 = strict).
2. **Stale per-workspace dentry after unlink/rename through the stable path.** `rm <mnt>/ws/p.txt` in w4, then `<mnt>/w4/p.txt` gave
   ENOENT or stale content, because the kernel's cached dentry for the per-ws path wasn't invalidated. Fix: after
   every stable-path unlink/rmdir/rename, the daemon sends `notify_inval_entry` for the per-ws alias and waits (up to 50 ms) before replying.
3. **`close()` returned EIO on a committed file that was unlinked while open** (found by case 4). On close, the kernel sends SETATTR
   (mtime/ctime) for the still-open inode. The node had already been dropped from the tree, so setattr answered ENOENT, which the kernel
   surfaces as EIO. A dirty (not yet hashed) file didn't show it. Fix: setattr on a dropped node is applied to the open handle
   (ftruncate works too) and returns its attrs. A regression check was added to case 4.
4. **`aivs new --jj-repo` on a `--move`d base**: `jj workspace add --ignore-working-copy` is refused by jj. Fix: drop the flag, and give the new
   workspace a copy of the base's saved jj tree_state, so jj sees a clean checkout without re-hashing anything.

## 4. Disk: before / after

Physical = `du -s -B1` over everything the arm owns, in GB (10^9). For aivs this is `du -x` over the arm dir: store, jj repo, headers, and in phase 0 the
native base checkout. The mount itself is excluded. % is vs git A2 at the same point.
P0–P3 are taken with the daemon's auto-gc on (30 s), so P1/P2 can still contain garbage from builds that finished seconds earlier.
"after gc" is `aivs gc --full` after P3.

### Rust (rust-project, `cargo build -p app-core -p app-server -p app-parity`, 147 units)

| | A2 git | **B2 phase 1** | B2 phase 0 | **B phase 1** | B phase 0 |
|---|---|---|---|---|---|
| P0 before any workspace | 0.002 | 0.002 | 0.005 | 1.252 (built base in CAS only) | 1.790 (native + CAS copy) |
| P1 1 ws ready | 0.898 | 1.253 (+40%) | 1.258 (+40%) | 1.253 (+40%) | 1.791 (+99%) |
| P2 3 ws ready | 2.688 | **1.288 (−52%)** | 1.936 (−28%) | **1.253 (−53%)** | 1.791 (−33%) |
| P3 3 edited + rebuilt | 2.771 | 1.693 (−39%) | 2.341 (−16%) | 1.658 (−40%) | 2.332 (−16%) |
| P3 after gc | — | **1.212 (−56%)** | 1.618 (−42%) | **1.295 (−53%)** | 2.330 (−16%); pruned 1.467 (−47%) |

| marginal bytes | A2 git | B2 phase 1 | B2 phase 0 | B phase 1 | B phase 0 |
|---|---|---|---|---|---|
| per extra ready ws, (P2−P1)/2 | 895 MB | **17.8 MB (−98.0%)** | 339 MB (−62%) | **0.07 MB** | 0.10 MB |
| per ws from edit + rebuild, (P3−P2)/3, before gc | 28 MB | 135 MB | 135 MB | 135 MB | 180 MB |
| live exclusive bytes per edited ws (`aivs du`, after gc) | — | 137–151 MB | — | 120–142 MB | — |

### t3code (pnpm install + `pnpm typecheck` + `vp run … build`)

| | A2 git | **B2 phase 1** | B2 phase 0 | **B phase 1** | B phase 0 (vs its arm A) |
|---|---|---|---|---|---|
| P0 | 0.857 | 0.775 | 1.27 | 3.530 (installed+built base, CAS only) | 8.36 |
| P1 | 5.264 | **3.523 (−33%)** | 4.48 (−15%) | 3.566 (−32%) | 8.41 (+42%) |
| P2 | 7.450 | **3.599 (−52%)** | 4.61 (−38%) | **3.622 (−51%)** | 8.48 (+4%) |
| P3 | 7.456 | 3.851 (−48%) | 4.99 (−33%) | 3.923 (−47%) | 8.85 (+9%) |
| P3 after gc | — | **3.820 (−49%)** | 4.85 (−35%) | **3.886 (−48%)** | 8.75; pruned 4.38 (−46%) |

| marginal bytes | A2 git | B2 phase 1 | B2 phase 0 | B phase 1 | B phase 0 |
|---|---|---|---|---|---|
| per extra ready ws, (P2−P1)/2 | 1,093 MB | **37.9 MB (−96.5%)** | 67 MB (−93.9%) | **28.1 MB (−97.4%)** | 35 MB |
| per ws from edit + rebuild, (P3−P2)/3 | 1.9 MB | 84 MB | 127 MB | 100 MB | 125 MB |

### Where the remaining bytes go

* **Rust B2 after gc (1.212 GB):** CAS 1.211 GB = shared `target/` content identical in all 3 workspaces (≈0.77 GB, stored once)
  + 438.5 MB exclusive to the 3 edited workspaces + 1.5 MB base source. jj repo 1.4 MB, headers 5 KB.
  Exclusive bytes per edited workspace (ws1, 151 MB): **110 MB linked artifacts in `deps/`** (the `app_server` binary is 101 MB and is relinked on any
  edit, plus the edited crate's rlib) and **41 MB rustc `incremental/`** session dirs. Trees: 0.2 MB.
  Before the edit, a ready workspace's marginal 17.8 MB is the one non-reproducible `libapp_core` rlib (8.4 MB) plus its
  incremental session data.
* **Rust B after gc (1.295 GB):** the snapshot base (≈1.25 GB) + 120–142 MB per edited workspace, made of the same deps + incremental split.
* **t3code B2 after gc (3.820 GB):** jj repo (git objects) 0.44 GB + CAS 3.378 GB. The CAS holds the clean base (0.33 GB), the pnpm store and
  `node_modules` content once (≈2.5 GB, the bulk), and 526.6 MB exclusive: pnpm-store's own 69 MB (index/metadata) and 149–160 MB per edited workspace.
  Of each workspace's exclusive bytes, **117 MB are rebuilt `dist/` bundles** (web + server, which change on any edit), 23 MB are vp's task-cache
  SQLite db (`node_modules/.vite/task-cache/…/cache.db`, rewritten whole), 3.4 MB are `tsbuildinfo` files, 2.5 MB is the jj tree_state, and 2.7–13.7 MB are tree objects.
* **t3code B (3.886 GB):** same structure; the snapshot base includes the installed and built tree.

So the remaining cost is almost all **build output that genuinely differs per workspace after an edit** (relinked binaries, bundles, incremental caches).
Phase-0 overheads are gone: the native base copy, JSON overlays, 4 KiB rounding, and path-dependent output bytes.

## 5. Times (ms, wall clock)

### Rust

| step | A2 git | B2 phase 1 | B2 phase 0 | B phase 1 | B phase 0 |
|---|---|---|---|---|---|
| base prep (once) | git clone <1 s | jj clone 268 + `import --move` 12 | jj clone + import 14 | + prep ws build 7,088 + snapshot 3 + rm 25 | native build 6,490 + import 135 |
| create ws | 7–9 | 91–132 | 70–93 | 77–93 | 69–72 |
| `jj st` | — | 11–12 | 8–10 | 9–10 | 8 |
| cold build | 6,524–6,535 | 7,066–7,188 (**+8–10%**) | 6,759–6,910 (+4–6%) | inherited: 81–112, 0 units | 62–67 |
| **first rebuild after edit** (ws1/ws2/ws3) | **425 / 276 / 406** | 760 / 541 / 723 (×1.8) | 496 / 320 / 473 (×1.17) | **785 / 532 / 704 (×1.8)** | 1,479 / 1,024 / 1,451 (×3.5) |
| no-op build | 45–47 | 78–81 | 52–56 | 76–82 | 53–55 |
| `aivs gc --full` / `verify` | — | 40 / 64 | 54 / 77 | 26 / 67 | 7 / 66 |

**Regression, candidly.** The stable path made every sub-second operation slower than phase 0's per-workspace path:
rebuild ×1.8 vs git (phase 0 B2: ×1.17), no-op +70% (phase 0: +15%), cold build +8–10% (phase 0: +4–6%).
Measured cause: dentries under `<mnt>/ws` have to be revalidated with the daemon on every path walk, because the kernel dcache is
shared by all workspaces and the inode a name resolves to depends on the caller.

| supplementary (ws1, app-core edit, warm) | lookups (no-op) | rebuild | no-op |
|---|---|---|---|
| git native | — | 425 | 46 |
| aivs per-ws path `<mnt>/ws2` | 324 | 327–500 | 52 |
| aivs stable path `<mnt>/ws`, default | 8,303 | 632–677 (649–835 incl. first) | 76–80 |
| + `--threads 32` | | 634–650 | 73–95 |
| + `--stable-dir-ttl 1` | | 632–669 | 72–103 |

Daemon handler time is small (≈1.4 µs per lookup). The cost is the FUSE round trip ×45k lookups per rebuild. So phase 1 trades the
phase-0 first-edit penalty (×3.5) for a smaller, permanent stable-path tax (×1.5–1.8 on sub-second builds, ≈+30 ms on no-ops). Under the per-workspace path, phase-1
speed is the same as phase 0. The fix that would remove the tax is a per-process mount namespace, where `aivs run` bind-mounts `<mnt>/wsN` onto `<mnt>/ws`.
It is blocked on this host by the AppArmor userns restriction (it needs root or a policy change).

### t3code

| step | A2 git | B2 phase 1 | B2 phase 0 | B phase 1 | B phase 0 |
|---|---|---|---|---|---|
| clone / import (once) | clone ≈7.1 s | jj clone 8,147 + `import --move` 238 | 8,104 + 328 | 8,070 + 236; prep install 12,455, typecheck 14,444, build 9,096, snapshot 72 | prep + import 2,213 |
| create ws | 1,013–1,043 | 104–206 | 120–125 | 99–131 | 170–259 |
| `jj st` | — | 313–420 | 73–87 | 340–356 | 70–77 |
| install | ws1 10,761 (cold store) / 670 | ws1 12,138 / **3,609–3,864** | 14,600 / 5,475–5,803 | **485–488** (no-op) | 834–884 |
| typecheck | 11,569–11,662 | 14,280–14,694 (+24%) | 12,196–15,873 | 5,399–5,453 (inherited vp cache) | 3,281–3,315 |
| build | 5,785–5,850 | 8,849–9,116 (**+53%**) | 6,771–7,316 | 8,877–8,967 | 6,629–6,688 |
| re-typecheck after edit | 11,595 / 4,570 / 11,568 | 15,047 / 6,867 / 15,453 | 12,454 / 6,375 / 13,815 | 14,823 / 6,682 / 15,174 | 12,016 / 4,892 / 11,868 |
| rebuild after edit | 5,802–5,909 | 8,940–9,065 | 6,649–6,807 | 8,706–9,123 | 6,520–6,691 |

Improvements: install in ws2/ws3 is 1.5× faster than phase 0 (cross-workspace links instead of the EXDEV copy fallback, though still 5× git),
and workspace creation is 10× faster than `git worktree add`. Regressions from the stable path: `vp build` +30% vs phase 0 (+53% vs git), `jj st` 4–5× slower
(it stats every tracked file, and each stat is a lookup round trip), and typecheck +24% vs git.

## 6. Commits

* `2e82c1a` phase1: stable per-process path, Merkle trees, packs, auto-gc, move-import (+ tests)
* this document, the benchmark scripts and raw results, and an op-counter debug aid (`setfattr -n user.aivs.stats <mnt>` dumps per-op counts and time to the daemon's stderr) are in the next commit.

## 7. How to reproduce

```
cargo build --release
tests/isolation.sh            # 110 checks, ~2 min
tests/fuse-integration.sh     # 39 checks
# git baseline
source bench/rust/env.sh; git clone --no-local $SRC $B/a2/main; bench/rust/armA2.sh
T=$HOME/aivs-bench/t3; git clone --no-local $HOME/t3code $T/a2/main && git -C $T/a2/main checkout dd14848153; bench/t3code/armA2.sh
# aivs (clone, import --move, mount, [prep+snapshot], 3 ws via `aivs run` at <mnt>/ws, P0..P3, gc --full, verify)
bench/phase1/aivs-arm.sh rust B2;   bench/phase1/aivs-arm.sh rust B
bench/phase1/aivs-arm.sh t3code B2; bench/phase1/aivs-arm.sh t3code B
```
