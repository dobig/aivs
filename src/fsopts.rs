//! Daemon options and the store import lock: the parts of the FUSE daemon's interface that are
//! needed without FUSE too (builds without the `macfuse` feature on macOS).

use crate::store::Store;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::Duration;

/// How the kernel may cache directory listings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirCache {
    /// Every opendir/readdir goes to the daemon.
    Off,
    /// Listings of directories opened through a per-workspace path (`<mnt>/<ws>/...`, which is
    /// also what ns mode's bind mount shows) are cached (FOPEN_CACHE_DIR + FOPEN_KEEP_CACHE);
    /// one OPENDIR round trip per opendir remains. Never for the pid-mode stable path, whose
    /// directory inodes are shared by all workspaces. Changes made through the stable path or
    /// by the daemon invalidate the per-workspace directory inode.
    PerWs,
    /// OPENDIR is answered with ENOSYS: the kernel then neither sends OPENDIR/RELEASEDIR nor
    /// asks for listings it has cached (it drops them itself on changes it makes, and the daemon
    /// invalidates the rest). Directory listing costs what it costs on a local filesystem. The
    /// pid-mode stable path cannot be correct then (its directory inodes would carry one
    /// workspace's cached listing to another), so pid mode is refused; ns mode is unaffected.
    Full,
}

#[derive(Clone, Debug)]
pub struct Opts {
    pub ttl: Duration,
    pub threads: usize,
    pub hash_threads: usize,
    pub passthrough: bool,
    pub writeback: bool,
    /// Automatic gc period (0 = off).
    pub gc_interval: Duration,
    /// Name of the stable entry at the mount root (empty = disabled).
    pub stable_name: String,
    /// Entry TTL of stable-path *directory* dentries. 0 (default) = strict: every path walk asks
    /// the daemon, so a workspace never acts on another workspace's cached directory entry (e.g.
    /// creating a file where another workspace has a directory). > 0 is faster but can return
    /// EISDIR/ENOENT in such type-divergent cases until the entry expires.
    pub stable_dir_ttl: Duration,
    /// Kernel caching of directory listings, see `DirCache`.
    pub dir_cache: DirCache,
    /// Entry TTL of negative lookups (ENOENT) under a per-workspace path (0 = not cached; 60 s by
    /// default). Names created through the stable path or by the daemon are invalidated.
    pub neg_ttl: Duration,
}

/// Shared (import) / exclusive (gc) lock on the store, so gc never sweeps objects an offline
/// `aivs import` has written but not yet published in a base header.
pub fn import_lock(store: &Store, shared: bool) -> io::Result<Option<File>> {
    import_lock_at(&store.root, shared)
}

/// `import_lock` for a store root (without opening the store).
pub fn import_lock_at(root: &Path, shared: bool) -> io::Result<Option<File>> {
    use std::os::fd::AsRawFd;
    let f = OpenOptions::new().create(true).truncate(false).write(true).open(root.join("import.lock"))?;
    let op = if shared { libc::LOCK_SH } else { libc::LOCK_EX | libc::LOCK_NB };
    if unsafe { libc::flock(f.as_raw_fd(), op) } != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        return Err(e);
    }
    Ok(Some(f))
}
