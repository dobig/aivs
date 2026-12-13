# aivs phase 1-ns: namespace stable path + gc safety

Branch `phase1-ns`, from `phase1` @ 3c2b0aa. Same machine, projects, arms and scripts as phase 1 (`docs/phase1-results.md`).
Raw logs are in `bench/phase1-ns/results/`.

> **Status: the namespace mode is implemented and measured.** The first pass was done without the AppArmor profile
> (`/etc/apparmor.d/aivs`), so every ns result was pending. Under Ubuntu's `kernel.apparmor_restrict_unprivileged_userns=1`,
> `unshare(CLONE_NEWUSER)` succeeds, but writing `/proc/self/setgroups` and `uid_map` is then denied. The profile is now loaded
> (the sysctl is still 1) and the ns columns below are measured with `$HOME/.local/bin/aivs`, a byte-identical copy of `target/release/aivs`.
> Inside `aivs run --mode ns`: `uid_map`/`gid_map` = `1000 1000 1`, `setgroups` = `deny`, `id` = uid/gid 1000, and the bind `/w1 → <mnt>/ws`
> (`fuse.aivs`) is visible in `/proc/self/mountinfo`. FUSE reads and writes work without `allow_other`.

## 1. What was implemented

| item | status | notes |
|---|---|---|
| `aivs run/shell --mode auto\|ns\|pid` | done | **ns**: `unshare(CLONE_NEWUSER\|CLONE_NEWNS)`, uid/gid mapped 1:1 to the caller (`setgroups deny`), `mount --make-rprivate /`, bind-mount (`MS_BIND\|MS_REC`) of `<mnt>/<ws>` onto `<mnt>/ws`, `cd`, exec. **pid**: the phase-1 path (env + registered session). **auto** (the default, or `$AIVS_RUN_MODE`): ns if possible, else pid, with a message on stderr saying why and how to fix it. `--mode ns` fails hard instead of falling back. Children get `AIVS_MODE=ns\|pid`. `src/nsrun.rs`. |
| safe probe | done | The namespace setup is first run in a forked child. Only if that fully works (unshare, maps, rprivate, bind) does the real process repeat it. This matters because under the AppArmor restriction `unshare` *succeeds* and only the uid_map write fails, which would otherwise leave the process stuck in an unmapped user namespace (uid 65534, no FUSE access). Unit test `nsrun::tests::probe_leaves_caller_untouched`. |
| gc pins open handles | done (**bug fixed**) | see section 3 |
| `tests/gc-safety.sh` | new | 87 checks (+ the ns path when available) |
| `tests/isolation.py` | extended | ns as a third access path in every case, plus case 8 (ns-specific) |
| bench | extended | `bench/phase1/aivs-arm.sh <rust\|t3code> <B2\|B> [pid\|ns]`, and FUSE op counts for one extra no-op build per arm |
| misc | | `--no-cd` was parsed as taking a value (it ate the next argument); fixed. Test knob `AIVS_TEST_COMMIT_DELAY_MS`. |

### Which stable path, and why `<mnt>/ws`

The namespace mode bind-mounts onto **`<mnt>/ws`**, the path the pid mode already serves, rather than a separate fixed path such as `$XDG_RUNTIME_DIR/aivs/ws`:

* **One path for both modes.** Build outputs and path-bound caches (rustc incremental, `tsbuildinfo`, vp's task cache) are byte-identical
  and interchangeable whichever mode built them. A base built in one mode can be inherited (arm B) by a workspace running in the other,
  and the fallback costs speed, never correctness or cache hits. `$XDG_RUNTIME_DIR` also embeds the uid and is missing in cron/ssh sessions.
* **The mountpoint is safe on FUSE.** The kernel lazily detaches mounts on a dentry whose revalidation fails. The daemon answers the
  root `ws` lookup with the same inode (`VID_BIT`) and a 60 s entry TTL for every caller, and never fails that lookup, so revalidation
  always succeeds. Below the mountpoint, the kernel walks `<mnt>/<ws>`'s own dentries, which are cached normally (attr/entry TTL 60 s).
* **Not visible outside.** The bind lives only in the private mount namespace. Outside, `<mnt>/ws` keeps its pid-mode behaviour
  (case 8 checks `/proc/self/mountinfo` and an unregistered process's ENOENT).

### Things checked by design (verified by tests once the profile is loaded: case 8)

* **FUSE access from the child user namespace** needs no `allow_other`. FUSE allows the caller when its user namespace is the
  mounter's or a descendant of it, and its kuid/kgid equal the mounter's. A 1:1 map keeps them equal.
* **Ownership.** The caller's own uid/gid are unchanged inside. Files owned by other users (e.g. root-owned `/usr`) show as
  `nobody`/`nogroup` (65534), because an unprivileged user namespace can only map the caller's own ids. setuid binaries (`sudo`)
  don't elevate inside.
* **Lifetime.** A mount namespace lives as long as any process is in it. Children, including daemons that detach (`setsid`,
  reparented to init), inherit it and keep their workspace view after `aivs run` exits. In pid mode, such a daemon depends on its environment.
* **Nesting.** `aivs run w2` inside w1's namespace creates a nested user+mount namespace and mounts w2 on top of w1's bind at `<mnt>/ws`. The outer namespace is unaffected.
* **Daemon control** (`aivs gc/verify/snapshot`, setxattr on the mount root) works from inside: the root is the same FUSE inode.

## 2. Same-path isolation suite

`tests/isolation.sh` now runs every case through **three** access paths: `<mnt>/wsN` (perws), `<mnt>/ws` pid mode (stable),
and `<mnt>/ws` namespace mode (ns, agents started with `aivs run --mode ns`). In case 2, the 8 concurrent writers rotate across the three paths.
New case 8 covers the namespace mode: AIVS_MODE and cwd, uid/gid and ownership, private namespaces, two ns agents doing
2 × 3,000 concurrent reads of the same path, no leak of the bind outside, unchanged pid-mode behaviour outside, nested `aivs run`, a detached
daemon outliving `aivs run`, the auto→pid fallback with its message, `--mode pid`, and daemon control from inside.

| run | result |
|---|---|
| without the AppArmor profile (`bench/phase1-ns/results/isolation-no-ns.txt`) | **110 / 111**: all phase-1 checks pass through perws + pid paths; the one failure is "namespace mode available" |
| with the profile, ns as third path (`bench/phase1-ns/results/isolation.txt`) | **189 / 189** (first run 188 / 189, see below) |

The one failure in the first run with the profile was a **test bug**, not an aivs bug. The nested-run check (case 8) printed the third `cat` and
`echo $AIVS_MODE` with no newline between them (`p.txt` has no trailing newline), so the line comparison failed even though every level saw
the right workspace. The fix: separate them, and also assert that the inner `aivs run w2` is itself in ns mode (`AIVS_MODE=ns` at both levels).

## 3. gc safety with open handles (new test) — bug found and fixed

`tests/gc-safety.sh`: in the **same** workspace, a process opens P. Then P is **unlinked** or **replaced via rename-over** while auto-gc
(1 s) and a tight `gc --full` loop run (≈2,400 gc runs per suite). The handle reads P many times over ≥3 s, and once more after two explicit
`gc --full`. Each read first drops the page cache (`POSIX_FADV_DONTNEED`), so the daemon serves it. The test then checks
that the store still physically holds the original bytes while the handle is open, and that they are collected after close (no leak).
Matrix: packed (10 KB) / loose (3 MB) × {committed; still hashing; hashing, then committed while open} × {unlink; rename-over} × {perws; pid stable; ns stable}.
The daemon runs with `AIVS_TEST_COMMIT_DELAY_MS=1500`, so "still hashing" is certain rather than a race.

**Finding (phase-1 code):** gc **did reclaim blobs that open handles still used**. The live set came only from workspace trees and bases, so once the
name was gone the object was swept: loose files were deleted, and pack records were dropped during compaction. **12 of 87 checks failed** against a phase-1 gc
(all committed cases and loose committed-while-open, through both paths: "found in store: None"). Reads themselves stayed correct, but only because of
unlinked-inode semantics: the handle holds an fd to the deleted loose file, or an `Arc` of the old pack's fd. That is accidental, not designed:
any path that reopens by hash would break, and the store no longer accounted for bytes still in use.

**Fix (`Shared::gc`):** before sweeping, gc adds every open object handle's hash to the live set. Read-only handles now record the hash they
opened. For open upper-file handles, gc also passes their `(dev, ino)` to `Store::sweep`, which keeps a loose object whose inode
matches. That covers the case where the upper file is renamed into the store by a commit that lands while the handle is open. After close, the next gc
collects the object. `last-gc.json` reports `pinned_by_handles`.

| run | result |
|---|---|
| phase-1 gc (pinning disabled, same test) | 75 / 87: 12 × "gc kept the object while the handle is open" failed |
| fixed (`bench/phase1-ns/results/gc-safety.txt`) | **87 / 87** (perws + pid paths) |
| fixed, + ns path (`bench/phase1-ns/results/gc-safety-ns.txt`) | **129 / 129** (87 + 42 through the ns path; 3,671 `gc --full` runs, none failed) |

The "still hashing" cases never depended on the store: the handle reads the upper file, which `drop_node` unlinks while the fd stays valid. They pass before and after.
The commit worker drops a stale upper once it sees that the node is gone.

## 4. Benchmarks

Same methodology as phase 1, re-run today for every arm, so all columns share conditions. git A2 and the pid-mode arms reproduce their phase-1 numbers
within a few percent. The new rows `ws1-noop-counted` are one extra no-op build in ws1, with the daemon's per-op counters reset before
it and dumped after it.

### Rust (rust-project, 147 units), ms

| step | A2 git | B2 pid | **B2 ns** | B pid | **B ns** |
|---|---|---|---|---|---|
| cold build (ws1/2/3) | 6,477 / 6,449 / 6,497 | 7,105 / 7,066 / 7,057 | **6,938 / 6,828 / 6,846** | inherited 111 / 84 / 105 | inherited **60 / 58 / 57** |
| first rebuild after edit | **437 / 280 / 404** | 767 / 509 / 723 | **519 / 341 / 486** | 776 / 543 / 721 | **519 / 332 / 486** |
| no-op build | 46–49 | 75–100 | **54–55** | 76–98 | **53–57** |
| FUSE lookups in one no-op | — | 9,037 | **324** | 9,037 | **324** |
| `jj st` | — | 10–12 | 9–11 | 9–10 | 9–10 |
| identical outputs ws1 vs ws2/ws3 (of 1,288) | — | 1,286 / 1,286 | **1,286 / 1,286** | 1,288 / 1,288 | **1,288 / 1,288** |

| disk (GB) | A2 git | B2 pid | B2 ns | B pid | B ns |
|---|---|---|---|---|---|
| P1 1 ws ready | 0.898 | 1.253 | 1.253 | 1.251 | 1.253 |
| P2 3 ws ready | 2.688 | 1.288 | 1.288 | 1.252 | 1.253 |
| P3 edited + rebuilt | 2.771 | 1.693 | 1.693 | 1.657 | 1.658 |
| after gc --full | — | 1.212 | 1.212 | 1.295 | 1.295 |

### t3code, ms

| step | A2 git | B2 pid | **B2 ns** | B pid | **B ns** |
|---|---|---|---|---|---|
| `jj st` | — | 336–424 | **76–77** | 355–380 | **78–89** |
| install | 9,917 (cold) / 692–696 | 12,701 / 3,818–3,934 | 13,151 / 4,771–4,897 | 501–522 | **391–405** |
| typecheck | 11,596–11,630 | 14,329–14,646 | **11,825–12,132** | 5,491–5,591 | **3,214–3,329** |
| build (`vp build`) | 5,764–5,777 | 8,877–9,116 | **6,540–6,704** | 8,772–8,896 | **6,455–6,540** |
| re-typecheck after edit | 11,586 / 4,551 / 11,561 | 15,196 / 6,687 / 15,276 | **12,007 / 4,904 / 12,176** | 15,201 / 6,458 / 15,060 | **11,931 / 4,740 / 11,904** |
| rebuild after edit | 5,781–5,911 | 9,180–9,372 | **6,614–6,734** | 8,862–9,189 | **6,519–6,588** |
| no-op build | — | 8,974–9,135 | **6,541–6,740** | 8,684–8,838 | **6,448–6,567** |
| FUSE lookups in one no-op build | — | **1,251,636** | **51,749** | 1,252,937 | **61,668** |
| identical dist files ws1 vs ws2/ws3 (of 4,205) | — | 4,199 / 4,201 | 4,197 / 4,199 | 4,201 / 4,199 | 4,199 / 4,197 |

| disk (GB) | A2 git | B2 pid | B2 ns | B pid | B ns |
|---|---|---|---|---|---|
| P1 | 5.264 | 3.522 | 3.523 | 3.571 | 3.568 |
| P2 | 7.450 | 3.599 | 3.623 | 3.627 | 3.629 |
| P3 | 7.456 | 3.856 | 3.867 | 3.914 | 3.940 |
| after gc --full | — | 3.820 | 3.833 | 3.881 | 3.886 |

The no-op counter confirms the phase-1 diagnosis. A t3code no-op `vp build` costs 1.25 M FUSE lookups (≈1.8 s of daemon handler time
alone, plus a round trip each) in pid mode.

**FUSE ops in one no-op build, pid vs ns** (`ws1-noop-counted`):

| op | Rust pid (B2 / B) | Rust ns (B2 / B) | t3code pid (B2 / B) | t3code ns (B2 / B) |
|---|---|---|---|---|
| lookup | 9,037 / 9,037 | **324 / 324** | 1,251,636 / 1,252,937 | **51,749 / 61,668** |
| getattr | 303 / 303 | 452 / 452 | 27,068 / 27,149 | 34,455 / 25,843 |
| open | 477 / 477 | 477 / 477 | 30,267 / 30,279 | 30,242 / 30,243 |
| read | 393 / 393 | 0 / 0 | 13,958 / 13,926 | **2 / 2** |
| readdir | — | — | 6,922 / 6,922 | 6,922 / 6,922 |
| lookup handler time | 12.4 / 6.2 ms | 0.2 / 0.2 ms | 1,796 / 1,442 ms | 243 / 119 ms |

### Answer: is ns mode close to git speed?

* **Rust: yes.** The no-op build is 53–57 ms vs git 46–49 ms (pid: 75–100). The first rebuild after an edit is 332–519 ms vs git 280–437 ms, ≈ +20 %
  (pid: +75 %). The cold build is 6.83–6.94 s vs git 6.45–6.50 s (+6 %). Lookups drop 28× (9,037 → 324), because the kernel's dentry cache now
  works under `<mnt>/ws`. Pid mode forces revalidation of every `ws` path.
* **t3code: close, not equal.** `vp build` / rebuild / no-op take 6.45–6.74 s vs git 5.76–5.91 s, ≈ +13 % (pid: +55 %). typecheck and re-typecheck
  are within 2–8 % of git (11.8–12.2 s vs 11.6 s, and 4.7–4.9 s vs 4.55 s). With arm B, the inherited tsbuildinfo makes the first typecheck 3.2–3.3 s, 3.5× faster than git.
  `jj st` goes from 336–424 ms to 76–89 ms. Lookups drop 20–24× (1.25 M → 52–62 k), and almost no reads reach the daemon (page cache kept).
  What is left is ~30 k open + ~30 k getattr round trips per build. The opens are not cached (no `FOPEN_KEEP_CACHE`/open caching across processes).
* **Outputs stay byte-identical** to the pid-mode runs. Rust: 1,288/1,288 in B. In B2, 2 files differ, as in pid mode: `libapp_core.rlib` and its copy in `deps/`, where independent cold builds
  of that crate are not reproducible. t3code: 4,197–4,199 of 4,205. The 6–8 that differ are vite `.js.map` source maps (each one twice: in `apps/web/dist` and its copy
  in `apps/server/dist/client`), as in pid mode (4–6 differ there). (Corrected: this table used to say 1,288 for B2 pid ws3. The raw log has 2 differing files.)
* **Disk is unchanged** vs pid mode (within 0.03 GB in every phase), still 2.1× (Rust) and 2.1× (t3code) less than git at P2.

## 5. Remaining problems / caveats

* **pnpm install into a fresh workspace (B2) is still slow** in ns mode: 4.8 s vs git 0.69 s (pid 3.9 s). It is write-bound (hardlinks from the
  `pnpm-store` workspace into node_modules, plus creating every file through FUSE), not lookup-bound, so ns mode doesn't help. Arm B (inherit a
  base with node_modules) avoids it: 0.39–0.41 s.
* **t3code builds remain ~13 % slower than git**, dominated by FUSE `open`/`getattr` round trips (~65 k per build). Candidates:
  `FOPEN_KEEP_CACHE` + open caching for read-only base objects, longer attr TTL for immutable base files, or passthrough (`--passthrough`) for opens.
* **The namespace mode needs the AppArmor profile** on Ubuntu ≥ 23.10 (or `kernel.apparmor_restrict_unprivileged_userns=0`).
  The profile attaches to the binary's real path, so the binary must be **copied**, not symlinked, to `$HOME/.local/bin/aivs`. Re-copy after each build:
  the scripts compare it with `target/release/aivs` and warn or refuse if they differ.
* Shared daemons that outlive a workspace switch see their *own* namespace's workspace (sccache server, Bazel/Gradle/turbo/nx daemons
  reached over a socket or TCP from another workspace). That is the same in pid mode. Run such daemons per workspace.
* Inside the namespace, other users' files show as `nobody` and setuid doesn't elevate (see section 1).
* Not tested: reopening an unlinked open file through `/proc/self/fd/N` (the kernel sends OPEN for a node the daemon has already dropped).
