# aivs phase 1-ns: namespace stable path + gc safety

Branch `phase1-ns`, from `phase1` @ 3c2b0aa. Same machine, projects, arms and scripts as phase 1 (`docs/phase1-results.md`).
Raw logs are in `bench/phase1-ns/results/`.

> **Status: the namespace mode is implemented but not yet measured.** The AppArmor profile that allows
> `$HOME/.local/bin/aivs` to create user namespaces (`/etc/apparmor.d/aivs`) was not loaded while this work was done.
> Ubuntu's `kernel.apparmor_restrict_unprivileged_userns=1` lets `unshare(CLONE_NEWUSER)` succeed, but then denies writing
> `/proc/self/setgroups` and `uid_map`. So `aivs run --mode ns` refuses, and `--mode auto` falls back to pid mode with a message.
> Every result below that needs the namespace mode is marked **pending**; nothing in this document is estimated.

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
| with the profile, ns as third path | **pending** |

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
| fixed, + ns path | **pending** |

The "still hashing" cases never depended on the store: the handle reads the upper file, which `drop_node` unlinks while the fd stays valid. They pass before and after.
The commit worker drops a stale upper once it sees that the node is gone.

## 4. Benchmarks

Same methodology as phase 1, re-run today for every arm, so all columns share conditions. git A2 and the pid-mode arms reproduce their phase-1 numbers
within a few percent. The new rows `ws1-noop-counted` are one extra no-op build in ws1, with the daemon's per-op counters reset before
it and dumped after it.

### Rust (rust-project, 147 units), ms

| step | A2 git | B2 pid | **B2 ns** | B pid | **B ns** |
|---|---|---|---|---|---|
| cold build (ws1/2/3) | 6,477 / 6,449 / 6,497 | 7,105 / 7,066 / 7,057 | pending | inherited 111 / 84 / 105 | pending |
| first rebuild after edit | **437 / 280 / 404** | 767 / 509 / 723 | pending | 776 / 543 / 721 | pending |
| no-op build | 46–49 | 75–100 | pending | 76–98 | pending |
| FUSE lookups in one no-op | — | 9,037 | pending | 9,037 | pending |
| `jj st` | — | 10–12 | pending | 9–10 | pending |
| identical outputs ws1 vs ws2/ws3 | — | 1,286 / 1,288 | pending | 1,288 / 1,288 | pending |

| disk (GB) | A2 git | B2 pid | B2 ns | B pid | B ns |
|---|---|---|---|---|---|
| P1 1 ws ready | 0.898 | 1.253 | pending | 1.251 | pending |
| P2 3 ws ready | 2.688 | 1.288 | pending | 1.252 | pending |
| P3 edited + rebuilt | 2.771 | 1.693 | pending | 1.657 | pending |
| after gc --full | — | 1.212 | pending | 1.295 | pending |

### t3code, ms

| step | A2 git | B2 pid | **B2 ns** | B pid | **B ns** |
|---|---|---|---|---|---|
| `jj st` | — | 336–424 | pending | 355–380 | pending |
| install | 9,917 (cold) / 692–696 | 12,701 / 3,818–3,934 | pending | 501–522 | pending |
| typecheck | 11,596–11,630 | 14,329–14,646 | pending | 5,491–5,591 | pending |
| build (`vp build`) | 5,764–5,777 | 8,877–9,116 | pending | 8,772–8,896 | pending |
| re-typecheck after edit | 11,586 / 4,551 / 11,561 | 15,196 / 6,687 / 15,276 | pending | 15,201 / 6,458 / 15,060 | pending |
| rebuild after edit | 5,781–5,911 | 9,180–9,372 | pending | 8,862–9,189 | pending |
| no-op build | — | 8,974–9,135 | pending | 8,684–8,838 | pending |
| FUSE lookups in one no-op build | — | **1,251,636** | pending | 1,252,937 | pending |
| identical dist files ws1 vs ws2/ws3 | — | 4,199 / 4,201 of 4,205 | pending | 4,201 / 4,199 | pending |

| disk (GB) | A2 git | B2 pid | B2 ns | B pid | B ns |
|---|---|---|---|---|---|
| P1 | 5.264 | 3.522 | pending | 3.571 | pending |
| P2 | 7.450 | 3.599 | pending | 3.627 | pending |
| P3 | 7.456 | 3.856 | pending | 3.914 | pending |
| after gc --full | — | 3.820 | pending | 3.881 | pending |

The no-op counter confirms the phase-1 diagnosis. A t3code no-op `vp build` costs 1.25 M FUSE lookups (≈1.8 s of daemon handler time
alone, plus a round trip each) in pid mode.

## 5. Remaining problems / caveats

* **The namespace mode needs the AppArmor profile** on Ubuntu ≥ 23.10 (or `kernel.apparmor_restrict_unprivileged_userns=0`).
  The profile attaches to the binary's real path, so the binary must be **copied**, not symlinked, to `$HOME/.local/bin/aivs`. Re-copy after each build:
  the scripts compare it with `target/release/aivs` and warn or refuse if they differ.
* Shared daemons that outlive a workspace switch see their *own* namespace's workspace (sccache server, Bazel/Gradle/turbo/nx daemons
  reached over a socket or TCP from another workspace). That is the same in pid mode. Run such daemons per workspace.
* Inside the namespace, other users' files show as `nobody` and setuid doesn't elevate (see section 1).
* Not tested: reopening an unlinked open file through `/proc/self/fd/N` (the kernel sends OPEN for a node the daemon has already dropped).
