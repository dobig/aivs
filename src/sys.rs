//! Small platform layer: the few OS calls that differ between Linux and macOS.
//!
//! Linux behaviour is exactly what the callers did before (pipe2, syncfs, /proc). macOS uses
//! the BSD equivalents (pipe + FD_CLOEXEC, fsync, sysctl, getfsstat).

use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn cpath(p: &Path) -> std::ffi::CString {
    std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap()
}

/// `pipe2(O_CLOEXEC)`; on macOS pipe + FD_CLOEXEC on both ends (no pipe2 there).
pub fn pipe_cloexec() -> io::Result<[RawFd; 2]> {
    let mut fds = [0 as RawFd; 2];
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain syscall into an array we own.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: plain syscalls on fds we own.
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
    }
    Ok(fds)
}

/// Flush the file system of `fd` (Linux: syncfs). macOS has no syncfs; fsync on the directory
/// makes macFUSE flush the dirty pages of the mount it belongs to (FUSE_FSYNC); the writeback
/// of files is pushed by the kernel before close anyway.
pub fn syncfs(fd: RawFd) {
    #[cfg(target_os = "linux")]
    // SAFETY: syscall on a borrowed fd.
    unsafe {
        libc::syncfs(fd);
    }
    #[cfg(not(target_os = "linux"))]
    // SAFETY: syscall on a borrowed fd.
    unsafe {
        libc::fsync(fd);
    }
}

pub fn setxattr(path: &Path, name: &str, val: &[u8]) -> io::Result<()> {
    let p = cpath(path);
    let n = std::ffi::CString::new(name).unwrap();
    #[cfg(target_os = "linux")]
    // SAFETY: valid C strings and buffer.
    let r = unsafe { libc::setxattr(p.as_ptr(), n.as_ptr(), val.as_ptr() as *const _, val.len(), 0) };
    #[cfg(target_os = "macos")]
    // SAFETY: valid C strings and buffer.
    let r = unsafe { libc::setxattr(p.as_ptr(), n.as_ptr(), val.as_ptr() as *const _, val.len(), 0, 0) };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// (ppid, start time) of a process. Linux: /proc/<pid>/stat (start time in clock ticks);
/// macOS: proc_pidinfo PROC_PIDTBSDINFO (start time in µs). Only compared for equality.
#[cfg(target_os = "linux")]
pub fn proc_stat(pid: u32) -> Option<(u32, u64)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split(' ').collect();
    // after "comm": state(0) ppid(1) ... starttime is field 22 overall => index 19 here
    Some((f.get(1)?.parse().ok()?, f.get(19)?.parse().ok()?))
}

#[cfg(target_os = "macos")]
pub fn proc_stat(pid: u32) -> Option<(u32, u64)> {
    // SAFETY: proc_bsdinfo is plain data; proc_pidinfo fills at most its size.
    let mut bi: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let r = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, &mut bi as *mut _ as *mut _, size) };
    if r != size {
        return None;
    }
    Some((bi.pbi_ppid, bi.pbi_start_tvsec * 1_000_000 + bi.pbi_start_tvusec))
}

/// The value of environment variable `key` in process `pid` (same user), if set.
#[cfg(target_os = "linux")]
pub fn proc_env(pid: u32, key: &str) -> Option<Vec<u8>> {
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    find_env(env.split(|&b| b == 0), key)
}

/// macOS: sysctl KERN_PROCARGS2 = argc, exec path, padding NULs, argv[argc], envp.
/// This is the environment the process was exec'd with (as /proc/<pid>/environ on Linux).
#[cfg(target_os = "macos")]
pub fn proc_env(pid: u32, key: &str) -> Option<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut len: libc::size_t = 0;
    // SAFETY: size query, then fill a buffer of that size.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut _, &mut len, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    buf.truncate(len);
    if buf.len() < 4 {
        return None;
    }
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?) as usize;
    let mut rest = &buf[4..];
    // exec path
    let end = rest.iter().position(|&b| b == 0)?;
    rest = &rest[end..];
    let skip = rest.iter().position(|&b| b != 0)?;
    rest = &rest[skip..];
    let mut it = rest.split(|&b| b == 0);
    for _ in 0..argc {
        it.next()?;
    }
    find_env(it.take_while(|kv| !kv.is_empty()), key)
}

fn find_env<'a>(it: impl Iterator<Item = &'a [u8]>, key: &str) -> Option<Vec<u8>> {
    let mut pre = key.as_bytes().to_vec();
    pre.push(b'=');
    for kv in it {
        if let Some(v) = kv.strip_prefix(&pre[..]) {
            return Some(v.to_vec());
        }
    }
    None
}

/// Is `mnt` an aivs FUSE mount (in this mount namespace)?
#[cfg(target_os = "linux")]
pub fn is_aivs_mount(mnt: &Path) -> bool {
    let Ok(mi) = std::fs::read_to_string("/proc/self/mountinfo") else { return false };
    let want = mnt.to_string_lossy().replace(' ', "\\040");
    mi.lines().any(|l| {
        let f: Vec<&str> = l.split(' ').collect();
        let sep = f.iter().position(|x| *x == "-");
        f.get(4) == Some(&want.as_str()) && sep.and_then(|i| f.get(i + 1)) == Some(&"fuse.aivs")
    })
}

/// macOS: getfsstat(MNT_NOWAIT) (never blocks on a hung mount): a macFUSE mount at `mnt`
/// whose source is `aivs` (fsname).
#[cfg(target_os = "macos")]
pub fn is_aivs_mount(mnt: &Path) -> bool {
    fn cs(b: &[libc::c_char]) -> &[u8] {
        // SAFETY: c_char and u8 have the same layout.
        let b = unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u8, b.len()) };
        &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]
    }
    // /tmp etc. are symlinks on macOS (/private/tmp); the kernel reports the resolved path.
    let want = std::fs::canonicalize(mnt).unwrap_or_else(|_| mnt.to_path_buf());
    let want = want.as_os_str().as_bytes();
    // SAFETY: size query, then fill a buffer of that many entries.
    let n = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if n <= 0 {
        return false;
    }
    let cap = n as usize + 8;
    let mut v: Vec<libc::statfs> = Vec::with_capacity(cap);
    let n = unsafe { libc::getfsstat(v.as_mut_ptr(), (cap * std::mem::size_of::<libc::statfs>()) as libc::c_int, libc::MNT_NOWAIT) };
    if n <= 0 {
        return false;
    }
    unsafe { v.set_len(n as usize) };
    v.iter().any(|s| {
        let ty = cs(&s.f_fstypename);
        cs(&s.f_mntonname) == want && (ty.starts_with(b"macfuse") || ty.starts_with(b"osxfuse")) && cs(&s.f_mntfromname) == b"aivs"
    })
}

/// Unmount a FUSE mount we own, without root.
pub fn fuse_umount(mnt: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    let progs: &[(&str, &[&str])] = &[("fusermount3", &["-u"]), ("fusermount", &["-u"])];
    // macFUSE mounts can be unmounted by their owner with umount(8); diskutil as a fallback.
    #[cfg(not(target_os = "linux"))]
    let progs: &[(&str, &[&str])] = &[("/sbin/umount", &[]), ("/usr/sbin/diskutil", &["unmount"])];
    for (prog, args) in progs {
        match std::process::Command::new(prog).args(*args).arg(mnt).status() {
            Ok(s) if s.success() => return Ok(()),
            Ok(s) => anyhow::bail!("{prog} {} {} failed ({s})", args.join(" "), mnt.display()),
            Err(_) => continue,
        }
    }
    anyhow::bail!("no unmount helper found ({})", progs.iter().map(|p| p.0).collect::<Vec<_>>().join(", "))
}

/// How a process can reach a file: read only, or able to write it (an fd opened for writing, or a
/// shared mapping whose maximum protection allows writing).
#[cfg(target_os = "macos")]
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    pub read: bool,
    pub write: bool,
}

/// What the processes we can inspect have open or mapped: the (dev, inode) of every vnode fd and
/// of every file mapping, with how (`Access`), and each process's working directory. macOS:
/// libproc (`proc_listallpids`, `PROC_PIDLISTFDS` + `PROC_PIDFDVNODEPATHINFO` for fds,
/// `PROC_PIDREGIONPATHINFO2` for mappings, `PROC_PIDVNODEPATHINFO` for the cwd). The calling
/// process is left out. Processes of other users can't be inspected without root and are counted
/// in `hidden`.
#[cfg(target_os = "macos")]
#[derive(Default, Debug)]
pub struct ProcFiles {
    pub open: std::collections::HashMap<(u32, u64), Access>,
    pub cwds: Vec<(i32, std::path::PathBuf)>,
    pub hidden: usize,
}

#[cfg(target_os = "macos")]
impl ProcFiles {
    pub fn contains(&self, k: &(u32, u64)) -> bool {
        self.open.contains_key(k)
    }
}

/// `sys/proc_info.h` `struct proc_regioninfo` (not in the libc crate).
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcRegionInfo {
    pri_protection: u32,
    pri_max_protection: u32,
    pri_inheritance: u32,
    pri_flags: u32,
    pri_offset: u64,
    pri_behavior: u32,
    pri_user_wired_count: u32,
    pri_user_tag: u32,
    pri_pages_resident: u32,
    pri_pages_shared_now_private: u32,
    pri_pages_swapped_out: u32,
    pri_pages_dirtied: u32,
    pri_ref_count: u32,
    pri_shadow_depth: u32,
    pri_share_mode: u32,
    pri_private_pages_resident: u32,
    pri_shared_pages_resident: u32,
    pri_obj_id: u32,
    pri_depth: u32,
    pri_address: u64,
    pri_size: u64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcRegionWithPathInfo {
    prp_prinfo: ProcRegionInfo,
    prp_vip: libc::vnode_info_path,
}

/// All processes (`proc_files(true)`: also their file mappings, ~10x the cost of fds alone).
#[cfg(target_os = "macos")]
pub fn proc_files(regions: bool) -> ProcFiles {
    proc_scan(regions, None)
}

/// Like `proc_files(true)`, but only the files in `only` are recorded.
#[cfg(target_os = "macos")]
pub fn proc_holders(only: &std::collections::HashSet<(u32, u64)>) -> ProcFiles {
    proc_scan(true, Some(only))
}

/// Like `proc_holders`, file descriptors only (no mappings): ~10x faster.
#[cfg(target_os = "macos")]
pub fn proc_fd_holders(only: &std::collections::HashSet<(u32, u64)>) -> ProcFiles {
    proc_scan(false, Some(only))
}

#[cfg(target_os = "macos")]
fn proc_scan(regions: bool, only: Option<&std::collections::HashSet<(u32, u64)>>) -> ProcFiles {
    use std::os::unix::ffi::OsStrExt as _;
    #[repr(C)]
    struct ProcFileinfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: libc::off_t,
        fi_type: i32,
        fi_guardflags: u32,
    }
    #[repr(C)]
    struct VnodeFdinfoWithPath {
        pfi: ProcFileinfo,
        pvip: libc::vnode_info_path,
    }
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
    const PROC_PIDREGIONPATHINFO2: libc::c_int = 22;
    // <sys/fcntl.h> kernel file flags in fi_openflags.
    const FWRITE: u32 = 0x0002;
    const VM_INHERIT_COPY: u32 = 1;
    fn path_of(p: &[[libc::c_char; 32]; 32]) -> std::path::PathBuf {
        // SAFETY: a [[c_char; 32]; 32] is 1024 contiguous bytes.
        let b = unsafe { std::slice::from_raw_parts(p.as_ptr() as *const u8, 1024) };
        let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b))
    }
    let mut out = ProcFiles::default();
    let add = |out: &mut ProcFiles, k: (u32, u64), write: bool| {
        if only.is_some_and(|o| !o.contains(&k)) {
            return;
        }
        let a = out.open.entry(k).or_default();
        if write {
            a.write = true;
        } else {
            a.read = true;
        }
    };
    let me = std::process::id() as i32;
    // SAFETY: size query, then fill; the buffer has room for `n + 64` pids.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return out;
    }
    let mut pids = vec![0 as libc::pid_t; n as usize + 64];
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr() as *mut _, (pids.len() * 4) as libc::c_int) };
    pids.truncate(n.max(0) as usize);
    for &pid in &pids {
        if pid <= 0 || pid == me {
            continue;
        }
        // SAFETY: plain data, filled up to its size.
        let mut vp: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let r = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut vp as *mut _ as *mut _, sz) };
        if r != sz {
            out.hidden += 1;
            continue;
        }
        out.cwds.push((pid, path_of(&vp.pvi_cdir.vip_path)));
        let need = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if need > 0 {
            let cap = need as usize / std::mem::size_of::<libc::proc_fdinfo>() + 16;
            let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(cap);
            let got = unsafe {
                libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr() as *mut _, (cap * std::mem::size_of::<libc::proc_fdinfo>()) as libc::c_int)
            };
            if got > 0 {
                unsafe { fds.set_len(got as usize / std::mem::size_of::<libc::proc_fdinfo>()) };
                for fd in &fds {
                    if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                        continue;
                    }
                    let mut vi: VnodeFdinfoWithPath = unsafe { std::mem::zeroed() };
                    let sz = std::mem::size_of::<VnodeFdinfoWithPath>() as libc::c_int;
                    let r = unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, &mut vi as *mut _ as *mut _, sz) };
                    if r == sz {
                        let st = &vi.pvip.vip_vi.vi_stat;
                        add(&mut out, (st.vst_dev as u32, st.vst_ino), vi.pfi.fi_openflags & FWRITE != 0);
                    }
                }
            }
        }
        if !regions {
            continue;
        }
        // Every file-backed region (PROC_PIDREGIONPATHINFO2 skips anonymous memory). A mapping can
        // write its file if its maximum protection allows writing and it is not a private (copy
        // on write) mapping; the share mode isn't reported for this flavor, the inheritance is
        // (MAP_SHARED: VM_INHERIT_SHARE, MAP_PRIVATE: VM_INHERIT_COPY).
        let mut addr: u64 = 0;
        for _ in 0..1_000_000 {
            let mut rw: ProcRegionWithPathInfo = unsafe { std::mem::zeroed() };
            let sz = std::mem::size_of::<ProcRegionWithPathInfo>() as libc::c_int;
            let r = unsafe { libc::proc_pidinfo(pid, PROC_PIDREGIONPATHINFO2, addr, &mut rw as *mut _ as *mut _, sz) };
            if r <= 0 {
                break;
            }
            let i = rw.prp_prinfo;
            let st = &rw.prp_vip.vip_vi.vi_stat;
            let write = i.pri_max_protection & libc::VM_PROT_WRITE as u32 != 0 && i.pri_inheritance != VM_INHERIT_COPY;
            add(&mut out, (st.vst_dev as u32, st.vst_ino), write);
            let next = i.pri_address.saturating_add(i.pri_size);
            if next <= addr {
                break;
            }
            addr = next;
        }
    }
    out
}

/// Is a build tool (cargo, rustc, a linker or C compiler, a build script) running with its working
/// directory in one of `dirs` (and not in `except`, e.g. the warm build's own directory)? Cheaper than
/// `proc_files`: names first, then the cwd of the matches. The maintenance daemon pauses its warm
/// build meanwhile.
#[cfg(target_os = "macos")]
pub fn build_running_in(dirs: &[std::path::PathBuf], except: &[std::path::PathBuf]) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let me = std::process::id() as i32;
    // SAFETY: size query, then fill.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return false;
    }
    let mut pids = vec![0 as libc::pid_t; n as usize + 64];
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr() as *mut _, (pids.len() * 4) as libc::c_int) };
    pids.truncate(n.max(0) as usize);
    for &pid in &pids {
        if pid <= 0 || pid == me {
            continue;
        }
        let mut name = [0u8; 64];
        // SAFETY: fills at most the buffer.
        let k = unsafe { libc::proc_name(pid, name.as_mut_ptr() as *mut _, name.len() as u32) };
        if k <= 0 {
            continue;
        }
        let name = &name[..k as usize];
        let builder = matches!(name, b"cargo" | b"rustc" | b"rustdoc" | b"ld" | b"ld64" | b"clang" | b"cc" | b"c++" | b"clang++" | b"ar" | b"make")
            || name.starts_with(b"build-script-")
            || name.starts_with(b"build_script_");
        if !builder {
            continue;
        }
        // SAFETY: plain data, filled up to its size.
        let mut vp: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, &mut vp as *mut _ as *mut _, sz) } != sz {
            continue;
        }
        let p = &vp.pvi_cdir.vip_path;
        // SAFETY: a [[c_char; 32]; 32] is 1024 contiguous bytes.
        let b = unsafe { std::slice::from_raw_parts(p.as_ptr() as *const u8, 1024) };
        let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
        let cwd = std::path::Path::new(std::ffi::OsStr::from_bytes(b));
        if dirs.iter().any(|d| cwd.starts_with(d)) && !except.iter().any(|d| cwd.starts_with(d)) {
            return true;
        }
    }
    false
}

/// Put the calling process (and the children it starts afterwards) at background priority, so
/// that it never slows down interactive work or builds noticeably. macOS: the Darwin background
/// band (`setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG)`, as `taskpolicy -b`: low CPU
/// priority, efficiency cores, throttled disk I/O) plus `nice 19` and throttled I/O
/// (`setiopolicy_np`). Linux: `nice 19`. Async-signal-safe (usable between fork and exec).
pub fn background_self() {
    // SAFETY: plain syscalls on the calling process.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        #[cfg(target_os = "macos")]
        {
            const PRIO_DARWIN_PROCESS: libc::c_int = 4;
            const PRIO_DARWIN_BG: libc::c_int = 0x1000;
            libc::setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG);
            // <sys/resource.h>: IOPOL_TYPE_DISK 0, IOPOL_SCOPE_PROCESS 0, IOPOL_THROTTLE 3.
            unsafe extern "C" {
                fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
            }
            setiopolicy_np(0, 0, 3);
        }
    }
}

/// Unit tests: a fresh directory `$TMPDIR/aivs-<tag>-<pid>`, removed when the test's thread ends,
/// also when the test fails (thread-local destructors run after a panic unwound). Directories of
/// earlier runs whose process is gone are removed too (a killed `cargo test`).
#[cfg(test)]
pub fn test_dir(tag: &str) -> std::path::PathBuf {
    use std::path::PathBuf;
    struct Cleanup(std::cell::RefCell<Vec<PathBuf>>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for d in self.0.borrow().iter() {
                let _ = std::process::Command::new("chmod").arg("-R").arg("u+w").arg(d).status();
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }
    thread_local!(static DIRS: Cleanup = const { Cleanup(std::cell::RefCell::new(Vec::new())) });
    let tmp = std::env::temp_dir();
    let prefix = format!("aivs-{tag}-");
    if let Ok(rd) = std::fs::read_dir(&tmp) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let Some(pid) = n.strip_prefix(&prefix).and_then(|p| p.parse::<i32>().ok()) else { continue };
            // SAFETY: signal 0 only checks for existence.
            if pid as u32 != std::process::id() && unsafe { libc::kill(pid, 0) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let d = tmp.join(format!("{prefix}{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let d = std::fs::canonicalize(&d).unwrap();
    DIRS.with(|c| c.0.borrow_mut().push(d.clone()));
    d
}
