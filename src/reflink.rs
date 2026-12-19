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

/// Clone `src` into `dst` (must not exist) except the top-level entries named in `exclude_root`.
/// macOS: one `clonefile(2)` per top-level entry (a directory is cloned whole, in the kernel:
/// about 15 µs per file instead of ~150 µs for a clone, chmod and utimes per file from user
/// space; init of a 260k-file checkout took 55 s that way), then `dst`'s mode and mtime.
/// Elsewhere: `clone_tree`.
pub fn clone_tree_fast(src: &Path, dst: &Path, exclude_root: &[&str]) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        const CLONE_NOFOLLOW: u32 = 0x0001;
        let md = fs::metadata(src)?;
        fs::create_dir(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            let name = e.file_name();
            if exclude_root.contains(&name.to_string_lossy().as_ref()) {
                continue;
            }
            let s = std::ffi::CString::new(e.path().as_os_str().as_bytes()).map_err(io::Error::other)?;
            let d = std::ffi::CString::new(dst.join(&name).as_os_str().as_bytes()).map_err(io::Error::other)?;
            // SAFETY: valid C strings.
            if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        fs::set_permissions(dst, fs::Permissions::from_mode(md.permissions().mode()))?;
        set_mtime(dst, &md)?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        clone_tree(src, dst, exclude_root).map(|_| ())
    }
}

/// Groups of hard links inside the tree `root` (relative paths, two or more per group), skipping
/// the top-level `exclude_root` entries. A clone (`clonefile`, FICLONE) gives every path its own
/// inode, so a group made by pnpm for a `file:` package (its sources hard-linked into
/// `node_modules/.pnpm`) would become independent copies; `relink` restores the groups in a clone.
/// Links to files outside the tree (pnpm's store) are not groups.
pub fn hardlink_groups(root: &Path, exclude_root: &[&str]) -> Vec<Vec<String>> {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    type Found = Vec<((u64, u64), PathBuf)>;
    let dev = fs::symlink_metadata(root).map(|m| m.dev()).unwrap_or(0);
    // Walk `d` (depth `depth`): files with links are noted; directories at depth 2 become work
    // items for the threads (a pnpm `node_modules/.pnpm` alone has thousands), shallower ones
    // are walked here.
    fn visit(d: &Path, depth: usize, top_ex: &[&str], dev: u64, found: &mut Found, items: Option<&mut Vec<PathBuf>>) {
        let Ok(rd) = fs::read_dir(d) else { return };
        let mut items = items;
        for e in rd.flatten() {
            if depth == 0 && top_ex.contains(&e.file_name().to_string_lossy().as_ref()) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                match items.as_deref_mut() {
                    Some(v) if depth >= 1 => v.push(e.path()),
                    Some(v) => {
                        visit(&e.path(), depth + 1, top_ex, dev, found, Some(v));
                    }
                    None => visit(&e.path(), depth + 1, top_ex, dev, found, None),
                }
            } else if ft.is_file() {
                if let Ok(m) = e.metadata() {
                    if m.nlink() > 1 && m.dev() == dev {
                        found.push(((m.dev(), m.ino()), e.path()));
                    }
                }
            }
        }
    }
    let mut found: Found = vec![];
    let mut items: Vec<PathBuf> = vec![];
    visit(root, 0, exclude_root, dev, &mut found, Some(&mut items));
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    let parts: Vec<Found> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                sc.spawn(|| {
                    let mut f: Found = vec![];
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(d) = items.get(i) else { break };
                        visit(d, 3, &[], dev, &mut f, None);
                    }
                    f
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    let mut by_ino: HashMap<(u64, u64), Vec<String>> = HashMap::new();
    for (k, p) in found.into_iter().chain(parts.into_iter().flatten()) {
        if let Ok(rel) = p.strip_prefix(root) {
            by_ino.entry(k).or_default().push(rel.to_string_lossy().into_owned());
        }
    }
    let mut v: Vec<Vec<String>> = by_ino.into_values().filter(|g| g.len() >= 2).collect();
    for g in &mut v {
        g.sort();
    }
    v.sort();
    v
}

/// Make the paths of each group in the clone `root` one file again: every path after the first
/// becomes a hard link to the first (same content and mtime: they were one inode). Directory
/// mtimes are put back. Returns (links made, failures).
pub fn relink(root: &Path, groups: &[Vec<String>]) -> (usize, usize) {
    let (mut made, mut failed) = (0, 0);
    let mut dirs: std::collections::HashMap<std::path::PathBuf, fs::Metadata> = std::collections::HashMap::new();
    for g in groups {
        let first = root.join(&g[0]);
        if !fs::symlink_metadata(&first).is_ok_and(|m| m.is_file()) {
            failed += g.len() - 1;
            continue;
        }
        for p in &g[1..] {
            if p.split('/').any(|c| c == ".." || c.is_empty()) {
                failed += 1;
                continue;
            }
            let dst = root.join(p);
            if let Some(parent) = dst.parent() {
                if !dirs.contains_key(parent) {
                    if let Ok(m) = fs::metadata(parent) {
                        dirs.insert(parent.to_path_buf(), m);
                    }
                }
            }
            let tmp = dst.with_file_name(format!(".aivs-link.{}.tmp", std::process::id()));
            let r = fs::hard_link(&first, &tmp).and_then(|_| fs::rename(&tmp, &dst));
            if r.is_ok() {
                made += 1;
            } else {
                let _ = fs::remove_file(&tmp);
                failed += 1;
            }
        }
    }
    for (d, m) in dirs {
        let _ = set_mtime(&d, &m);
    }
    (made, failed)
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
    fn hardlink_groups_inside_the_tree() {
        let d = crate::sys::test_dir("hlgroups");
        for p in ["a/b/c", "m/x", ".git/o", "n/.pnpm/p/q"] {
            fs::create_dir_all(d.join(p)).unwrap();
        }
        fs::write(d.join("m/x/src.js"), b"1").unwrap();
        fs::hard_link(d.join("m/x/src.js"), d.join("n/.pnpm/p/q/src.js")).unwrap();
        fs::hard_link(d.join("m/x/src.js"), d.join("a/b/c/deep.js")).unwrap();
        fs::write(d.join("top.txt"), b"2").unwrap();
        fs::hard_link(d.join("top.txt"), d.join("a/top2.txt")).unwrap();
        fs::hard_link(d.join("top.txt"), d.join(".git/o/obj")).unwrap(); // excluded root
        let outside = crate::sys::test_dir("hlgroups-out");
        fs::write(outside.join("store"), b"3").unwrap();
        fs::hard_link(outside.join("store"), d.join("n/.pnpm/p/q/stored.js")).unwrap(); // one path inside: no group
        let g = hardlink_groups(&d, &[".git"]);
        assert_eq!(g, vec![vec!["a/b/c/deep.js".to_string(), "m/x/src.js".into(), "n/.pnpm/p/q/src.js".into()], vec!["a/top2.txt".into(), "top.txt".into()]]);
        // In a clone they are separate files; relink makes them one again.
        let c = d.join("../clone-hl");
        let _ = fs::remove_dir_all(&c);
        clone_tree(&d, &c, &[".git"]).unwrap();
        let ino = |p: &str| fs::metadata(c.join(p)).unwrap().ino();
        assert_ne!(ino("m/x/src.js"), ino("n/.pnpm/p/q/src.js"));
        assert_eq!(relink(&c, &g), (3, 0));
        assert_eq!(ino("m/x/src.js"), ino("n/.pnpm/p/q/src.js"));
        assert_eq!(ino("m/x/src.js"), ino("a/b/c/deep.js"));
        assert_eq!(ino("top.txt"), ino("a/top2.txt"));
        fs::remove_dir_all(&c).unwrap();
    }

    #[test]
    fn probe_reports_cleanly() {
        let d = crate::sys::test_dir("reflink-test");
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
