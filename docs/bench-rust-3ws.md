# Bench: 3 git worktrees vs 3 aivs workspaces on a Rust project

Date: 2026-12-12 · aivs `spike/phase0` @ 3bb1bf3 (no POC changes) · Raw output: `bench/rust/*.txt` · Scripts: `bench/rust/`
· Same methodology as [bench-t3code-3ws.md](bench-t3code-3ws.md).

All numbers were measured on this machine. Nothing is extrapolated.
Project: the user's cargo workspace `rust-project` @ `105e075` (7 crates, 91 tracked files, 1.4 MB of tracked source,
the rest of the 56 MB on disk is untracked). It was cloned (`git clone --no-local` / `jj git clone --no-colocate`, committed HEAD only)
into `$HOME/aivs-bench/rust/`. The original was not modified. Machine: Ubuntu, kernel 7.0, ext4 `/home`, 32 cores, 245 GB RAM, rustc/cargo 1.99.1.

**What gets built.** `h3-engine`, `h3-sys`, `h3-server` and `h3-cli` depend on `objc2`/Metal and fail on Linux (`cc` can't compile `try_catch.m`),
in every arm and in a plain native clone. The Linux-buildable part is `cargo build -p app-core -p app-server -p app-parity`
(debug, the default `dev` profile, incremental on, `debug = full`): 147 units, a 893 MB `target/`, 6.5 s cold on 32 cores. That's
also what the original's own `target/` holds on this machine. The cargo registry (`~/.cargo/registry`) is shared, already populated, the same for every arm and not counted.

**Edits** (one line, a different one per workspace): ws1 `QUEUE_DEPTH 32→33` (app-core/src/http.rs), ws2 `MAX_TEXT_CHARS 7000→7001`
(app-server/src/planner.rs), ws3 `MAX_REDIRECTS 5→6` (app-core/src/media.rs). `app-core` is the only buildable crate with a
dependent (`app-server`), so ws1/ws3 recompile 2 units and ws2 recompiles 1.

## Result

Physical disk = `du -s -B1` (allocated blocks, hardlinks counted once) over everything the arm owns, in GB (10^9 bytes). For aivs this is
`du -x` over the arm directory: the store, overlay JSON, the jj repo, the native base checkout, but not the FUSE mount itself. % is vs A2 at the same point.

| | **A2** git: clean main + 3 worktrees, own `target/` each | **B2** aivs: clean base + 3 ws, each builds cold | **B** aivs: prebuilt base + 3 ws inherit `target/` | A3 git + shared `CARGO_TARGET_DIR` ⚠ |
|---|---|---|---|---|
| P0: before any workspace | 0.002 | 0.005 | 1.790 (native built base 0.895 + its CAS copy 0.894) | 0.002 |
| P1: 1 workspace ready | 0.898 | 1.258 (**+40%**) | 1.791 (**+99%**) | 0.898 |
| P2: 3 workspaces ready | 2.688 | 1.936 (**−28%**) | 1.791 (**−33%**) | 0.990 (wrong outputs, see below) |
| P2 after `aivs gc` (supplementary run B2x) | n/a | 1.534 (**−43%**) | n/a | |
| P3: 3 edited + rebuilt | 2.771 | 2.341 (**−16%**) | 2.332 (**−16%**) | 0.990 (wrong outputs) |
| P3 after `aivs gc` | n/a | **1.618 (−42%)** | 2.330 (**−16%**) | |
| B "pruned": native base deleted, P3 + one more ws1 edit + gc | | | **1.467 (−47%)** | |

Cost of the workspaces alone (P − P0):

| | A2 git | B2 aivs | saving | B aivs | saving |
|---|---|---|---|---|---|
| 1 ready (P1−P0) | 0.895 GB | 1.254 GB | **−40%** (worse) | 0.13 MB | 99.99% |
| 3 ready (P2−P0) | 2.685 GB | 1.931 GB (1.530 after gc) | 28% (43% after gc) | 0.33 MB | 99.99% |
| 3 edited + rebuilt (P3−P0) | 2.769 GB | 2.336 GB (1.613 after gc) | 16% (**42%** after gc) | 0.541 GB | **80%** |
| **marginal per extra ready workspace**, (P2−P1)/2 | **895 MB** | 339 MB (≈319 MB after gc, see below) | **62% (64%)** | **0.10 MB** | **99.99%** |
| growth per workspace from edit + rebuild, (P3−P2)/3 | 28 MB | 135 MB | −380% | 180 MB | −550% |

**Bottom line.** On this Rust project, like for like (A2 vs B2, every workspace builds cold), aivs saves **16% of total disk before gc and 42% after gc**.
The marginal workspace costs 319–339 MB instead of 895 MB (**−62 to −64%**), not ~90%. The reason is not overlay metadata or block rounding (together <2 MB
per workspace). It is that **a cold cargo build in a different directory produces different bytes for ~36% of `target/`** (absolute paths compiled
into binaries, into some third-party rlibs via `OUT_DIR`, and into the incremental cache), so content addressing can't share them.
With a prebuilt base (B), an unedited workspace costs **0.1 MB** (99.99% saving), but each edit + rebuild adds 160–190 MB of exclusive output, and the
phase-0 setup keeps a full native copy of the built base (0.9 GB) next to the CAS. That's why B is +99% at 1 workspace and only −16% at P3. Without that copy (B pruned) it's −47%.
At this project size, git's fixed cost is almost zero (2.5 MB of history and source), so unlike t3code there's no big shared fixed cost to dilute anything:
these percentages are essentially per-workspace percentages.

### A3 (shared `CARGO_TARGET_DIR`) is smaller but **builds the wrong code**

All three worktrees map to the **same unit hashes**. Cargo hashes workspace members relative to the workspace root, so `app-core` in ws1, ws2 and ws3 is one
unit with one fingerprint and one output file. Consequences, all measured (`bench/rust/armA3.txt`):

* ws2/ws3 first build: 1.34 s, recompiling the 3 workspace members (overwriting ws1's outputs); 3rd-party deps are shared.
* After the three edits: ws1 rebuild compiled 2 units (1.35 s). **ws2 and ws3 rebuilds compiled 0 units in 46–48 ms**, and so did a second round.
  Their edited files were older than the fingerprint ws1's build had just written, so cargo reported them Fresh, and `target/debug/app-server`
  still contains ws1's code. ws3's `app-core` edit was never compiled. That's a silent wrong build, not just a slowdown.
* 3 parallel builds (one per worktree): every one printed `Blocking waiting for file lock` (3–5 times each), they ran one after another, 1.39 s
  wall-clock in total. Only the first to get the lock recompiled anything.

So A3's 0.99 GB isn't a usable baseline for agents editing different worktrees concurrently. It's shown only for scale.

## Marginal bytes per workspace: what exactly they are

Measured with `aivs du` and `bench/rust/analyze.py`, which walks every workspace overlay and classifies the blobs referenced by **that workspace alone**
(not by the base or any other workspace) by path. Allocated = `st_blocks × 512` of the blob files.

**B2, one ready (cold-built, unedited) workspace = 318.3 MB exclusive blobs + 0.41 MB overlay JSON + 0.07 MB jj repo growth** (supplementary run B2x at P2, after gc;
the three workspaces are identical to the byte, 755 exclusive blobs each):

| class | files | allocated | why it differs per workspace |
|---|---|---|---|
| binaries (`app-server` 101 MB, `app-parity` 20 MB; `deps/` copy and uplifted hardlink are one blob) | 2 | 121.0 MB | DWARF holds the absolute source and `target/` paths (`/…/mnt/wsN/…`) |
| incremental cache (`target/debug/incremental/`) | 541 | 88.0 MB | the session dir names and the dep graph contain path hashes; one per local crate |
| rlib | 12 | 81.6 MB | `serde_core`, `serde`, `libsqlite3-sys` compile in their absolute `OUT_DIR` (`grep -a mnt/ws1` finds it in the rlib). Their dependents `serde_json`, `axum`, `axum-core`, `reqwest` (32 MB), `rusqlite`, `safetensors`, `serde_path_to_error`, `serde_urlencoded`, and the local `app-core` then differ too, via the upstream crate hash/SVH |
| rmeta (same 12 crates) | 12 | 20.0 MB | same |
| proc-macro `.so` (`rustversion`) | 1 | 6.1 MB | its build script output path |
| dep-info `.d` | 167 | 1.5 MB | absolute paths in the text; 0.4 MB of it is 4 KiB block rounding |
| build-script outputs, `.jj` working-copy files | 20 | 0.1 MB | |
| **total** | **755** | **318.3 MB** (content 317.0 MB, so block rounding is only 1.3 MB) | |

Everything else, i.e. 704 blobs / 572 MB of 3rd-party rlibs, rmeta, proc-macro `.so`s, build scripts and fingerprints, is byte-identical across the three
cold builds and is stored **once**. That's where the 62–64% marginal saving comes from. Before gc, a cold build also leaves ≈134 MB per workspace of
unreferenced blobs (925 blobs / 400 MB for 3 builds at P2): files that were written, committed to the CAS and then deleted or rewritten during the build.
That's why P1 (1.258 GB) is *larger* than git's 0.898 GB. I didn't trace which build files these are.

**B2, one edited + rebuilt workspace = 336–350 MB exclusive** (P3, `bench/rust/B2-post.txt`): the same 12 rlibs/rmeta + `.so` + `.d`, both binaries (121 MB),
and an incremental cache that grew to 107–121 MB. The edit itself adds only 19–33 MB of exclusive bytes on top of the unedited 318 MB. Of the 135 MB/ws growth from P2 to P3, ≈107 MB is
superseded blobs that gc removes (garbage went from 400 MB at P2 to 721 MB at P3).

**B, one ready workspace = 0.10 MB**: 16 KB overlay JSON, 65 KB jj repo growth (`jj workspace add` operation + view), 20 KB of `.jj/working_copy` blobs (`tree_state`, `checkout`).
`cargo build` in it: 0 units compiled (all 147 Fresh at the new path), 62–67 ms.

**B, one edited + rebuilt workspace** (P3, `bench/rust/B-post.txt`):

| | ws1 / ws3 (app-core edit) | ws2 (app-server edit) |
|---|---|---|
| relinked binary `app-server` | 100.7 MB | 100.7 MB |
| incremental cache | 79.1 MB (418 files) | 59.1 MB (258 files) |
| `libapp_core` rlib + rmeta | 9.4 MB | n/a |
| `.d`, `.jj` | <0.1 MB | <0.1 MB |
| overlay JSON | 0.19 MB (938 overridden nodes) | 0.13 MB (603) |
| **exclusive total** | **189.2 MB** | **159.8 MB** |

The block rounding in B is 0.3–0.6 MB per workspace. ws1 and ws3 make different edits, so they share nothing (2 tiny shared blobs).

## Times (wall clock, ms)

| step | A2 git | B2 aivs (clean base) | B aivs (prebuilt base) | A3 git + shared target |
|---|---|---|---|---|
| clone / base prep (once) | `git clone` <1 s | `jj git clone` + `aivs import` 14 | base cold build 6,490 (native) + `aivs import` 135 | — |
| create workspace | `git worktree add` 7–9 | `aivs new --jj-repo` 70–93 | 69–72 | 7–10 |
| `jj st` in new ws | n/a | 8–10 | 8 | n/a |
| cold build (147 units) | 6,506–6,531 | 6,759–6,910 (**+4–6%**) | inherited: **62–67, 0 units** | ws1 6,500; ws2/3 1,344–1,348 (3 units) |
| rebuild after edit (ws1 / ws2 / ws3) | 434 / 272 / 393 | 496 / 320 / 473 (**+14–20%**) | **1,479 / 1,024 / 1,451** (×3.4–3.8) | 1,350 / **48 / 46 (nothing compiled: wrong)** |
| no-op build after that | 45–47 | 52–56 (+15–20%) | 53–55 | 44–45 |
| 2nd edit in ws1 (B pruned, cache now at this path) | | | 686 (×1.6 vs A2's first edit) | |
| `aivs gc` / `aivs verify` | | 54 / 77 (re-hash of all blobs) | 7 / 66 | |

* **First-edit incremental-cache path issue (phase 0): yes, it shows up in B.** The rebuild compiles the same 2/1/2 units as git, but takes 1.0–1.5 s
  instead of 0.27–0.43 s, because rustc's incremental cache was produced at `b/base` and doesn't match `b/mnt/wsN`. A second edit in the same workspace drops to 0.69 s.
  B2 doesn't have this problem: each workspace built its own cache at its own path.
* FUSE overhead in B2 is +4–6% on a cold build and +15–20% on the sub-second rebuilds and no-ops (absolute: +40–80 ms).
* Everything compiled with rc=0 in every arm. `jj diff --stat` in every aivs workspace showed exactly the one edited file. `target/` is ignored.

## What the remaining aivs bytes are

**B2 at P3 after gc = 1.618 GB:**

| component | bytes | notes |
|---|---|---|
| exclusive blobs, 3 workspaces | 1.037 GB | 336–350 MB each, path-dependent output (table above) |
| blobs shared by the 3 workspaces | 0.572 GB | one copy of the path-independent 3rd-party build output |
| base blobs (source) | 1.4 MB | |
| block rounding | 6.0 MB | 3,079 blobs; it's negligible here because cargo output is mostly large files |
| overlay JSON | 1.3 MB | ≈0.43 MB per workspace (2,069–2,084 overridden nodes: every `target/` entry) |
| jj repo + native clean base | 3.1 MB | |

**B at P3 after gc = 2.330 GB**: native built base 0.895 GB + CAS 1.432 GB (the imported base 0.894 GB + 0.537 GB exclusive from the 3 edits) + 2.2 MB jj/JSON.
Phase 0 needs the native checkout to import from and to host jj. Removing it (B pruned) gives 1.467 GB, and the workspaces keep working
(no-op build 76 ms, 0 units; a second edit + rebuild worked; `aivs verify` was OK).

**A2 at P3 = 2.771 GB** = 3 × (≈0.93 GB: 1.8 MB source + 893 MB `target/` + 19–33 MB of rebuild growth) + 0.9 MB `.git`.

## Why it is below 90% here, and what would change it

1. **Path-dependent build output.** 36% of a cold-built `target/` (318 of 889 MB) differs byte-wise between two directories. The whole-file CAS can't
   share any of it. Phase 0 showed the `aivs-rustc-wrapper` (`--remap-path-prefix`) makes rlibs and binaries byte-identical across workspaces. It was
   **not used here** (not the normal developer setup), and I haven't measured whether it also covers the `OUT_DIR` strings in serde/libsqlite3-sys.
   The incremental cache stays path-dependent either way (phase 0).
2. **Unreferenced blobs until gc.** A cold build leaves ≈134 MB per workspace of garbage (P1 is +40% over git because of it). The POC only runs gc on demand.
3. **Edits rewrite big files whole.** A one-line edit relinks a 101 MB binary and rewrites 60–80 MB of incremental cache. Git overwrites in place (28 MB growth per workspace);
   aivs keeps the base version and adds a new one (160–190 MB per edited workspace in B). Chunking (FastCDC, phase 0: −73% on rebuilt artifacts) is the lever here.
4. **No large fixed cost to dilute.** Unlike t3code (0.45 GB history + 2.9 GB pnpm store), this repo's VCS and source are 2.5 MB, so the totals are
   dominated by per-workspace `target/`, which is exactly where the path issue lives.
5. A shared `CARGO_TARGET_DIR` (A3) is not a valid alternative for concurrent agents: it's serialized by cargo's lock and silently reuses another
   worktree's artifacts.

## Correctness

* `aivs verify` at the end: **B2: 3,079 blobs, mismatches 0, duplicate contents 0, dangling refs 0. B: 2,671 blobs, 0 / 0 / 0. B pruned: 2,677 blobs, 0 / 0.
  INVARIANT OK in all.**
* Cargo fingerprints stayed valid across relocation (B: 147/147 Fresh at a new path, again after pruning the native base).
* Hardlinks: cargo's uplifted binaries and `libapp_core.rlib` are hardlinks of `deps/` files, and analyze.py shows them as one blob with two paths.

## Setup and exact commands

```bash
source bench/rust/env.sh        # B=$HOME/aivs-bench/rust, PATH with ~/.cargo/bin, build(), edit()
# A2 / A3: clean clone, then the script adds 3 worktrees, builds, edits, rebuilds, measures
git clone --no-local $SRC $B/a2/main; bench/rust/armA2.sh          # -> armA2.txt
git clone --no-local $SRC $B/a3/main; bench/rust/armA3.sh          # CARGO_TARGET_DIR=$B/a3/target -> armA3.txt
# B2: clean jj base, fresh AIVS_HOME
jj git clone --no-colocate $SRC $B/b2/base; AIVS_HOME=$B/b2/home $AIVS import rclean $B/b2/base --jj
bench/rust/armB2.sh                                                # mounts $B/b2/mnt, aivs new ws1..3 --jj-repo -> armB2.txt
AIVS_HOME=$B/b2/home: aivs du; analyze.py; aivs gc; aivs verify    # -> B2-post.txt
# B2x: same as B2 but stops at P2: du + analyze + gc at P2         # -> armB2x.txt
# B: built jj base
jj git clone --no-colocate $SRC $B/b/base; (cd $B/b/base && build); AIVS_HOME=$B/b/home $AIVS import rbuilt $B/b/base --jj
bench/rust/armB.sh; du/analyze/gc/verify                           # -> armB.txt, B-post.txt
# B pruned: unmount, delete b/base/* except .jj, remount, ws1 no-op build + 2nd edit + rebuild, gc, verify  -> B-pruned.txt
```

Disk used by the bench at the end (everything unmounted): `$HOME/aivs-bench/rust` = **8.38 GB**
(a2 2.6, a3 0.95, b 1.47 (pruned), b2 1.62, b2x 1.53 GB, logs 0.4 MB). Safe to delete with `rm -rf $HOME/aivs-bench/rust`.
