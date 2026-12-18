# macOS: macFUSE FSKit backend as an aivs transport — feasibility spike

Date: 2026-12-17. Machine: macOS 26.6.1 (25G76), Apple Silicon, SIP on, no sudo, macFUSE 5.4.0
(libfuse3 3.18.2). Test sources: `bench/fskit-spike/` (`pt_ll.c`, `run.sh`, `fskit_modules.swift`).

## Verdict

**Not usable on this Mac as it is now, and not a good fit for aivs even once it mounts.**

1. **Blocked on a user setting.** macFUSE's FSKit module is not enabled for this user, so every
   `-o backend=fskit` mount fails with `MFMount: File system extension not enabled`. Only the user
   can fix that in System Settings (see "User action"). Because nothing mounted, there are no
   functional or performance results.
2. **It cannot support aivs's stable path (`<mnt>/ws`, pid mode).** That design picks the
   workspace for each request from the caller's pid. Through FSKit, macFUSE sends `pid = 0`
   (and `uid = gid = 0`) in every request header. FSKit does not tell the file system which
   process made a call. From macOS 27, macFUSE ≥ 5.4 fills in the caller's euid/egid, but never
   the pid.
3. **No kernel-cache invalidation.** "The FUSE notification API is not supported, yet." aivs calls
   `inval_entry`, `inval_inode` and `expire_entry` whenever the daemon changes a tree outside a
   kernel operation: dedup, `jj` checkouts, stable-path heals, and keeping per-workspace views
   consistent. Without these, aivs would need TTL 0 everywhere and would lose the "daemon changes
   are visible at once" guarantee.
4. **Slower I/O.** The macFUSE wiki says FSKit I/O "is not on par" with the kext. 5.3.0 made reads
   up to 15× faster, but there are still known FSKit data-corruption workarounds on macOS 26 and
   27 (5.5.0 notes).

Recommendation: **don't build aivs's macOS backend on FSKit now.** Keep the kext path (branch
`fwai/macos-fuse-port`) for full fidelity. If a no-kext option is required, use the per-workspace
path mode only (no `<mnt>/ws`), with TTL 0. Do that on **fuser ≥ 0.20**, which now speaks
macFUSE's FSKit transport (MFMount) natively, so aivs keeps its `Filesystem` impl unchanged.
fuser 0.20 requires macOS 27 and macFUSE 5.5.0, so it is not possible on this Mac today.

## 1. How macFUSE 5 picks a backend

- The default backend is VFS (the kext). `-o backend=fskit` selects FSKit for each mount.
  libfuse3 holds the strings `backend=%s` and `fskit`. Source: macFUSE wiki,
  [FUSE Backends](https://github.com/macfuse/macfuse/wiki/FUSE-Backends) ("When specifying the
  mount-time option `-o backend=fskit`, macFUSE will use FSKit to mount the file system").
  `mount_macfuse --help` does not list `backend`, because libfuse handles that option.
- The FSKit path goes through `/Library/Filesystems/macfuse.fs/Contents/Frameworks/MFMount.framework`
  and the privileged helper `io.macfuse.app.launchservice.daemon` (running here). It does not use
  `mount_macfuse`.
- Two FSKit modules ship inside `macfuse.app/Contents/Extensions`:
  `io.macfuse.app.fsmodule.macfuse` (nonlocal) and `io.macfuse.app.fsmodule.macfuse-local`
  (`-o local`).
- Enabling them has two layers:
  - **PluginKit registration.** `pluginkit -mAvvv` lists both modules, and the nonlocal one shows
    `+`, so this layer is done. `macfuse install -c file-system-extensions [--force]` re-registers
    them, and MFMount also registers them on mount (5.1.2 notes).
  - **FSKit enablement.** This is a per-user list that System Settings writes to
    `~/Library/Group Containers/group.com.apple.fskit.settings/enabledModules.plist`. `fskitd`
    (running as root) reads it only at startup. Here it contains only `com.apple.fskit.{apfs,exfat,msdos,ftp}`
    and `com.apple.filesystems.util.ntfs`. `FSClient.fetchInstalledExtensions`
    (`bench/fskit-spike/fskit_modules.swift`) lists only Apple's modules. **The macFUSE modules
    are not enabled.**
- The fuser project enables the modules for CI without System Settings
  (`tests/macos_enable_fskit.sh`: append both ids to `enabledModules.plist`, then
  `sudo killall fskitd`). Their own warning: "not a supported Apple interface". It also needs
  sudo, so I did not do it.

### Documented FSKit backend limitations (macFUSE 5.x)

Sources: the [wiki](https://github.com/macfuse/macfuse/wiki/FUSE-Backends),
[release notes](https://github.com/macfuse/macfuse/releases), and fuser 0.20 README/CHANGELOG
([PR #788](https://github.com/cberner/fuser/pull/788)).

| Area | Status |
|---|---|
| Notifications (`fuse_lowlevel_notify_*`, inval/expire/delete/store) | not supported |
| Caller identity (`fuse_req_ctx`) | pid always 0. uid/gid 0 before macOS 27; euid/egid forwarded on macOS 27 with macFUSE ≥ 5.4 |
| Mount options | "most mount options previously handled by the kernel are not implemented, yet". No `allow_other`. Mounted `noowners` (chown succeeds without reaching the FS). `daemon_timeout` only from 5.5.0. Read-only mounts need 5.5.0 and macOS 26.4 |
| Protocol | FUSE 7.19. Node id + generation identify items, not st_ino (5.3.1) |
| Attribute cache | FSKit-side item attribute caching honours the entry/attr TTLs (5.4.0) |
| rename | `RENAME_EXCL` only if extended rename is negotiated (5.4.0). Exchange/getxtimes are never sent (fuser 0.20 removed them) |
| fsync / close | no per-file `fsync(2)` callback. On macOS 27 close cannot return errors (5.5.0) |
| Reads | an empty `FUSE_READ` reply is turned into EIO to work around FSKit data corruption on macOS 26/27. This can make reads fail when a file's size changes remotely (5.5.0) |
| Writes | 5.3.3 delivered small writes zero-filled. Fixed in 5.4.0 |
| Sparse files | not supported (5.2.0) |
| NAME_MAX / PATH_MAX | reports 256 / none (fuser pjdfs skips 02.t and 03.t) |
| Mount points | any directory works. Missing final components are created as the user, and `/Volumes/<x>` children are created by the helper (5.4.0). Mounting as root (`sudo`) may fail |
| Lifecycle | `fuse_session_mount()` returns 0 and fd −1. A failed mount shows up only when the loop starts (seen here). A process that exits without unmounting leaves the volume mounted. Unmount is not lazy (EBUSY while in use). Don't `fork()` after mounting |
| Performance | "not on par with volumes using the kernel extension backend". 5.3.0 made reads up to 15× faster and added zero-copy flags |

## 2. Experiment

`bench/fskit-spike/pt_ll.c` is a path-based passthrough on the libfuse3 low-level API
(`fuse_session_new` / `fuse_session_mount` / `fuse_session_loop_mt`, with
`FUSE_DARWIN_ENABLE_EXTENSIONS 0` so plain `struct stat` is used). It implements lookup through
xattrs. It logs `fuse_req_ctx()` when `PT_LOG_CTX=1`. On `SIGUSR1` it calls
`notify_inval_entry`, `notify_inval_inode` and `notify_delete` and prints their return codes.

```
$ clang -O2 -Wall -I/usr/local/include/fuse3 pt_ll.c -L/usr/local/lib -lfuse3 -lpthread -o pt_ll   # builds clean
$ ./pt_ll src mnt -s                                   # default (kext) backend
mount_macfuse: the file system is not available (1)
[main] fuse_session_mount(mnt) = 0, fd=-1
[main] loop exited rc=-9
$ ./pt_ll src mnt -o backend=fskit                     # same with ,local / ,volname=t / ~/fsk-mnt / /Volumes/fsktest
[main] fuse_session_mount(mnt) = 0, fd=-1
MFMount: MFMount(_:_:_:_:): File system extension not enabled
fuse: mount failed with error: 4
[main] loop exited rc=0
```

No dialog appeared. The failure is immediate and silent apart from the stderr line.
`bench/fskit-spike/run.sh` builds and mounts, then runs these checks: ls, read, create/write,
append, rename, rename -n, mkdir, symlink, hard link, chmod, utimes, truncate, xattr set/get/rm,
mmap read, unlink, rmdir, external change visibility, the notify probe, and a caller-id
histogram. It then times APFS vs the mount: 10k small-file create, stat walk, read, 1 GiB
sequential write/read, and rm. It is ready to run once the module is enabled; today it stops at
"MOUNT FAILED".

**Not measured (blocked):** functional matrix and performance numbers, including `git status` and
`cargo build` in the mount.

## 3. User action needed to unblock the experiment

1. Open System Settings › General › Login Items & Extensions.
2. Under "Extensions", switch to the **By Category** tab. The row is not shown under By App.
3. Click **File System Extensions** (ⓘ), and turn on **macFUSE** and **macFUSE (local)**.
4. If macFUSE isn't listed, first run
   `/Library/Filesystems/macfuse.fs/Contents/Resources/macfuse.app/Contents/MacOS/macfuse install -c file-system-extensions --force`
   (or open `macfuse.app` once), then go back to step 1.
5. Then run `bench/fskit-spike/run.sh`. The first lines show whether `fskit_modules` now lists
   `io.macfuse.app.fsmodule.*` as enabled.

## 4. Fit with aivs

### Transport options

- **libfuse3 gives no raw channel.** `fuse_session_fd()` is −1 with FSKit, so the
  `Session::from_fd` approach on `fwai/macos-fuse-port` (31ed57d) cannot work. Driving FSKit from
  Rust would mean one of two things:
  - **(a) A `fuse_lowlevel_ops` table in Rust calling aivs's logic.** aivs's `impl Filesystem`
    (`src/fs.rs`, about 1000 lines of the 2248) uses init, destroy, lookup, getattr, setattr,
    readlink, mknod, mkdir, unlink, rmdir, symlink, rename, link, open, read, write, flush, fsync,
    release, opendir, readdir, releasedir, access, statfs, setxattr/getxattr/listxattr/removexattr
    and create, plus a `Notifier`. Each maps 1:1 to a low-level op. The work is a reply-type shim
    (fuser `Reply*` → `fuse_reply_*`), conversions for `fuse_entry_param`/`stat`/`fuse_file_info`,
    and `Request` → `fuse_req_ctx`. I estimate 600–900 lines of unsafe FFI plus a feature flag,
    about 2–3 days with tests. It duplicates something fuser now already does.
  - **(b) MFMount directly** (`MFChannelCreate`/`MFMount`/`MFChannelCopyNextMessage`/`MFChannelSendMessage`).
    It carries raw FUSE messages, which is exactly what fuser's session loop consumes.
    **fuser 0.20.0 (2026-12-13) already does this** (`src/mnt/mfmount.rs`, about 870 lines). With
    fuser ≥ 0.20, aivs's `Filesystem` impl moves over almost unchanged: bump 0.19→0.20 for the
    `destroy(&self)` break and the macOS `InitFlags` changes, and drop the 31ed57d fd hack. That is
    about half a day. But fuser 0.20 **requires macOS 27 and macFUSE 5.5.0**, and on macOS drops
    the kext and libfuse paths. This Mac (26.6.1, macFUSE 5.4.0) meets neither requirement.

### Gaps against what aivs relies on

| aivs need | FSKit backend | Impact |
|---|---|---|
| Caller pid → workspace (`caller_ws(req)` → `req.pid()`, pid mode, `<mnt>/ws`) | pid = 0 always | **Blocker for the stable path.** Every caller would resolve to "no workspace". Only the per-workspace paths `<mnt>/<ws>/…` can work. Losing the stable path means losing byte-identical outputs and rustc incremental reuse across workspaces (docs/phase1-results.md) |
| Invalidation (`inval_perws`, `inval_dir`, `heal` via `inval_entry`/`inval_inode`/`expire_entry`) | not supported | Daemon-side changes (dedup swaps, jj ops, gc) go stale until TTL expires. Use TTL 0 for entries and attrs (perf cost on stat-heavy walks, on top of FSKit's IPC cost), and avoid `keep_cache` for any file the daemon can change |
| Kernel page cache kept across opens (CAS reads) | FSKit has its own caching layer, not the UBC/`keep_cache` semantics | Unmeasured |
| Writeback cache | no equivalent option | Writes are synchronous round trips |
| Many workspaces as top-level dirs of one mount | fine (plain directories) | none |
| Mount point inside a repo's `.jj` dir | any directory accepted, created as the user | Should work. Note that FSKit volumes are listed as `macfuse://<uuid>`, so code that finds the mount by device string must match on the mount point |
| uid/gid for permission checks | 0 before macOS 27 | aivs already stamps nodes with the daemon's uid/gid. Must not rely on `req.uid()` |
| Daemon lifecycle | no auto-unmount. `fork()` after mount breaks the connection | The daemon must mount after daemonizing and unmount on shutdown. A crash leaves a dead volume until `umount` |
| xattrs, hard links, symlinks, rename | supported per docs and fuser's pjdfs CI | Unverified here (blocked) |

### Alternatives worth tracking

- **fuser `experimental-macos-nfs` (0.20, macOS 27+).** The process serves NFSv4.1 on a Unix
  socket and `mount_nfs` mounts it, with no macFUSE at all. Invalidations work (as client cache
  drops), but there is still no pid. Same stable-path blocker, though with no extension to enable.
- **Kext backend** (`fwai/macos-fuse-port`). Full FUSE semantics, including pid and notifications.
  It needs a one-time "Allow" in Privacy & Security plus a reboot, and on Apple Silicon reduced
  security mode set in recoveryOS. That is the heavier user action, but it is the only path that
  keeps aivs's design intact.
