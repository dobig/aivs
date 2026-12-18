//! Namespace mode for `aivs run` / `aivs shell` (phase 1-ns).
//!
//! The process creates a user namespace (uid/gid mapped 1:1 to the caller, so nothing changes
//! for files the caller owns) plus a private mount namespace, and bind-mounts the per-workspace
//! directory `<mnt>/<ws>` onto the stable path `<mnt>/ws`. Inside, `<mnt>/ws` is an ordinary
//! mount of the per-workspace tree: the kernel caches its dentries and attributes normally,
//! instead of asking the daemon on every path walk as the pid-resolving stable path must.
//! Children inherit the namespaces, so the view lives exactly as long as the process tree,
//! including daemons that it spawns.
//!
//! Why `<mnt>/ws` and not, say, `$XDG_RUNTIME_DIR/aivs/ws`: it is the same absolute path that
//! the pid mode serves, so build outputs and path-bound caches (rustc incremental, tsbuildinfo)
//! are identical and interchangeable between the two modes, and the fallback costs speed only.
//! The mountpoint dentry is safe: the daemon answers the root `ws` lookup with the same inode
//! for every caller and never fails it, so kernel revalidation can't detach the bind mount.
//!
//! Ubuntu restricts unprivileged user namespaces (kernel.apparmor_restrict_unprivileged_userns):
//! `unshare` succeeds but writing uid_map is denied. An AppArmor profile with `userns,` attached
//! to the aivs binary lifts that. So the setup is first tried in a forked child (a probe); only
//! if that worked does the real process unshare, otherwise the caller falls back to pid mode.
//!
//! macOS has neither user nor mount namespaces: `probe` fails at once (no fork) and every caller
//! takes its existing fallback, pid mode.

use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::path::Path;

#[cfg(target_os = "linux")]
fn cstr(p: &Path) -> std::ffi::CString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn last_err(what: &str) -> String {
    format!("{what}: {}", std::io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
fn write_proc(path: &str, data: &str) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new().write(true).open(path).map_err(|e| format!("open {path}: {e}"))?;
    f.write_all(data.as_bytes()).map_err(|e| format!("write {path}: {e}"))
}

/// unshare(user+mount), map uid/gid 1:1, make mounts private, bind `src` onto `dst`.
/// Must be called in a single-threaded process.
#[cfg(not(target_os = "linux"))]
fn setup(_src: &Path, _dst: &Path) -> Result<(), String> {
    Err(UNSUPPORTED.to_string())
}

#[cfg(not(target_os = "linux"))]
const UNSUPPORTED: &str = "namespace mode needs Linux user+mount namespaces (not available on this OS); use pid mode";

#[cfg(target_os = "linux")]
fn setup(src: &Path, dst: &Path) -> Result<(), String> {
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
        return Err(last_err("unshare(CLONE_NEWUSER|CLONE_NEWNS)"));
    }
    write_proc("/proc/self/setgroups", "deny")?;
    write_proc("/proc/self/uid_map", &format!("{uid} {uid} 1\n"))?;
    write_proc("/proc/self/gid_map", &format!("{gid} {gid} 1\n"))?;
    let root = std::ffi::CString::new("/").unwrap();
    let r = unsafe {
        libc::mount(std::ptr::null(), root.as_ptr(), std::ptr::null(), libc::MS_REC | libc::MS_PRIVATE, std::ptr::null())
    };
    if r != 0 {
        return Err(last_err("mount --make-rprivate /"));
    }
    let (s, d) = (cstr(src), cstr(dst));
    let r = unsafe { libc::mount(s.as_ptr(), d.as_ptr(), std::ptr::null(), libc::MS_BIND | libc::MS_REC, std::ptr::null()) };
    if r != 0 {
        return Err(last_err(&format!("bind mount {} -> {}", src.display(), dst.display())));
    }
    Ok(())
}

/// Run `setup` in a forked child and report whether it would work, without touching this process.
pub fn probe(src: &Path, dst: &Path) -> Result<(), String> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (src, dst);
        return Err(UNSUPPORTED.to_string());
    }
    #[allow(unreachable_code)]
    let fds = crate::sys::pipe_cloexec().map_err(|e| format!("pipe: {e}"))?;
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(last_err("fork"));
    }
    if pid == 0 {
        unsafe { libc::close(fds[0]) };
        let code = match setup(src, dst) {
            Ok(()) => 0,
            Err(e) => {
                let mut w = unsafe { std::fs::File::from_raw_fd(fds[1]) };
                let _ = w.write_all(e.as_bytes());
                std::mem::forget(w);
                1
            }
        };
        unsafe { libc::_exit(code) };
    }
    unsafe { libc::close(fds[1]) };
    let mut msg = String::new();
    let mut r = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let _ = r.read_to_string(&mut msg);
    let mut status = 0;
    unsafe { libc::waitpid(pid, &mut status, 0) };
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        Ok(())
    } else if msg.is_empty() {
        Err(format!("probe child failed (status {status:#x})"))
    } else {
        Err(msg)
    }
}

/// Human-readable hint for a failed probe.
pub fn hint(err: &str) -> &'static str {
    let restricted = std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    if restricted && (err.contains("uid_map") || err.contains("setgroups") || err.contains("unshare")) {
        "unprivileged user namespaces are restricted by AppArmor; load an AppArmor profile that allows `userns` \
         for the installed aivs binary (see docs/phase1-ns-results.md)"
    } else {
        ""
    }
}

/// Enter the namespace mode in this process: probe first, then do it for real.
pub fn enter(src: &Path, dst: &Path) -> Result<(), String> {
    probe(src, dst)?;
    setup(src, dst)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The probe never changes the calling process, whether or not namespaces are allowed.
    #[test]
    fn probe_leaves_caller_untouched() {
        let d = std::env::temp_dir().join(format!("aivs-ns-probe-{}", std::process::id()));
        let (a, b) = (d.join("a"), d.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("marker"), b"x").unwrap();
        let before = std::fs::read_link("/proc/self/ns/user").unwrap();
        let r = probe(&a, &b);
        eprintln!("probe result: {r:?} {}", r.as_ref().err().map(|e| hint(e)).unwrap_or(""));
        assert_eq!(std::fs::read_link("/proc/self/ns/user").unwrap(), before);
        assert!(!b.join("marker").exists(), "bind mount leaked into the caller's namespace");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
