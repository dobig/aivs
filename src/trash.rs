//! Fast removal of big trees (reflink backend), and the foreground lock.
//!
//! `jj workspace forget`/`remove`, `jj land` and `jj aivs base rm` used to delete the tree before
//! returning: about 25 s for a workspace of 260k files (a pnpm monorepo with `node_modules`).
//! Now the tree is renamed into `<home>/trash/` (one `rename(2)` on the same volume, atomic) and a
//! detached helper (`aivs __aivs-trash --home H`, its own session, low CPU priority) deletes what is
//! in the trash. Everything else that removing a workspace does (jj's view, the git worktree
//! metadata, the workspace header, the quarantine entries) still happens before the command
//! returns. The trash survives crashes and reboots: the next removal, and the maintenance daemon
//! when it starts and every minute, start the helper again while the trash has entries. The
//! dedup watcher never sees the trash (it watches `<home>/bases` and the workspace directory, and
//! ignores the trash in the checkout's events in the `jj` layout), so deleting 260k files costs
//! it nothing. One helper per home (`<home>/trash.lock`).
//!
//! The foreground lock `<home>/fg.lock` (shared) is held by commands that clone or import large
//! trees; the maintenance daemon pauses its scans while it is held (dedup.rs `yield_point`), and
//! the trash helper pauses too.

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DIR: &str = "trash";
const LOCK: &str = "trash.lock";
pub const FG_LOCK: &str = "fg.lock";

/// Held (shared) while a command clones or imports a large tree.
pub struct FgGuard(#[allow(dead_code)] File);

pub fn fg_hold(home: &Path) -> Option<FgGuard> {
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(home.join(FG_LOCK)).ok()?;
    // SAFETY: valid fd.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH) } == 0).then_some(FgGuard(f))
}

/// Does a command hold `fg.lock` now?
pub fn fg_busy(home: &Path) -> bool {
    let Ok(f) = fs::OpenOptions::new().read(true).open(home.join(FG_LOCK)) else { return false };
    // SAFETY: valid fd; the lock goes with the fd.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) != 0 }
}

/// Move `dir` into `<home>/trash` (same volume: one rename). Err (and nothing moved) if it can't
/// be renamed there, e.g. a `--mnt` on another volume: the caller deletes it in place.
pub fn put(home: &Path, dir: &Path) -> io::Result<PathBuf> {
    let t = home.join(DIR);
    // Never the home itself (create_dir, not create_dir_all): it exists, or nothing is moved.
    match fs::create_dir(&t) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "x".into());
    let dst = t.join(format!("{name}.{}.{ns}", std::process::id()));
    fs::rename(dir, &dst)?;
    Ok(dst)
}

/// Remove `dir`: into the trash and a background delete, or (when it can't be moved) right here.
pub fn remove(home: &Path, dir: &Path) -> io::Result<()> {
    match put(home, dir) {
        Ok(_) => {
            spawn(home);
            Ok(())
        }
        Err(_) => crate::reflink::remove_tree(dir),
    }
}

/// Entries waiting in the trash.
pub fn pending(home: &Path) -> usize {
    fs::read_dir(home.join(DIR)).map(|rd| rd.flatten().count()).unwrap_or(0)
}

/// Start the helper that empties the trash (no-op if the trash is empty; a running helper keeps
/// the lock and the new one exits at once).
pub fn spawn(home: &Path) {
    if pending(home) == 0 {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("__aivs-trash").arg("--home").arg(home);
    cmd.current_dir("/").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            Ok(())
        });
    }
    if let Ok(child) = cmd.spawn() {
        // In its own session; this process usually exits first. Reaped by launchd/init then.
        std::mem::forget(child);
    }
}

/// `aivs __aivs-trash --home H`: delete everything in `<home>/trash`, then exit. Pauses while a
/// command holds `fg.lock`; stops if the home disappears.
pub fn main(home: &Path) -> io::Result<()> {
    if !home.join(DIR).is_dir() {
        return Ok(()); // nothing to do (and no lock file created in a home being deleted)
    }
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(home.join(LOCK))?;
    // SAFETY: valid fd.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(()); // another helper empties it
    }
    let t = home.join(DIR);
    loop {
        let entries: Vec<PathBuf> = match fs::read_dir(&t) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(_) => return Ok(()),
        };
        if entries.is_empty() {
            let _ = fs::remove_dir(&t);
            return Ok(());
        }
        for e in entries {
            remove_slowly(home, &e)?;
        }
    }
}

/// `rm -rf` that pauses while `fg.lock` is held (checked every 2,000 entries).
fn remove_slowly(home: &Path, p: &Path) -> io::Result<()> {
    let mut n = 0u64;
    fn walk(home: &Path, p: &Path, n: &mut u64) -> io::Result<()> {
        let md = match fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if md.is_dir() {
            if fs::read_dir(p).is_err() {
                // Read-only directories (build outputs, Go module caches).
                use std::os::unix::fs::PermissionsExt as _;
                let _ = fs::set_permissions(p, fs::Permissions::from_mode(md.permissions().mode() | 0o700));
            }
            for e in fs::read_dir(p)?.flatten() {
                walk(home, &e.path(), n)?;
            }
            match fs::remove_dir(p) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => crate::reflink::remove_tree(p),
                r => r,
            }
        } else {
            *n += 1;
            if *n % 2000 == 0 {
                if !home.is_dir() {
                    return Err(io::Error::other("the aivs home is gone"));
                }
                let t = Instant::now();
                while fg_busy(home) && t.elapsed() < Duration::from_secs(120) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            match fs::remove_file(p) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => crate::reflink::remove_tree(p),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        }
    }
    match walk(home, p, &mut n) {
        Ok(()) => Ok(()),
        Err(_) if !home.is_dir() => Err(io::Error::other("the aivs home is gone")),
        // Something odd (flags, permissions): the plain remover handles what it can.
        Err(_) => crate::reflink::remove_tree(p).or(Ok(())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_and_main_empty_the_trash() {
        let d = crate::sys::test_dir("trash-test");
        let _ = fs::remove_dir_all(&d);
        let (home, ws) = (d.join("home"), d.join("home/workspaces/w"));
        fs::create_dir_all(ws.join("a/b")).unwrap();
        for i in 0..5000 {
            fs::write(ws.join(format!("a/b/f{i}")), b"x").unwrap();
        }
        fs::create_dir_all(ws.join("ro")).unwrap();
        fs::write(ws.join("ro/f"), b"x").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(ws.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        let moved = put(&home, &ws).unwrap();
        assert!(!ws.exists() && moved.is_dir());
        assert_eq!(pending(&home), 1);
        {
            let _g = fg_hold(&home).unwrap();
            assert!(fg_busy(&home));
        }
        assert!(!fg_busy(&home));
        main(&home).unwrap();
        assert_eq!(pending(&home), 0);
        assert!(!home.join(DIR).exists());
        fs::remove_dir_all(&d).unwrap();
    }
}
