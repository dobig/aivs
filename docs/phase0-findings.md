# aivs — Phase 0 feasibility spike: findings

Date: 2026-12-12 · Branch `spike/phase0` · Prototype: `src/` (≈1.9k lines of Rust) · Demo: `demo/demo.sh`

## TL;DR

* **It works without root on ext4.** A single unprivileged FUSE mount (via the setuid `fusermount3`)
  serves every workspace as a top-level directory. Each workspace is a shared, immutable base manifest
  plus a sparse per-workspace overlay, and all file content (sources *and* `target/` outputs written by
  cargo inside workspaces) lives in one BLAKE3 content-addressed store. `aivs verify` re-hashes the
  whole store and proves **no content is stored twice** (0 duplicates in every run, including 8
  concurrent builds).
* **Workspace creation is O(1)**: about 0.5 ms for the filesystem part (10,000 workspaces in 4.6 s, about 0.8 KB of
  metadata each). With full jj registration it's **73–90 ms**, flat from 1 to 1,000 workspaces, and almost
  all of that is the `jj` process.
* **jj integration without materializing files**: `jj workspace add --sparse-patterns empty`, then adopt the
  base checkout's `tree_state`. jj trusts its stat cache because the FUSE view presents identical
  sizes and mtimes, so nothing is re-hashed. `jj st` takes 11 ms vs 10.6 ms native and correctly detects edits.
* **Speed vs native ext4** on the jj repo (418 cargo units, 5 GB `target/`), final config (2 FUSE threads + writeback cache):
  no-op `cargo build` **1.21×** (121 vs 100 ms), one-file edit + rebuild **1.12–1.18×**, `jj` commands ≈1.0–1.15×.
* **Cargo relocation**: a prebuilt `target/` at a new absolute path stays **100% Fresh** (no rebuild),
  but **rustc's incremental cache is path-dependent**: the *first* edit in a new workspace costs a
  non-incremental recompile of the edited crate and its dependents (jj-lib edit: 17.5 s vs 2.9 s at the original
  path). `--remap-path-prefix` does not fix this. A stable path needs mount namespaces, which
  Ubuntu's AppArmor policy blocks for unprivileged users.
* **Bytes per workspace after an edit + rebuild are the real problem**, not the checkout. Whole-file CAS
  shares everything that's unchanged, but a jj-lib edit rewrites ~0.5–3 GB of rlibs, binaries and incremental
  caches, depending on the dev profile (see the table below). The best measured setting is 487 MB per edited
  workspace; content-defined chunking would cut this by a further ~73% (measured offline).

## Environment

Ubuntu 26.04.1, kernel 7.0.0-43, `/home` on **ext4**, 32 cores, 245 GB RAM. rustc/cargo 1.99.1,
jj 0.48.0 (musl release binary in `~/.local/bin`), fuser 0.19 (pure Rust, no libfuse), fusermount3 3.18.2.
Benchmark repo: **jj itself** (`jj-vcs/jj` @ 8918d84a7), 787 tracked files / 16 MB of source; dev build
`target/` = 4.8–5.1 GB, cold build 43 s. The demo uses ripgrep (392 MB `target/`).
All scratch data is under `$HOME/aivs-bench`.

## What is and isn't available without root (this machine)

| Mechanism | Result |
|---|---|
| `/dev/fuse` + `fusermount3` | ✅ `crw-rw-rw-`, setuid helper; mounting as a normal user works |
| Reflink (`FICLONE`) on ext4 `/home`, tmpfs `/tmp`, `/dev/shm` | ❌ `EOPNOTSUPP` (`aivs reflink-probe`) |
| XFS/btrfs loop image | `mkfs` works unprivileged, but **mounting needs root** → reflink backend untested (code path + probe + unit test only). The user is in the `docker`/`lxd` groups, which is root-equivalent; deliberately not used. |
| Unprivileged user / mount namespaces | ❌ `apparmor_restrict_unprivileged_userns=1`; writing `uid_map` → EPERM. No bind mounts, no overlayfs-in-userns, no "stable path" via namespaces |
| FUSE passthrough (kernel 6.9+) | Kernel advertises `FUSE_PASSTHROUGH`, but `FUSE_DEV_IOC_BACKING_OPEN` → **EPERM: needs `CAP_SYS_ADMIN`**. Not usable unprivileged; the daemon detects this and falls back. |
| `fusermount3` `mount_max` (default 1000) | Not an issue: aivs uses **one** mount for all workspaces |

## Prototype architecture (what was built)

```
AIVS_HOME/
  store/objects/ab/cdef…   immutable blobs, file name = BLAKE3(content), mode 0444
  store/tmp/               per-node "upper" files being written
  bases/<name>.json        base manifest: pre-order node array, children sorted (shared via Arc)
  ws/<name>.json           per-workspace overlay: only overridden nodes
<mnt>/<ws>/…               one FUSE mount; mkdir at the top = new workspace, rmdir = delete it
```

* **Base**: `aivs import <name> <dir> --jj` snapshots a *built* checkout (excluding `.jj`/`.git`) into the
  CAS in parallel (7,667 files / 7.9 GB logical → 5.4 GB of blobs in 0.84 s with a warm page cache; cargo's
  hard-linked uplifted binaries dedup automatically).
* **Overlay**: node indices `< 2^39` are base nodes and `>= 2^39` are workspace-owned; inode = `(slot+1)<<40 | idx`.
  A base node is copied into the workspace's map only when it is modified (attrs, content, or directory
  entries). Creating a workspace allocates an empty map and binds the shared base: **no per-path work**.
  Renames, including of base directories, move a single map entry. Hard links are the same node index under two names
  (`nlink`).
* **Writes**: open-for-write or create → per-node upper temp file (copy-up only when not truncating). On release
  of the last writer the daemon returns immediately and queues the file to a **commit pool** (8 threads, BLAKE3,
  mmap+rayon for ≥1 MB). The commit hashes the file, then `link()`s it into `objects/` (EEXIST → content already stored →
  drop the temp) and repoints the node. Until then the node is served from the upper file. A generation counter
  discards stale commits if the file was reopened. Uncommitted uppers are persisted and re-queued on restart.
* **Metadata is per path, content is shared**: mode/mtime/size live in the node, so two workspaces can share a blob
  with different mtimes, and cargo's mtime fingerprints keep working.
* **GC**: mark (all bases + all workspace nodes) & sweep, under a write lock that excludes in-flight commits.
  Triggered via `aivs gc` (`setxattr user.aivs.gc` on the mount root) or offline.
* **Verify**: `aivs verify` re-hashes every blob (32 threads), checks name == content hash and that no content occurs twice,
  that every reference resolves, and reports garbage, uncommitted uppers, logical vs physical, and per-workspace exclusive bytes.
* **Kernel caching**: 60 s entry/attr TTL, `FOPEN_KEEP_CACHE` for blob-backed opens, `FOPEN_CACHE_DIR`-style
  snapshotted readdir, 1 MB max_write/readahead, parallel dirops, writeback cache (default on), cloned `/dev/fuse`
  fds per thread.
* **Reflink backend** (`src/reflink.rs`): `FICLONE` (Linux) / `clonefile` (macOS) tree clone preserving modes and mtimes,
  plus `reflink-probe` for auto-detection. Implemented but **not benchmarked** (no reflink filesystem available without root).

## jj integration

Cheapest correct registration found (`aivs new <ws> --jj-repo <base checkout>`):

1. `mkdir <mnt>/<ws>` creates an **empty, unbound** workspace (jj requires an empty destination).
2. `jj workspace add --name <ws> --sparse-patterns empty -r <base @ commit> <mnt>/<ws>` writes only `.jj/` (≈5 small files)
   through the mount. jj records the workspace path relative to the repo, so it must run against the final path.
3. `setxattr user.aivs.bind <base>` places the base tree under the existing `.jj/`.
4. Copy the base checkout's `.jj/working_copy/tree_state` (full sparse patterns + per-file stat cache + tree id) over the
   new one. The FUSE view reports identical sizes and mtimes, and the file is newer than every file it describes, so jj does
   **not** re-hash anything. The new working-copy commit has the same tree as the base's `@`.

Use a **non-colocated** repo: in a colocated repo `jj workspace add` also creates a git worktree for every workspace.

| (10 runs each) | native base checkout | FUSE workspace (1,000 others exist) |
|---|---|---|
| `jj st` | 10.6 ms | 10.4–11.0 ms |
| `jj diff --stat` | 10.5 ms | 12.1 ms |
| `jj new` | 43.7 ms | 41.2 ms |
| `jj log` (default revset) | 36.7 ms | 41–60 ms |

Correctness: after editing `README.md` in a workspace, `jj st` reports `M README.md`; `jj new` and `jj describe` work.

**Scaling problems in jj (not aivs):** each `jj workspace add` is one operation that stores a full view containing
*every* workspace's working-copy commit, so total view storage is **O(N²)**. Measured: the repo grew 56 → 124 MB for 1,000
workspaces (views up to 59 KB each, 68 MB in total), which extrapolates to about 3 GB at 10k. Also, default `jj log` lists every
workspace's working-copy commit (2,027 lines at 1,000 workspaces).

## Cargo relocation

| Scenario (jj repo, dev profile) | Result |
|---|---|
| `cp -a` a built tree to a new absolute path, `cargo build` | **418/418 units Fresh**, 0.10 s (mtimes preserved ⇒ fingerprints valid) |
| Same, through an aivs FUSE workspace | 418/418 Fresh (after hard-link support, see below) |
| First jj-lib edit at the **new** path | **17.5 s** (vs **2.9 s** at the original path; `CARGO_INCREMENTAL=0` gives 13.6 s) |
| Second edit at the new path | 2.95 s (incremental cache now matches the new path) |
| `RUSTC_WRAPPER` adding `--remap-path-prefix=<ws>=/aivs/ws`, base rebuilt with it | first edit still 17.5 s: the remap value is a *tracked* option and differs per workspace |
| `profile.trim-paths` | unstable on cargo 1.99 |

So the incremental cache is reused only at the same absolute path. Without root, a stable path is not available
through namespaces on this distro. However, the path remap wrapper (`aivs-rustc-wrapper` symlink → `aivs`) **does make build
outputs byte-identical across workspaces**: two workspaces making the same edit share one copy (exclusive 136 KB each,
vs 487 MB each without remap).

Gotcha found: cargo re-uplifts (hard-links) every final artifact on **every** build, and rustc's incremental cache uses hard links too.
Without `link()` support, cargo silently falls back to copying 64 binaries per no-op build (1.0 s instead of 0.1 s).
aivs now implements hard links.

## Speed: FUSE vs native ext4

jj repo, base built with the default jj dev profile (`NIX_JJ_GIT_HASH` pinned so jj's `build.rs` doesn't rebuild on VCS state).
Native comparison = a plain `cp -a` copy at a different path (same relocation penalty).

| | native | FUSE 16 thr | FUSE 1 thr | FUSE 2 thr + writeback (**default**) |
|---|---|---|---|---|
| `cargo build` no-op (median of 10) | 100 ms | 128 ms (1.28×) | 116 ms (1.16×) | **121 ms (1.21×)** |
| first edit jj-lib (relocated) | 17.45 s | 18.62 s (1.07×) | — | — |
| steady edit jj-lib | 2.94 s | 3.71 s (1.26×) | 3.82 s | **3.46 s (1.18×)** |
| steady edit jj-cli | 2.39 s | 3.01 s (1.26×) | 3.03 s | **2.67 s (1.12×)** |
| ripgrep over `lib/` + `cli/` | 13.2 ms | 12.2–13.7 ms | | |
| `tar` of source tree (800 files) | 9.2 ms | 42 ms cold / 21 ms warm | | |
| bulk read of `target/debug/deps` | ≈8 GB/s (warm) | 4.1 GB/s cold, ≈8 GB/s warm | | |

Other knobs: a 3600 s TTL didn't help (130 ms no-op). Thread count doesn't matter for builds; fewer threads are slightly better for
the stat-heavy no-op. Remaining no-op overhead ≈ OPEN/RELEASE round trips on about 1,000 fingerprint files; Phase 1 can remove them
with `FUSE_NO_OPEN_SUPPORT` (zero-open reads by inode) and readdirplus. Hashing is entirely off the hot path (async commit pool).

## Storage

### Creating workspaces (jj base: 7,667 files, 7.9 GB logical)

| N | time | disk |
|---|---|---|
| 1 (with jj) | 73–90 ms | ~5.5 KB overlay JSON + ~68 KB jj repo growth |
| 100 (with jj) | 8.25 s (82 ms/ws) | 0 blob bytes; .jj files dedup to shared blobs |
| 1,000 (with jj) | 86 ms/ws (flat) | 5.5 MB overlays + 68 MB jj repo |
| 10,000 (FS-only, measured) | **4.6 s total** | 8.2 MB overlays, 0 blob bytes |
| 10,000 (with jj, extrapolated) | ~14 min sequential | ~55 MB overlays + **~3 GB jj views (O(N²))** → needs batched registration |

Daemon with 11,010 workspaces: startup ≈100 ms, RSS ≈120 MB. Store totals at the end of the run: **87 TB logical in 36 GB physical**
(including 6 experimental bases and every build above).

### Bytes per workspace after "edit one jj-lib file + `cargo build`"

"Exclusive" = blobs referenced by this workspace only (not by any base or other workspace), measured with `aivs du` after GC.

| dev profile for workspace crates (deps already `line-tables-only`, opt 3) | 1st edit (relocated) | after 3 edits | edit time 1st / steady |
|---|---|---|---|
| C0 jj default (`debug = full`, incremental) | 2.60 GB | 3.01 GB | 18.4 s / 3.1–3.8 s |
| C1 `debug = "line-tables-only"`, incremental | 1.11 GB | 1.51 GB | 13.8 s / 2.5–3.1 s |
| **C2 `line-tables-only`, `CARGO_INCREMENTAL=0`** | **487 MB** | **487 MB** | 11.4 s / 9.1–11.3 s |
| C3 `debug = false`, no incremental | 356 MB | 356 MB | 10.4 s / 8.1–10.3 s |
| C4 `split-debuginfo = "unpacked"`, incremental | 1.82 GB | 2.23 GB | 18.3 s / 2.8–3.4 s |

* What makes up the C2 487 MB: jj-lib rlib (~65–190 MB), jj-cli rlib (162 MB), and the relinked 217 MB `jj` binary. A linked binary and an rlib
  are rewritten in full even for a one-line change.
* The incremental cache is what makes C0/C1 huge (a single `dep-graph.bin` is 181 MB) and it is **not deterministic**: 8
  workspaces making the same edit with path remap still added ~1.44 GB each. Without incremental and with remap, identical
  edits dedup completely.
* With a hypothetical stable path (measured natively by diffing CAS snapshots before/after an edit): C1 = 880 MB of new content per
  edit (and 2.7 s instead of 13.8 s); C2 = 487 MB. A stable path mainly buys **time**, not bytes.
* **Chunk-level dedup (FastCDC) of the rebuilt artifacts**, measured with `examples/chunkdiff.rs`: at 16 KiB average chunks the new `jj`
  binary is 54% identical to the old one, the jj-lib rlib 71% and the jj-cli rlib 98%. That's **445 MB → ~121 MB unique** (−73%).

### End-to-end demo (`demo/demo.sh`, ripgrep, 50 workspaces)

```
created 50 workspaces in 3792 ms
TOTAL logical 26.63 GB vs physical 413.8 MB  => 64.3x          INVARIANT OK
no-op build in ws001: 30 ms
ws002/ws003 (same edit) + ws004 (different edit), rebuilt with aivs-rustc-wrapper: ~1.0 s each
physical store growth for 3 edited+rebuilt workspaces: 165 MB  (ws002+ws003 share one copy)
re-hashed all blobs: mismatches = 0, duplicate contents = 0, dangling refs = 0   INVARIANT OK
rm ws004 + gc: 68 blobs / 27 MB freed, garbage 0                 INVARIANT OK
```

8 concurrent jj-lib rebuilds in 8 workspaces on one daemon: all succeeded in 35.9 s total (CPU-bound; a single one takes 18.4 s), with 6,395 commit-time dedup hits (9.4 GB) and the invariant intact.

## What did not work / needed root

* FUSE passthrough: EPERM without `CAP_SYS_ADMIN`.
* Mount namespaces / bind mounts / overlayfs: blocked by AppArmor's unprivileged-userns restriction.
* Reflink backend: no reflink filesystem without root, so it is only probed and unit-tested.
* `--remap-path-prefix` does not make the incremental cache relocatable; `trim-paths` is unstable.
* Initially `link()` returned EPERM, which made every no-op build copy 64 binaries. Fixed.

## Recommended Phase 1 architecture

1. **Backend auto-detection** at `aivs init`: `FICLONE`/`clonefile` probe → **reflink backend** (btrfs, XFS, bcachefs, ZFS ≥2.2, APFS);
   otherwise the **FUSE CAS overlay** (Linux, unprivileged). Reflink gives native speed but no automatic dedup of newly written
   identical files: add a background `FIDEDUPERANGE` pass keyed by the same BLAKE3 index (follow-up, not blocking).
   macOS: start with `clonefile` on APFS (every Mac has it); an EdenFS-style NFSv3 loopback server is the fallback, not the first step.
2. **Keep the FUSE design from this spike**: one daemon, one mount, workspaces as top-level directories, shared Arc base manifest,
   sparse overlay, async hash-on-release, generation-checked commits, mark & sweep GC, `aivs verify` as a CI test.
   Harden it: a durable overlay log (instead of JSON every 2 s), fsync semantics, xattrs, `RENAME_EXCHANGE`, an mmap'd manifest instead of
   JSON (the jj base is 1.5 MB of JSON), zero-open reads (`FUSE_NO_OPEN_SUPPORT`), readdirplus, and a control socket instead of xattrs.
3. **Chunked CAS for large files** (≥1 MB, FastCDC ~16 KiB): it's the biggest remaining storage win (~4× on rebuilt artifacts),
   and FUSE makes it transparent. Measure the read-path cost.
4. **Cargo policy** (per base, configurable): default to `debug = "line-tables-only"` plus the path-remap wrapper. Offer
   `incremental = false` for disk-bound fleets (487 MB per edited workspace, identical edits dedup) or incremental on
   for latency-bound ones (1.1–1.5 GB, 2.5–3 s steady edits).
5. **Stable path experiment**: make every workspace's files visible at one fixed path (e.g. `<mnt>/@`) and resolve it per
   *calling process* (FUSE request pid → process tree or session marker → workspace). That would give relocatable incremental caches
   (first edit 2.7 s instead of 13.8–17.5 s) and deterministic outputs without a wrapper, with no namespaces needed. Risky (pid reuse, processes
   started outside the agent), so prototype it first.
6. **jj at scale**: register workspaces in batches through jj-lib in one transaction (avoids O(N²) views), or register lazily on the first
   jj command. Hide other agents' working-copy commits from the default `log` revset. Periodically `jj op abandon` old operations and run `jj util gc`.

## Open risks

* **Page cache duplication**: without passthrough, every workspace's FUSE inode has its own page cache, so N agents linking
  against the same multi-GB rlibs cache N copies. Mitigations: passthrough where `CAP_SYS_ADMIN` is available (e.g. a packaged,
  `setcap`'d daemon, which would need a one-time privileged install), `direct_io` for large blobs, or a chunked store with a shared cache.
* **Per-edit growth** stays in the hundreds of MB per edited workspace even in the best profile. 10k agents that all edit and rebuild need
  terabytes without chunking and remap. Exclusive bytes must be surfaced, and stale workspaces must be GC'd aggressively.
* **One daemon is a single point of failure** for all workspaces. Crash recovery today relies on the 2 s-flushed JSON plus re-queued uppers.
* **The kernel caches can mislead**: with writeback cache the kernel owns mtime/size during writes. No-op builds stayed Fresh after
  edits in all runs, but this needs a stress test (mmap writers, `O_APPEND`, truncate races).
* **Non-cargo tools** (IDEs, file watchers via inotify, `git`) were not tested on the mount. inotify does not see changes made
  from other workspaces, but those are isolated by design anyway.
* jj's own workspace scaling (views, default log noise) is a dependency we don't control.

## Reproducing

```
cargo build --release && ln -sf aivs target/release/aivs-rustc-wrapper
AIVS_DEMO_DIR=~/aivs-demo N=50 demo/demo.sh          # end-to-end demo (ripgrep)
aivs import jj <built non-colocated jj checkout> --jj
aivs mount <mnt> &                                   # defaults: --threads 2, writeback on
aivs new ws1 --mnt <mnt> --base jj --jj-repo <checkout>
aivs verify --mnt <mnt>; aivs du --mnt <mnt>; aivs rm ws1 --mnt <mnt> --jj-repo <checkout>; aivs gc --mnt <mnt>
cargo run --release --example chunkdiff <old> <new> 16
```
Benchmark scripts used for this document are in `bench/` (they hard-code the spike machine's paths in `bench/env.sh`).
