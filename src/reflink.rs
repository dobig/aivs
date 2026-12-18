//! Reflink backend: native copy-on-write clones on filesystems that support them
//! (btrfs, XFS with reflink=1, bcachefs, ZFS >= 2.2 on Linux via FICLONE; APFS via clonefile(2)).
//! A workspace is a plain directory tree whose files share extents with the base until written.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

#[cfg(target_os = "linux")]
const FICLONE: libc::c_ulong = 0x4004_9409;

/// Clone a single file. Errors with EOPNOTSUPP/EXDEV/EINVAL when the filesystem can't reflink.
#[cfg(target_os = "linux")]
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let s = fs::File::open(src)?;
    let d = fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
    let r = unsafe { libc::ioctl(d.as_raw_fd(), FICLONE as _, s.as_raw_fd()) };
    if r != 0 {
        let e = io::Error::last_os_error();
        drop(d);
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let s = std::ffi::CString::new(src.as_os_str().as_bytes()).unwrap();
    let d = std::ffi::CString::new(dst.as_os_str().as_bytes()).unwrap();
    let r = unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Does `dir`'s filesystem support reflinks? Returns Err(errno) explaining why not.
pub fn probe(dir: &Path) -> io::Result<()> {
    let a = dir.join(format!(".aivs-reflink-probe-a-{}", std::process::id()));
    let b = dir.join(format!(".aivs-reflink-probe-b-{}", std::process::id()));
    fs::write(&a, b"aivs reflink probe")?;
    let r = clone_file(&a, &b);
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    r
}

fn set_mtime(path: &Path, md: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let t = libc::timespec { tv_sec: md.mtime(), tv_nsec: md.mtime_nsec() };
    let times = [t, t];
    let r = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Recursively clone `src` into `dst` (must not exist), preserving modes and mtimes
/// (cargo's fingerprints depend on mtimes).
pub fn clone_tree(src: &Path, dst: &Path, exclude_root: &[&str]) -> io::Result<u64> {
    fn walk(src: &Path, dst: &Path, top: bool, ex: &[&str], n: &mut u64) -> io::Result<()> {
        fs::create_dir(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            let name = e.file_name();
            if top && ex.contains(&name.to_string_lossy().as_ref()) {
                continue;
            }
            let sp = e.path();
            let dp = dst.join(&name);
            let md = fs::symlink_metadata(&sp)?;
            if md.is_dir() {
                walk(&sp, &dp, false, ex, n)?;
            } else if md.file_type().is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(&sp)?, &dp)?;
            } else {
                clone_file(&sp, &dp)?;
                fs::set_permissions(&dp, fs::Permissions::from_mode(md.permissions().mode()))?;
                *n += 1;
            }
            set_mtime(&dp, &md)?;
        }
        set_mtime(dst, &fs::metadata(src)?)?;
        Ok(())
    }
    let mut n = 0;
    walk(src, dst, true, exclude_root, &mut n)?;
    Ok(n)
}

/// Clone the directory tree `src` to `dst` (must not exist), everything included. macOS:
/// one clonefile(2) of the directory, which clones the whole tree in the kernel, preserving
/// modes and timestamps. Elsewhere: `clone_tree`.
pub fn clone_dir(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        clone_file(src, dst)
    }
    #[cfg(not(target_os = "macos"))]
    {
        clone_tree(src, dst, &[]).map(|_| ())
    }
}

/// `rm -rf`, also through read-only directories (build outputs, Go module caches).
pub fn remove_tree(p: &Path) -> io::Result<()> {
    match fs::remove_dir_all(p) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            fn chmod_dirs(p: &Path) {
                if let Ok(md) = fs::symlink_metadata(p) {
                    if md.is_dir() {
                        let _ = fs::set_permissions(p, fs::Permissions::from_mode(md.permissions().mode() | 0o700));
                        if let Ok(rd) = fs::read_dir(p) {
                            for e in rd.flatten() {
                                chmod_dirs(&e.path());
                            }
                        }
                    }
                }
            }
            chmod_dirs(p);
            fs::remove_dir_all(p)
        }
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reports_cleanly() {
        let d = std::env::temp_dir().join(format!("aivs-reflink-test-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        match probe(&d) {
            Ok(()) => eprintln!("reflink supported at {d:?}"),
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(0);
                assert!(
                    [libc::EOPNOTSUPP, libc::EXDEV, libc::EINVAL, libc::ENOTTY].contains(&code),
                    "unexpected error {e}"
                );
            }
        }
        fs::remove_dir_all(&d).unwrap();
    }
}
