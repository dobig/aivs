//! After-the-fact content dedup for the reflink backend (APFS).
//!
//! Workspaces start as clones of their base and share its blocks, but files written later never
//! do, even when two agents write the same bytes (the same edit, identical `target/` artifacts).
//! `jj aivs dedup` finds such files across all bases (`<home>/bases/*.tree`) and workspaces
//! (`<mnt>/*`) and replaces each duplicate with a clone of one copy, so they share one set of
//! blocks again. Hard links are never used: a clone is copy-on-write, so later writes to either
//! file stay private.
//!
//! Pipeline (one pass):
//! 1. Walk every root (`.jj` and `.git` directories are never entered; symlinks and special files
//!    are ignored; files below `min_size` are ignored).
//! 2. Group by size. For each group with two or more files, read each file's physical extents
//!    (`fcntl(F_LOG2PHYS_EXT)`). Files with the same extent list already share all their blocks
//!    (one "cluster"); a group that is one cluster is done without reading any data. This makes
//!    a re-run cheap: after a pass every duplicate set is one cluster.
//! 3. BLAKE3-hash the files of the remaining groups (cached in `<home>/dedup-index.json` by
//!    (dev, inode, size, mtime, ctime), so unchanged files are never re-read).
//! 4. Per hash group, keep one cluster as the source (the one with the most files that can't be
//!    replaced, then the biggest, then one containing a base file) and replace every file of the
//!    other clusters (`replace`).
//!
//! Safety of one replacement (`replace_batch`): the duplicate `dst` must have been quiet (mtime
//! and ctime older than `quiet`), have one link, no immutable/append/compressed flags, not be open
//! or mapped in any process we can inspect, not be in a workspace where a process has its working
//! directory (unless `include_busy`), and be on the volume of the aivs home. Then, per batch of up
//! to `BATCH` files:
//! 1. clone the source into the quarantine directory (`<home>/.aivs-dedup-quarantine/<id>`, see
//!    quarantine.rs) → check `dst` is still the inode/size/mtime/ctime that was hashed → compare the
//!    clone and `dst` byte for byte → copy `dst`'s xattrs, ACL, owner, mode, atime/mtime, creation
//!    time and flags onto the clone and check them;
//! 2. journal every prepared replacement (`swapping`) and fsync the journal; enumerate who holds
//!    the files now (the pass's own look may be minutes old) and leave the ones open for writing;
//! 3. per file, back to back: re-check `dst`, then `renameatx_np(RENAME_SWAP)` the clone and
//!    `dst` (directory fds, so a renamed parent can't redirect it). The old inode is now in quarantine, never
//!    unlinked here. If what came out of `dst` is not the inode we checked (renamed away, replaced
//!    by an editor's save, a symlink, a directory), swap back;
//! 4. **safeguard 1**: enumerate once for the whole batch which processes hold the old inodes
//!    (fds, and mappings, `sys::proc_holders`), then compare each old inode's full metadata (size,
//!    mtime, mode, owner, flags, xattrs, ACL, link count) and its content hash with what was
//!    checked. After the swap the old inode is reachable only in quarantine and through fds and
//!    mappings made before the swap, so the enumeration sees every writer that can still write,
//!    and the hash after it sees every write that a writer gone before it made. Changed, or held
//!    by a writer (fd open for writing, shared writable mapping) → swap back (if `dst` is still
//!    our clone and nobody holds it). Readers are harmless: they read the same bytes, from the old
//!    inode, which stays in quarantine while they hold it;
//! 5. **safeguard 2**: the old inode waits in quarantine for the grace period and until nobody
//!    holds it; it is deleted only if its content hash and metadata are still the replaced ones.
//!    If it changed and `dst` didn't, it is swapped back (the writer's data wins); if both changed,
//!    it is kept as a conflict (`jj aivs dedup --recover`). (A swap renames, which changes the
//!    ctime of both inodes; so the ctime can't show a write that landed just before the swap: the
//!    hashes of steps 4 and 5 do, even for a same-size write with its mtime restored.)
//!
//! What remains (docs/jj-dist.md §12): processes we can't inspect (other users without root)
//! holding the old inode when the grace period ends, and then writing after it was deleted.
//!
//! Test hooks: `AIVS_DEDUP_TEST_HOOK` (see `hook`), inert when unset.

use crate::quarantine::{Entry, Quarantine, Side};
use crate::sys;
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::fd::AsRawFd as _;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Replacements per batch: one journal fsync and one process enumeration each.
pub const BATCH: usize = 64;
/// APFS allocates 4 KiB blocks: a smaller file can't share less than one block anyway.
pub const DEFAULT_MIN_SIZE: u64 = 4 << 10;
pub const DEFAULT_QUIET: Duration = Duration::from_secs(30);
const CLONE_NOFOLLOW: u32 = 0x0001;
/// Set by a signal handler: finish the current replacement and stop.
pub static STOP: AtomicBool = AtomicBool::new(false);
const MAX_EXTENTS: usize = 4096;
/// Flags that make a file unsuitable: can't be renamed over, or transparently compressed.
const BAD_FLAGS: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND | libc::UF_COMPRESSED;

#[derive(Clone, Debug)]
pub struct Opts {
    pub min_size: u64,
    pub quiet: Duration,
    /// How long a replaced file stays in quarantine at least (`aivs.dedup.grace`).
    pub grace: Duration,
    pub dry_run: bool,
    /// Also replace files in workspaces where some process has its working directory.
    pub include_busy: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { min_size: DEFAULT_MIN_SIZE, quiet: DEFAULT_QUIET, grace: crate::quarantine::DEFAULT_GRACE, dry_run: false, include_busy: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// `<home>/bases/<name>.tree` and the warm builds `<home>/bases/<name>.warm`.
    Base,
    Workspace,
    /// The user's own checkout (the main jj workspace), outside `.jj` and `.git`.
    Checkout,
}

#[derive(Clone, Debug)]
pub struct Root {
    pub kind: Kind,
    pub name: String,
    pub path: PathBuf,
}

/// Bases (`<home>/bases/<name>.tree`), warm builds (`<home>/bases/<name>.warm`), workspaces
/// (directories in `mnt`) and, if given, the user's checkout (last: the others may be inside it,
/// in `.jj`, and `classify` takes the first root that contains a path). Canonical paths.
pub fn roots(home: &Path, mnt: &Path, checkout: Option<&Path>) -> Vec<Root> {
    let mut v = vec![];
    let mut add = |dir: PathBuf, kind: Kind, suffix: &str, keep_suffix: bool| {
        let Ok(rd) = fs::read_dir(&dir) else { return };
        let mut es: Vec<_> = rd.flatten().collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with('.') || !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let Some(name) = n.strip_suffix(suffix) else { continue };
            let p = e.path();
            let name = if keep_suffix { n.clone() } else { name.to_string() };
            v.push(Root { kind, name, path: fs::canonicalize(&p).unwrap_or(p) });
        }
    };
    add(home.join("bases"), Kind::Base, ".tree", false);
    add(home.join("bases"), Kind::Base, ".warm", true);
    add(mnt.to_path_buf(), Kind::Workspace, "", false);
    if let Some(c) = checkout.and_then(|c| fs::canonicalize(c).ok()) {
        if c.is_dir() && !v.iter().any(|r| r.path == c) {
            v.push(Root { kind: Kind::Checkout, name: "(checkout)".into(), path: c });
        }
    }
    v
}

/// The root containing `p` (the first in `roots` order, see `roots`), also inside `.jj`/`.git`.
pub fn classify_any<'a>(roots: &[Root], p: &'a Path) -> Option<(usize, &'a Path)> {
    roots.iter().enumerate().find_map(|(i, r)| p.strip_prefix(&r.path).ok().map(|rel| (i, rel)))
}

/// The root containing `p` and `p` relative to it; None outside every root, inside `.jj`/`.git`
/// or the quarantine directory.
pub fn classify<'a>(roots: &[Root], p: &'a Path) -> Option<(usize, &'a Path)> {
    let (i, rel) = classify_any(roots, p)?;
    for c in rel.components() {
        let c = c.as_os_str().as_bytes();
        if c == b".jj" || c == b".git" || c == crate::quarantine::DIR.as_bytes() {
            return None;
        }
    }
    Some((i, rel))
}

// ---------------------------------------------------------------- stat

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub nlink: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub flags: u32,
    pub atime: (i64, i64),
    pub mtime: (i64, i64),
    pub ctime: (i64, i64),
    pub btime: (i64, i64),
}

impl Stat {
    pub fn of(md: &fs::Metadata) -> Stat {
        Stat {
            dev: md.dev(),
            ino: md.ino(),
            size: md.len(),
            nlink: md.nlink(),
            mode: md.mode(),
            uid: md.uid(),
            gid: md.gid(),
            flags: md.st_flags(),
            atime: (md.atime(), md.atime_nsec()),
            mtime: (md.mtime(), md.mtime_nsec()),
            ctime: (md.ctime(), md.ctime_nsec()),
            btime: (md.st_birthtime(), md.st_birthtime_nsec()),
        }
    }

    /// Identity and content version: what must not change between hashing and replacing.
    pub fn version(&self) -> (u64, u64, u64, (i64, i64), (i64, i64)) {
        (self.dev, self.ino, self.size, self.mtime, self.ctime)
    }

    /// Seconds since the last change of data or metadata (negative clocks count as fresh).
    fn age(&self, now: SystemTime) -> Duration {
        let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
        let last = self.mtime.max(self.ctime);
        let last = Duration::new(last.0.max(0) as u64, last.1.clamp(0, 999_999_999) as u32);
        now.saturating_sub(last)
    }
}

fn lstat(p: &Path) -> io::Result<Stat> {
    fs::symlink_metadata(p).map(|m| Stat::of(&m))
}

fn fstat(f: &File) -> io::Result<Stat> {
    f.metadata().map(|m| Stat::of(&m))
}

fn open_nofollow(p: &Path) -> io::Result<File> {
    fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(p)
}

/// The file's physical extents (device offset, length), via `fcntl(F_LOG2PHYS_EXT)`. Two files
/// with the same list share all their blocks. None if the filesystem can't say.
pub fn extents(f: &File, size: u64) -> Option<Vec<(i64, i64)>> {
    let mut v = vec![];
    let mut off: u64 = 0;
    while off < size {
        if v.len() >= MAX_EXTENTS {
            // Very fragmented: compare the first MAX_EXTENTS only (conservative: may report
            // "shared" for files that diverge later, which only skips a replacement).
            break;
        }
        let mut l = libc::log2phys { l2p_flags: 0, l2p_contigbytes: (size - off) as libc::off_t, l2p_devoffset: off as libc::off_t };
        // SAFETY: F_LOG2PHYS_EXT reads and writes one struct log2phys.
        let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_LOG2PHYS_EXT, &mut l as *mut libc::log2phys) };
        let (dev_off, len) = (l.l2p_devoffset, l.l2p_contigbytes);
        if r != 0 || len <= 0 {
            return None;
        }
        v.push((dev_off, len));
        off += len as u64;
    }
    Some(v)
}

// ---------------------------------------------------------------- hash cache

/// Persisted (dev, inode, size, mtime, ctime) → BLAKE3. Any write changes mtime or ctime, and a
/// replaced file has a new inode, so a stale entry is never hit. In memory: one fixed-size entry
/// per inode (its latest version), no allocation per file: there are hundreds of thousands.
pub struct HashCache {
    path: PathBuf,
    map: HashMap<FileId, Hashed>,
    dirty: bool,
}

/// (dev, inode)
pub type FileId = (u64, u64);

struct Hashed {
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    hash: blake3::Hash,
    /// Used since `start_full` (or the last pruning save).
    used: bool,
}

/// `dedup-index.json`: `{"version": 1, "hashes": {"dev:ino:size:mtime:ctime": "BLAKE3 hex"}}`,
/// written and read entry by entry (it is tens of MB for a big repository).
#[derive(Serialize, Deserialize)]
struct CacheFile<M> {
    version: u32,
    hashes: M,
}

struct SaveMap<'a>(&'a HashMap<FileId, Hashed>);

impl Serialize for SaveMap<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(self.0.iter().map(|((dev, ino), h)| {
            (format!("{dev}:{ino}:{}:{}.{}:{}.{}", h.size, h.mtime.0, h.mtime.1, h.ctime.0, h.ctime.1), h.hash.to_hex().to_string())
        }))
    }
}

#[derive(Default)]
struct LoadMap(HashMap<FileId, Hashed>);

impl<'de> Deserialize<'de> for LoadMap {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = LoadMap;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a map of file versions to hashes")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut a: A) -> Result<LoadMap, A::Error> {
                let mut m: HashMap<FileId, Hashed> = HashMap::new();
                while let Some((k, v)) = a.next_entry::<&str, &str>()? {
                    let Some((id, h)) = parse_cached(k, v) else { continue };
                    // (Earlier versions of aivs kept several versions of a file.)
                    if m.get(&id).is_none_or(|o| o.ctime < h.ctime) {
                        m.insert(id, h);
                    }
                }
                Ok(LoadMap(m))
            }
        }
        d.deserialize_map(V)
    }
}

fn parse_cached(k: &str, v: &str) -> Option<(FileId, Hashed)> {
    let time = |t: &str| t.split_once('.').and_then(|(s, n)| Some((s.parse().ok()?, n.parse().ok()?)));
    let mut it = k.split(':');
    let id = (it.next()?.parse().ok()?, it.next()?.parse().ok()?);
    let size = it.next()?.parse().ok()?;
    let (mtime, ctime) = (time(it.next()?)?, time(it.next()?)?);
    Some((id, Hashed { size, mtime, ctime, hash: blake3::Hash::from_hex(v).ok()?, used: false }))
}

impl HashCache {
    pub fn load(home: &Path) -> HashCache {
        let path = home.join("dedup-index.json");
        let map = File::open(&path)
            // SAFETY: a read-only private mapping; the file is only ever replaced by a rename.
            .and_then(|f| unsafe { memmap2::Mmap::map(&f) })
            .ok()
            .and_then(|b| serde_json::from_slice::<CacheFile<LoadMap>>(&b).ok())
            .filter(|c| c.version == 1)
            .map(|c| c.hashes.0)
            .unwrap_or_default();
        HashCache { path, map, dirty: false }
    }

    fn get(&mut self, st: &Stat) -> Option<String> {
        let h = self.map.get_mut(&(st.dev, st.ino)).filter(|h| (h.size, h.mtime, h.ctime) == (st.size, st.mtime, st.ctime))?;
        h.used = true;
        Some(h.hash.to_hex().to_string())
    }

    fn put(&mut self, st: &Stat, h: &str) {
        let Ok(hash) = blake3::Hash::from_hex(h) else { return };
        self.map.insert((st.dev, st.ino), Hashed { size: st.size, mtime: st.mtime, ctime: st.ctime, hash, used: true });
        self.dirty = true;
    }

    /// Drop the entries of files that are gone.
    pub fn forget(&mut self, gone: Vec<FileId>) {
        for id in gone {
            self.dirty |= self.map.remove(&id).is_some();
        }
        trim(&mut self.map);
    }

    /// A pass over every file starts: `save(true)` after it keeps only the entries it used.
    pub fn start_full(&mut self) {
        self.map.values_mut().for_each(|h| h.used = false);
    }

    /// Write the cache; with `prune`, keep only entries used since `start_full`.
    pub fn save(&mut self, prune: bool) -> Result<()> {
        if prune {
            let before = self.map.len();
            self.map.retain(|_, h| h.used);
            self.dirty |= self.map.len() != before;
            trim(&mut self.map);
        }
        if !self.dirty {
            return Ok(());
        }
        if !daemon_may_write() {
            anyhow::bail!("not written: the aivs home or the repository is being deleted");
        }
        let tmp = self.path.with_extension(format!("json.tmp{}", std::process::id()));
        write_then_rename(&tmp, &self.path, |f| {
            let mut w = io::BufWriter::with_capacity(1 << 16, f);
            serde_json::to_writer(&mut w, &CacheFile { version: 1, hashes: SaveMap(&self.map) })?;
            io::Write::flush(&mut w)
        })
        .with_context(|| format!("write {}", self.path.display()))?;
        self.dirty = false;
        Ok(())
    }
}

/// Give back the table of a map that was much fuller once (a storm of 300k events, a forgotten
/// workspace): a `HashMap` never shrinks by itself.
pub fn trim<K: Eq + std::hash::Hash, V>(m: &mut HashMap<K, V>) {
    if m.capacity() > 4096 && m.len() < m.capacity() / 4 {
        m.shrink_to(m.len() * 2);
    }
}

/// BLAKE3 of the file. Big files are hashed 16 MiB at a time with a stop check in between (the
/// daemon reads at throttled I/O priority: one 500 MB file took longer than a SIGTERM may wait).
pub fn hash_file(p: &Path, size: u64) -> io::Result<String> {
    let mut h = blake3::Hasher::new();
    if size < 16 << 20 {
        if size >= 4 << 20 {
            h.update_mmap_rayon(p)?;
        } else {
            h.update_mmap(p)?;
        }
        return Ok(h.finalize().to_hex().to_string());
    }
    let f = File::open(p)?;
    // SAFETY: a read-only private mapping; a concurrent change shows up as a different hash
    // (the callers compare versions before and after).
    let m = unsafe { memmap2::Mmap::map(&f)? };
    for chunk in m.chunks(16 << 20) {
        if interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        h.update_rayon(chunk);
    }
    Ok(h.finalize().to_hex().to_string())
}

// ---------------------------------------------------------------- report

#[derive(Debug, Default, Serialize)]
pub struct GroupReport {
    pub size: u64,
    pub hash: String,
    pub source: PathBuf,
    /// Files already sharing the source's blocks (besides the source).
    pub shared: usize,
    /// Files replaced (or, with --dry-run, that would be).
    pub replace: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize)]
pub struct SafetyMs {
    pub scans: u64,
    pub scan_count: u64,
    pub rehash: u64,
    pub journal: u64,
}

#[derive(Debug, Serialize)]
pub struct SkipReport {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub dry_run: bool,
    pub bases: usize,
    pub workspaces: usize,
    /// The user's checkout was scanned too.
    pub checkout: bool,
    pub files_scanned: u64,
    pub bytes_scanned: u64,
    /// Regular files of at least min_size.
    pub candidates: u64,
    pub hashed_files: u64,
    pub hashed_bytes: u64,
    pub hash_cache_hits: u64,
    /// Files with an identical file elsewhere that already share all its blocks.
    pub already_shared: u64,
    /// Files identical to a file whose blocks they don't share.
    pub duplicates: u64,
    pub replaced: u64,
    /// Estimate: bytes of duplicate copies all of whose files were replaced (freed unless some
    /// file outside the scan, e.g. the original checkout, still shares those blocks).
    pub bytes_reclaimed: u64,
    pub skipped: BTreeMap<String, u64>,
    pub skipped_files: Vec<SkipReport>,
    pub busy_workspaces: Vec<String>,
    pub groups: Vec<GroupReport>,
    /// Replaced, then put back by safeguard 1 (changed, or open for writing, right after the swap).
    pub swapped_back: u64,
    /// Conflicts found right after a swap (both the old file and the path changed; kept).
    pub conflicts: u64,
    /// Time spent on the safeguards: process enumerations, re-hashing old files, journal fsyncs.
    pub safety_ms: SafetyMs,
    /// What the quarantine sweep before the pass did.
    pub sweep: crate::quarantine::SweepReport,
    /// The quarantine after the pass.
    pub quarantine: crate::quarantine::Summary,
    /// Notable events (restores, conflicts, recoveries).
    pub log: Vec<String>,
    pub ms: u64,
}

const MAX_SKIP_LIST: usize = 200;

impl Report {
    fn skip(&mut self, p: &Path, reason: &str) {
        *self.skipped.entry(reason.to_string()).or_default() += 1;
        if self.skipped_files.len() < MAX_SKIP_LIST {
            self.skipped_files.push(SkipReport { path: p.to_path_buf(), reason: reason.to_string() });
        }
    }

    pub fn skipped_total(&self) -> u64 {
        self.skipped.values().sum()
    }
}

// ---------------------------------------------------------------- index

/// Candidate files (regular, >= min_size, outside .jj/.git). `files` is ordered by path
/// (component-wise), so the files under a directory are one contiguous range (`under`): removing
/// a subtree costs its own size, not the index's (a forgotten 260k-file workspace used to make
/// every vanished path scan the whole index). Each path is stored once, at its exact length; a
/// pass finds the files of the sizes it wants in one walk of the index (`groups`).
#[derive(Default)]
pub struct Index {
    pub files: BTreeMap<Box<Path>, FileInfo>,
    /// How many files have this size (only sizes that exist).
    pub by_size: HashMap<u64, u32>,
    /// Files that left the index since the last `take_gone` (their hashes can be dropped).
    gone: Vec<FileId>,
    pub files_scanned: u64,
    pub bytes_scanned: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub size: u64,
    pub id: FileId,
}

impl FileInfo {
    pub fn of(m: &fs::Metadata) -> FileInfo {
        FileInfo { size: m.len(), id: (m.dev(), m.ino()) }
    }
}

impl Index {
    pub fn insert(&mut self, p: PathBuf, f: FileInfo) {
        if let Some(old) = self.files.insert(p.into_boxed_path(), f) {
            self.dropped(old, old.id != f.id);
        }
        *self.by_size.entry(f.size).or_default() += 1;
    }

    pub fn remove(&mut self, p: &Path) {
        if let Some(old) = self.files.remove(p) {
            self.dropped(old, true);
        }
    }

    fn dropped(&mut self, old: FileInfo, gone: bool) {
        if let Some(n) = self.by_size.get_mut(&old.size) {
            *n -= 1;
            if *n == 0 {
                self.by_size.remove(&old.size);
            }
        }
        if gone {
            self.gone.push(old.id);
        }
    }

    pub fn take_gone(&mut self) -> Vec<FileId> {
        std::mem::take(&mut self.gone)
    }

    /// The files of each size that two or more have (all sizes, or only `sizes`), in path order.
    fn groups(&self, sizes: Option<&HashSet<u64>>) -> Vec<(u64, Vec<&Path>)> {
        let mut m: HashMap<u64, Vec<&Path>> = self
            .by_size
            .iter()
            .filter(|(s, n)| **n >= 2 && sizes.is_none_or(|w| w.contains(s)))
            .map(|(s, n)| (*s, Vec::with_capacity(*n as usize)))
            .collect();
        for (p, f) in &self.files {
            if let Some(v) = m.get_mut(&f.size) {
                v.push(p);
            }
        }
        m.into_iter().collect()
    }

    /// The entries at or under `dir` (one range of the ordered map).
    pub fn under<'a>(&'a self, dir: &'a Path) -> impl Iterator<Item = (&'a Path, &'a FileInfo)> + 'a {
        use std::ops::Bound;
        self.files.range::<Path, _>((Bound::Included(dir), Bound::Unbounded)).map(|(p, f)| (&**p, f)).take_while(move |(p, _)| p.starts_with(dir))
    }

    /// Remove every entry under `dir`; returns how many.
    pub fn remove_under(&mut self, dir: &Path) -> usize {
        let gone: Vec<PathBuf> = self.under(dir).map(|(p, _)| p.to_path_buf()).collect();
        let n = gone.len();
        for p in gone {
            self.remove(&p);
        }
        n
    }

    /// Walk `dir` (a root or a directory inside one) and add its candidates. Stays on the
    /// device of `dir`, never enters `.jj`/`.git` or a quarantine directory, ignores symlinks and
    /// special files. (Files named like the temporary clones of earlier versions,
    /// `.aivs-dedup.<pid>.<n>`, are ordinary files now: clones are made in the quarantine.)
    /// Directories in `skip` (other roots inside this one) are not entered.
    pub fn scan_skip(&mut self, dir: &Path, min_size: u64, skip: &[PathBuf]) {
        let Ok(md) = fs::symlink_metadata(dir) else { return };
        if !md.is_dir() {
            return;
        }
        let dev = md.dev();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if interrupted() {
                return;
            }
            yield_point();
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let name = e.file_name();
                let nb = name.as_bytes();
                if nb == b".jj" || nb == b".git" || nb == crate::quarantine::DIR.as_bytes() {
                    continue;
                }
                let Ok(ft) = e.file_type() else { continue };
                let p = e.path();
                if ft.is_dir() {
                    if !skip.contains(&p) && fs::symlink_metadata(&p).map(|m| m.dev() == dev).unwrap_or(false) {
                        stack.push(p);
                    }
                } else if ft.is_file() {
                    let Ok(m) = e.metadata() else { continue };
                    self.files_scanned += 1;
                    if self.files_scanned % 4096 == 0 {
                        progress(|p| p.files_scanned = self.files_scanned);
                    }
                    self.bytes_scanned += m.len();
                    if m.len() >= min_size.max(1) {
                        self.insert(p, FileInfo::of(&m));
                    }
                }
            }
        }
    }

    pub fn scan_roots(roots: &[Root], min_size: u64) -> Index {
        let mut ix = Index::default();
        for r in roots {
            ix.scan_root(roots, r, min_size);
        }
        ix
    }

    /// Scan root `r` of `roots` (skipping the other roots inside it).
    pub fn scan_root(&mut self, roots: &[Root], r: &Root, min_size: u64) {
        let skip: Vec<PathBuf> = roots.iter().filter(|o| o.path != r.path && o.path.starts_with(&r.path)).map(|o| o.path.clone()).collect();
        self.scan_skip(&r.path, min_size, &skip);
    }
}

// ---------------------------------------------------------------- pass

/// The state of one dedup pass: processes inspected once, busy roots, the hash cache, the
/// quarantine, and the replacements waiting for the next batch.
pub struct Pass<'a> {
    pub opts: &'a Opts,
    pub roots: &'a [Root],
    pub cache: &'a mut HashCache,
    pub q: &'a mut Quarantine,
    pub report: Report,
    busy: HashSet<usize>,
    open: sys::ProcFiles,
    now: SystemTime,
    t0: Instant,
    jobs: Vec<(Job, usize, usize)>,
    groups: Vec<GroupReport>,
    /// (size, every file of the cluster replaced)
    clusters: Vec<(u64, bool)>,
    /// Replacements that failed for a lasting reason (`PERMANENT`), by (dev, inode): skipped with
    /// the same reason while the file's version is unchanged. The watcher keeps it between its
    /// passes and clears it at each full rescan.
    pub failed: Failed,
}

pub type Failed = HashMap<(u64, u64), ((u64, u64, u64, (i64, i64), (i64, i64)), String)>;

/// Skip reasons that the same file would hit again (unlike `open`, `changed`, `no_space`).
pub const PERMANENT: &[&str] = &["metadata", "clone_failed", "permission"];

/// One file of a size group.
struct Member {
    path: PathBuf,
    root: usize,
    st: Stat,
    fp: Option<Vec<(i64, i64)>>,
    /// Why it can't be replaced (it can still be a clone source).
    no_dst: Option<&'static str>,
}

impl<'a> Pass<'a> {
    pub fn new(opts: &'a Opts, roots: &'a [Root], cache: &'a mut HashCache, q: &'a mut Quarantine) -> Pass<'a> {
        let procs = sys::proc_files(true);
        let mut busy = HashSet::new();
        for (_, cwd) in &procs.cwds {
            if let Some((i, _)) = classify_any(roots, cwd) {
                busy.insert(i);
            }
        }
        let mut report = Report { dry_run: opts.dry_run, ..Default::default() };
        report.bases = roots.iter().filter(|r| r.kind == Kind::Base).count();
        report.workspaces = roots.iter().filter(|r| r.kind == Kind::Workspace).count();
        report.checkout = roots.iter().any(|r| r.kind == Kind::Checkout);
        let mut b: Vec<usize> = busy.iter().copied().collect();
        b.sort();
        report.busy_workspaces = b.iter().map(|&i| roots[i].name.clone()).collect();
        if opts.include_busy {
            busy.clear();
        }
        let open = if hook::blind() { sys::ProcFiles::default() } else { procs };
        Pass { opts, roots, cache, q, report, busy, open, now: SystemTime::now(), t0: Instant::now(), jobs: vec![], groups: vec![], clusters: vec![], failed: HashMap::new() }
    }

    /// Roots where a process has its working directory, but that had no file changes for the quiet
    /// period (the maintenance daemon knows from FSEvents): their files may be replaced (an agent
    /// idling in its shell, the user's terminal in the checkout). The open-file check still applies.
    pub fn allow_idle(&mut self, idle: &HashSet<PathBuf>) {
        let roots = self.roots;
        self.busy.retain(|&i| !idle.contains(&roots[i].path));
    }

    /// Dedup every size group of `ix` (all of them, or only `sizes`).
    pub fn run(&mut self, ix: &Index, sizes: Option<&HashSet<u64>>) {
        self.report.files_scanned = ix.files_scanned;
        self.report.bytes_scanned = ix.bytes_scanned;
        self.report.candidates = ix.files.len() as u64;
        let mut groups = ix.groups(sizes);
        // Biggest first: they matter most if the pass is interrupted.
        groups.sort_by(|a, b| b.0.cmp(&a.0));
        let total = groups.len();
        progress(|p| {
            p.phase = "deduplicating".into();
            p.groups_total = total;
        });
        for (gi, (size, paths)) in groups.into_iter().enumerate() {
            if interrupted() {
                break;
            }
            yield_point();
            if gi % 64 == 0 {
                let (h, r, b) = (self.report.hashed_bytes, self.report.replaced, self.report.bytes_reclaimed);
                progress(|p| {
                    p.groups_done = gi;
                    p.hashed_bytes = h;
                    p.replaced = r;
                    p.bytes_reclaimed = b;
                });
            }
            self.group(size, &paths);
            if self.jobs.len() >= BATCH {
                self.flush();
            }
        }
        self.flush();
        for (size, all) in std::mem::take(&mut self.clusters) {
            if all {
                self.report.bytes_reclaimed += size;
            }
        }
        self.report.groups.extend(std::mem::take(&mut self.groups).into_iter().filter(|g| !g.replace.is_empty()));
        self.report.ms = self.t0.elapsed().as_millis() as u64;
    }

    /// Run the waiting replacements.
    fn flush(&mut self) {
        if self.jobs.is_empty() {
            return;
        }
        let jobs = std::mem::take(&mut self.jobs);
        let plain: Vec<&Job> = jobs.iter().map(|(j, _, _)| j).collect();
        let rs = replace_batch(self.q, self.roots, &plain, &mut self.report);
        let qs = self.q.summary();
        progress(|p| {
            p.quarantine_files = qs.files as u64;
            p.quarantine_bytes = qs.bytes;
        });
        for ((j, gi, ci), r) in jobs.iter().zip(rs) {
            match r {
                Ok(()) => {
                    self.report.replaced += 1;
                    self.groups[*gi].replace.push(j.dst.clone());
                    // The new inode has the same content: no re-hash next time.
                    if let Ok(st) = lstat(&j.dst) {
                        self.cache.put(&st, &j.hash);
                    }
                }
                Err(Skip(why)) => {
                    self.report.skip(&j.dst, why);
                    self.clusters[*ci].1 = false;
                    if PERMANENT.contains(&why) {
                        self.failed.insert((j.st.dev, j.st.ino), (j.st.version(), why.to_string()));
                    }
                }
            }
        }
    }

    fn group(&mut self, size: u64, paths: &[&Path]) {
        // Fresh stat, eligibility, physical extents.
        let mut ms: Vec<Member> = vec![];
        for (k, p) in paths.iter().enumerate() {
            if k % 256 == 255 && interrupted() {
                return;
            }
            let p: &Path = p;
            let Some((root, _)) = classify(self.roots, p) else { continue };
            let Ok(f) = open_nofollow(p) else { continue };
            let Ok(st) = fstat(&f) else { continue };
            if st.mode & libc::S_IFMT as u32 != libc::S_IFREG as u32 || st.size != size {
                continue;
            }
            if st.age(self.now) < self.opts.quiet {
                self.report.skip(p, "quiet_period");
                continue;
            }
            if st.flags & BAD_FLAGS != 0 {
                self.report.skip(p, "flags");
                continue;
            }
            let failed_before = self.failed.get(&(st.dev, st.ino)).filter(|(v, _)| *v == st.version()).map(|(_, why)| why.clone());
            let no_dst = if let Some(why) = failed_before {
                Some(PERMANENT.iter().copied().find(|r| *r == why).unwrap_or("metadata"))
            } else if st.nlink > 1 {
                Some("hard_linked")
            } else if self.open.contains(&(st.dev as u32, st.ino)) {
                Some("open")
            } else if self.busy.contains(&root) {
                Some("busy_workspace")
            } else if st.dev != self.q.dev {
                Some("other_volume")
            } else {
                None
            };
            ms.push(Member { path: p.to_path_buf(), root, st, fp: extents(&f, size), no_dst });
        }
        if ms.len() < 2 {
            return;
        }
        if ms[0].fp.is_some() && ms.iter().all(|m| m.fp == ms[0].fp) {
            // One cluster: all share blocks; identical content without reading it.
            self.report.already_shared += ms.len() as u64 - 1;
            return;
        }
        // Hash.
        let mut by_hash: HashMap<String, Vec<Member>> = HashMap::new();
        for m in ms {
            let h = match self.cache.get(&m.st) {
                Some(h) => {
                    self.report.hash_cache_hits += 1;
                    h
                }
                None => {
                    if interrupted() {
                        return;
                    }
                    let Ok(h) = hash_file(&m.path, size) else { continue };
                    self.report.hashed_files += 1;
                    self.report.hashed_bytes += size;
                    // Unchanged while hashing?
                    match lstat(&m.path) {
                        Ok(now) if now.version() == m.st.version() => {}
                        _ => {
                            self.report.skip(&m.path, "changed");
                            continue;
                        }
                    }
                    self.cache.put(&m.st, &h);
                    h
                }
            };
            by_hash.entry(h).or_default().push(m);
        }
        let mut hs: Vec<_> = by_hash.into_iter().filter(|(_, v)| v.len() >= 2).collect();
        hs.sort_by(|a, b| a.0.cmp(&b.0));
        for (h, members) in hs {
            self.dedup_identical(size, h, members);
        }
    }

    /// `members` have the same content: make them all share the blocks of the largest cluster.
    fn dedup_identical(&mut self, size: u64, hash: String, members: Vec<Member>) {
        // Clusters: same extent list. Unknown extents: a cluster of one.
        let mut clusters: Vec<Vec<Member>> = vec![];
        for m in members {
            match clusters.iter_mut().find(|c| m.fp.is_some() && c[0].fp == m.fp) {
                Some(c) => c.push(m),
                None => clusters.push(vec![m]),
            }
        }
        let roots = self.roots;
        let has_base = |c: &Vec<Member>| c.iter().any(|m| roots[m.root].kind == Kind::Base);
        // Source: the cluster with the most files that can't be replaced anyway (open, busy,
        // hard-linked), then the biggest, then one with a base file (bases live longest).
        let fixed = |c: &Vec<Member>| c.iter().filter(|m| m.no_dst.is_some()).count();
        clusters.sort_by(|a, b| {
            fixed(b).cmp(&fixed(a)).then(b.len().cmp(&a.len())).then(has_base(b).cmp(&has_base(a))).then(a[0].path.cmp(&b[0].path))
        });
        let mut it = clusters.into_iter();
        let src_cluster = it.next().expect("two or more members");
        let si = src_cluster.iter().position(|m| roots[m.root].kind == Kind::Base).unwrap_or(0);
        let src = src_cluster[si].path.clone();
        let gi = self.groups.len();
        self.groups.push(GroupReport { size, hash: hash.clone(), source: src.clone(), shared: src_cluster.len() - 1, replace: vec![] });
        self.report.already_shared += (src_cluster.len() - 1) as u64;
        for c in it {
            self.report.already_shared += (c.len() - 1) as u64;
            let ci = self.clusters.len();
            self.clusters.push((size, true));
            for m in &c {
                self.report.duplicates += 1;
                if STOP.load(Ordering::Relaxed) {
                    self.clusters[ci].1 = false;
                    continue;
                }
                if let Some(why) = m.no_dst {
                    self.report.skip(&m.path, why);
                    self.clusters[ci].1 = false;
                    continue;
                }
                if self.opts.dry_run {
                    self.groups[gi].replace.push(m.path.clone());
                    continue;
                }
                self.jobs.push((Job { src: src.clone(), dst: m.path.clone(), st: m.st, hash: hash.clone(), root: m.root }, gi, ci));
                if self.jobs.len() >= BATCH {
                    self.flush();
                }
            }
        }
    }
}

// ---------------------------------------------------------------- replace

/// Why a replacement was not done (a stable snake_case reason).
#[derive(Debug, PartialEq, Eq)]
pub struct Skip(pub &'static str);

#[cfg(test)]
fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).expect("path without NUL")
}

fn ts(t: (i64, i64)) -> libc::timespec {
    libc::timespec { tv_sec: t.0, tv_nsec: t.1 }
}

fn same_bytes(a: &File, b: &File) -> io::Result<bool> {
    let (mut a, mut b) = (a, b);
    let mut ba = vec![0u8; 1 << 20];
    let mut bb = vec![0u8; 1 << 20];
    for k in 0u64.. {
        if k % 16 == 15 && interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        let n = read_full(&mut a, &mut ba)?;
        let m = read_full(&mut b, &mut bb)?;
        if n != m || ba[..n] != bb[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
    unreachable!()
}

fn read_full(f: &mut &File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Extended attributes the kernel manages itself: setting or removing them succeeds, but the
/// kernel keeps its own value (`com.apple.provenance`: which app made the file, attached by the
/// sandbox/app-management layer to files written by tracked processes; `com.apple.rootless`: SIP).
/// They are not copied onto a clone and not compared: a clone made by aivs gets aivs' own
/// provenance, so before this every file a tracked app (an installer, pnpm run from an IDE) had
/// written failed the metadata check, forever. `com.apple.quarantine` (Gatekeeper's download
/// flag) is an ordinary attribute that can be set and removed, and stays copied and compared: a
/// downloaded executable keeps its quarantine flag after dedup.
pub const KERNEL_XATTRS: &[&[u8]] = &[b"com.apple.provenance", b"com.apple.rootless"];

/// The file's extended attribute names, sorted, without `KERNEL_XATTRS`.
pub fn xattr_names(f: &File) -> io::Result<Vec<CString>> {
    // SAFETY: size query, then fill.
    let n = unsafe { libc::flistxattr(f.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; n as usize + 1];
    let n = unsafe { libc::flistxattr(f.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len(), 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    let mut v: Vec<CString> = buf.split(|&b| b == 0).filter(|s| !s.is_empty() && !KERNEL_XATTRS.contains(s)).map(|s| CString::new(s).unwrap()).collect();
    v.sort();
    Ok(v)
}

pub fn get_xattr(f: &File, name: &CString) -> io::Result<Vec<u8>> {
    // SAFETY: size query, then fill.
    let n = unsafe { libc::fgetxattr(f.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; n as usize];
    let n = unsafe { libc::fgetxattr(f.as_raw_fd(), name.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len(), 0, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(buf)
}

fn ok(r: libc::c_int) -> io::Result<()> {
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Make `t` (the clone) carry `d`'s metadata: xattrs (exactly), ACL, owner, mode, times
/// (atime/mtime as recorded in `st`, creation time) and flags.
fn copy_metadata(d: &File, t: &File, st: &Stat) -> io::Result<()> {
    let (dfd, tfd) = (d.as_raw_fd(), t.as_raw_fd());
    for n in xattr_names(t)? {
        // SAFETY: valid fd and C string.
        ok(unsafe { libc::fremovexattr(tfd, n.as_ptr(), 0) })?;
    }
    for n in xattr_names(d)? {
        let v = get_xattr(d, &n)?;
        // SAFETY: valid fd, C string and buffer.
        ok(unsafe { libc::fsetxattr(tfd, n.as_ptr(), v.as_ptr() as *const _, v.len(), 0, 0) })?;
    }
    // ACL (and mode/owner, which are set again below).
    // SAFETY: valid fds; no state object.
    ok(unsafe { libc::fcopyfile(dfd, tfd, std::ptr::null_mut(), libc::COPYFILE_ACL) })?;
    let tst = fstat(t)?;
    if (tst.uid, tst.gid) != (st.uid, st.gid) {
        // SAFETY: valid fd.
        ok(unsafe { libc::fchown(tfd, st.uid, st.gid) })?;
    }
    ok(unsafe { libc::fchmod(tfd, (st.mode & 0o7777) as libc::mode_t) })?;
    let times = [ts(st.atime), ts(st.mtime)];
    ok(unsafe { libc::futimens(tfd, times.as_ptr()) })?;
    // Creation time (best effort: Finder and Spotlight show it; builds don't use it).
    let mut al: libc::attrlist = unsafe { std::mem::zeroed() };
    al.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    al.commonattr = libc::ATTR_CMN_CRTIME;
    let mut bt = ts(st.btime);
    let _ = unsafe {
        libc::fsetattrlist(tfd, &mut al as *mut _ as *mut _, &mut bt as *mut _ as *mut _, std::mem::size_of::<libc::timespec>(), 0)
    };
    if tst.flags != st.flags {
        ok(unsafe { libc::fchflags(tfd, st.flags) })?;
    }
    Ok(())
}

/// One planned replacement: `dst` (recorded as `st` when it was hashed to `hash`) becomes a clone
/// of `src`.
pub struct Job {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub st: Stat,
    pub hash: String,
    /// Index into the roots of the pass.
    pub root: usize,
}

/// A clone ready to be swapped in.
struct Prepared {
    job: usize,
    id: String,
    dirf: File,
    name: CString,
    /// The old file (`dst` as checked), open.
    d: File,
    entry: Entry,
}

fn errno_reason(e: &io::Error, default: &'static str) -> &'static str {
    match e.raw_os_error() {
        Some(libc::ENOSPC) | Some(libc::EDQUOT) => "no_space",
        Some(libc::EACCES) | Some(libc::EPERM) | Some(libc::EROFS) => "permission",
        Some(libc::EXDEV) => "other_volume",
        Some(libc::ENOENT) | Some(libc::ENOTDIR) => "changed",
        _ => default,
    }
}

/// Step 1 of the module docs for one job: the clone in quarantine, checked and with `dst`'s
/// metadata, and the entry to journal.
fn prepare(q: &mut Quarantine, roots: &[Root], i: usize, j: &Job) -> Result<Prepared, Skip> {
    fn err<E>(_: E) -> Skip {
        Skip("error")
    }
    if j.st.dev != q.dev {
        return Err(Skip("other_volume"));
    }
    let (Some(dir), Some(name)) = (j.dst.parent(), j.dst.file_name()) else { return Err(Skip("error")) };
    let rel = j.dst.strip_prefix(&roots[j.root].path).map_err(|_| Skip("error"))?.to_path_buf();
    let dirf = crate::quarantine::open_dir(dir).map_err(|e| Skip(errno_reason(&e, "changed")))?;
    let name = CString::new(name.as_bytes()).map_err(err)?;
    let s = open_nofollow(&j.src).map_err(err)?;
    if !daemon_may_write() {
        return Err(Skip("gone"));
    }
    let id = q.new_id();
    let cid = CString::new(id.as_str()).unwrap();
    // SAFETY: valid fds and C string.
    if unsafe { libc::fclonefileat(s.as_raw_fd(), q.dirf.as_raw_fd(), cid.as_ptr(), CLONE_NOFOLLOW) } != 0 {
        let e = io::Error::last_os_error();
        return Err(Skip(errno_reason(&e, "clone_failed")));
    }
    let fail = |q: &Quarantine, why: &'static str| {
        let _ = q.unlink(&id);
        Skip(why)
    };
    hook::at("after_clone", &j.dst, &q.path(&id));
    let Ok(d) = crate::quarantine::open_at(Some(&dirf), &name) else { return Err(fail(q, "changed")) };
    match fstat(&d) {
        Ok(x) if x.version() == j.st.version() && x.nlink == 1 => {}
        _ => return Err(fail(q, "changed")),
    }
    let Ok(t) = q.open_file(&id) else { return Err(fail(q, "error")) };
    match same_bytes(&t, &d) {
        Ok(true) => {}
        Ok(false) => return Err(fail(q, "content_differs")),
        Err(_) => return Err(fail(q, "error")),
    }
    if copy_metadata(&d, &t, &j.st).is_err() {
        return Err(fail(q, "metadata"));
    }
    let (Ok((tm, tst)), Ok((dm, dst))) = (crate::quarantine::meta_of(&t), crate::quarantine::meta_of(&d)) else { return Err(fail(q, "error")) };
    if (tm.size, tm.mode, tm.uid, tm.gid, tm.mtime, tm.flags, &tm.xattrs) != (dm.size, dm.mode, dm.uid, dm.gid, dm.mtime, dm.flags, &dm.xattrs) {
        return Err(fail(q, "metadata"));
    }
    let entry = Entry {
        id: id.clone(),
        state: "swapping".into(),
        dev: j.st.dev,
        root: crate::quarantine::root_key(&roots[j.root]),
        rel,
        dst: j.dst.clone(),
        q: Side { ino: tst.ino, meta: tm, ctime: Some(tst.ctime), hash: Some(j.hash.clone()) },
        d: Side { ino: dst.ino, meta: dm, ctime: Some(dst.ctime), hash: Some(j.hash.clone()) },
        since_ms: crate::quarantine::now_ms(),
        note: String::new(),
        outcome: String::new(),
    };
    Ok(Prepared { job: i, id, dirf, name, d, entry })
}

/// Replace a batch of duplicates (module docs, steps 1-4). The old files go to quarantine
/// (safeguard 2); `report.swapped_back` counts the ones safeguard 1 put back.
pub fn replace_batch(q: &mut Quarantine, roots: &[Root], jobs: &[&Job], report: &mut Report) -> Vec<Result<(), Skip>> {
    let mut res: Vec<Result<(), Skip>> = jobs.iter().map(|_| Err(Skip("error"))).collect();
    let mut ready = vec![];
    for (i, j) in jobs.iter().enumerate() {
        if STOP.load(Ordering::Relaxed) {
            res[i] = Err(Skip("stopped"));
            continue;
        }
        match prepare(q, roots, i, j) {
            Ok(p) => ready.push(p),
            Err(s) => res[i] = Err(s),
        }
    }
    if ready.is_empty() {
        return res;
    }
    // Step 2: durable before any swap.
    for p in &ready {
        q.record(&p.entry);
    }
    let t = Instant::now();
    let synced = q.sync();
    report.safety_ms.journal += t.elapsed().as_millis() as u64;
    if synced.is_err() {
        for p in &ready {
            let _ = q.unlink(&p.id);
            q.done(&p.entry, "aborted");
            res[p.job] = Err(Skip("error"));
        }
        let _ = q.sync();
        return res;
    }
    // A fresh look at who holds the files to replace (the pass's look may be minutes old): a file
    // open for writing now is left alone (`open`), so few writers are left to meet a swap.
    let pre_set: HashSet<(u32, u64)> = ready.iter().map(|p| (p.entry.dev as u32, p.entry.d.ino)).collect();
    // (With mappings: a mapping made since the pass looked, written after the swap and unmapped
    // before the holder check, is otherwise seen only by the hash after it, and a write to the
    // path meanwhile makes a conflict. The stress oracle found that.)
    let t = Instant::now();
    let pre = holders(&pre_set);
    report.safety_ms.scans += t.elapsed().as_millis() as u64;
    report.safety_ms.scan_count += 1;
    // Step 3: swap.
    let mut swapped = vec![];
    for p in ready {
        let j = jobs[p.job];
        if pre.open.get(&(p.entry.dev as u32, p.entry.d.ino)).is_some_and(|a| a.write) {
            if q.stat(&p.id).map(|s| s.ino).ok() == Some(p.entry.q.ino) {
                let _ = q.unlink(&p.id);
                q.done(&p.entry, "aborted");
            }
            res[p.job] = Err(Skip("open"));
            continue;
        }
        let abort = |q: &mut Quarantine, p: &Prepared| {
            // Not swapped: the file in quarantine is still our clone.
            if q.stat(&p.id).map(|s| s.ino).ok() == Some(p.entry.q.ino) {
                let _ = q.unlink(&p.id);
                q.done(&p.entry, "aborted");
            }
        };
        hook::at("before_check", &j.dst, &q.path(&p.id));
        match crate::quarantine::stat_at(&p.dirf, &p.name) {
            Ok(x) if x.version() == j.st.version() && x.nlink == 1 => {}
            _ => {
                abort(q, &p);
                res[p.job] = Err(Skip("changed"));
                continue;
            }
        }
        hook::at("before_swap", &j.dst, &q.path(&p.id));
        if let Err(e) = q.swap(&p.id, &p.dirf, &p.name) {
            abort(q, &p);
            res[p.job] = Err(Skip(errno_reason(&e, "error")));
            continue;
        }
        hook::at("after_swap", &j.dst, &q.path(&p.id));
        hook::trace(&mut q.log, || format!("swapped {} (old {} -> quarantine {}, clone {})", j.dst.display(), p.entry.d.ino, p.id, p.entry.q.ino));
        let qs = q.stat(&p.id).ok();
        if qs.map(|s| s.ino) != Some(p.entry.d.ino) {
            // Something else was at `dst` by the time of the swap (renamed in, an editor's save,
            // a symlink or a directory): put it back.
            let mut e = p.entry.clone();
            let back = crate::quarantine::stat_at(&p.dirf, &p.name).map(|s| s.ino).ok() == Some(p.entry.q.ino) && q.swap(&p.id, &p.dirf, &p.name).is_ok();
            if back && q.stat(&p.id).map(|s| s.ino).ok() == Some(p.entry.q.ino) {
                // The clone is back in quarantine; it was at `dst` for an instant: keep it the
                // grace period like any other.
                e.state = "held".into();
                e.q.ctime = None;
                e.d.ctime = None;
                q.record(&e);
            } else {
                e.state = "conflict".into();
                e.note = format!("the file at {} changed during the replacement; what was swapped out is kept here", j.dst.display());
                if let Ok(f) = q.open_file(&p.id) {
                    if let Ok((m, st)) = crate::quarantine::meta_of(&f) {
                        e.q = Side { ino: st.ino, meta: m, ctime: Some(st.ctime), hash: None };
                    }
                }
                q.record(&e);
            }
            report.swapped_back += 1;
            res[p.job] = Err(Skip("changed"));
            continue;
        }
        // Nothing else here: the swaps of a batch follow each other closely, right after the
        // look at holders above, and the checks below follow them.
        let cs = crate::quarantine::stat_at(&p.dirf, &p.name).ok();
        let mut e = p.entry.clone();
        // From now on q is the old file (baseline: as checked), d the clone at `dst`.
        std::mem::swap(&mut e.q, &mut e.d);
        e.q.ctime = qs.map(|s| s.ctime);
        e.d.ctime = cs.filter(|s| s.ino == e.d.ino).map(|s| s.ctime);
        e.state = "held".into();
        e.since_ms = crate::quarantine::now_ms();
        swapped.push((p, e));
    }
    // Safeguard 1, part two: who holds the old inodes now (one enumeration for the batch); then
    // the content and metadata again. The old file is only reachable in quarantine (and through
    // fds and mappings made before the swap, which the enumeration saw), so a write it missed (by
    // a writer gone before it) is visible now.
    let set: HashSet<(u32, u64)> = swapped.iter().map(|(_, e)| (e.dev as u32, e.q.ino)).collect();
    // File descriptors first (fast): their writers are put back before the slower look at
    // mappings, shortening the time the path has the clone while the old file is written.
    let t = Instant::now();
    let fds = if swapped.is_empty() || hook::blind() { sys::ProcFiles::default() } else { sys::proc_fd_holders(&set) };
    report.safety_ms.scans += t.elapsed().as_millis() as u64;
    report.safety_ms.scan_count += 1;
    let mut rest = vec![];
    for (p, mut e) in swapped {
        let j = jobs[p.job];
        if fds.open.get(&(e.dev as u32, e.q.ino)).is_some_and(|a| a.write) {
            hook::trace(&mut q.log, || format!("fd writer holds {} ({})", j.dst.display(), e.q.ino));
            q.record(&e);
            match q.restore(&mut e, &j.dst, None, &holders) {
                crate::quarantine::Restore::Restored => {
                    report.swapped_back += 1;
                    res[p.job] = Err(Skip("open_for_writing"));
                }
                crate::quarantine::Restore::Conflict => {
                    report.conflicts += 1;
                    q.log.push(format!("conflict: {} (`jj aivs dedup --recover`)", e.note));
                    res[p.job] = Err(Skip("changed"));
                }
                _ => res[p.job] = Err(Skip("changed")),
            }
            continue;
        }
        rest.push((p, e));
    }
    // Safeguard 1, part one: each old file's full metadata and content, as checked (its ctime
    // changed with the rename, so it can't tell): a write between the last check and the swap,
    // or by a writer gone before the look at descriptors.
    let mut rest2 = vec![];
    for (p, mut e) in rest {
        let j = jobs[p.job];
        let t = Instant::now();
        // (The stat before the hash: a write during the hash moves the ctime past it.)
        let before = crate::quarantine::meta_of(&p.d).ok();
        let changed = before.as_ref().is_none_or(|(m, _)| *m != e.q.meta)
            || crate::quarantine::hash_fd(&p.d).ok().as_deref() != Some(j.hash.as_str());
        report.safety_ms.rehash += t.elapsed().as_millis() as u64;
        if changed {
            q.record(&e);
            match q.restore(&mut e, &j.dst, None, &holders) {
                crate::quarantine::Restore::Restored => report.swapped_back += 1,
                crate::quarantine::Restore::Conflict => {
                    report.conflicts += 1;
                    q.log.push(format!("conflict: {} (`jj aivs dedup --recover`)", e.note));
                }
                // `dst` changed or is held too: the sweep decides (restore or conflict).
                _ => {}
            }
            res[p.job] = Err(Skip("changed"));
            continue;
        }
        // The ctime from here on: the check after the next enumeration hashes again only if it
        // moved.
        e.q.ctime = before.map(|(_, st)| st.ctime).or(e.q.ctime);
        rest2.push((p, e));
    }
    let swapped = rest2;
    let set: HashSet<(u32, u64)> = swapped.iter().map(|(_, e)| (e.dev as u32, e.q.ino)).collect();
    let t = Instant::now();
    let found = if swapped.is_empty() { sys::ProcFiles::default() } else { holders(&set) };
    report.safety_ms.scans += t.elapsed().as_millis() as u64;
    report.safety_ms.scan_count += 1;
    for (p, mut e) in swapped {
        let j = jobs[p.job];
        hook::at("after_holder", &j.dst, &q.path(&p.id));
        let writer = found.open.get(&(e.dev as u32, e.q.ino)).is_some_and(|a| a.write);
        hook::trace(&mut q.log, || format!("holders of {} ({}): {:?}", j.dst.display(), e.q.ino, found.open.get(&(e.dev as u32, e.q.ino))));
        let t = Instant::now();
        // The content again only if the ctime moved since the check right after the swap: writes
        // through a descriptor move it at once; stores through a shared mapping only at msync or
        // munmap, and a mapping still in place is a writer the enumeration saw.
        let now = crate::quarantine::meta_of(&p.d).ok();
        let changed = writer
            || now.as_ref().is_none_or(|(m, _)| *m != e.q.meta)
            || (now.as_ref().map(|(_, st)| Some(st.ctime)) != Some(e.q.ctime) && crate::quarantine::hash_fd(&p.d).ok().as_deref() != Some(j.hash.as_str()));
        report.safety_ms.rehash += t.elapsed().as_millis() as u64;
        if changed {
            q.record(&e);
            match q.restore(&mut e, &j.dst, None, &holders) {
                crate::quarantine::Restore::Restored => {
                    report.swapped_back += 1;
                    res[p.job] = Err(Skip(if writer { "open_for_writing" } else { "changed" }));
                }
                crate::quarantine::Restore::Conflict => {
                    report.conflicts += 1;
                    q.log.push(format!("conflict: {} (`jj aivs dedup --recover`)", e.note));
                    res[p.job] = Err(Skip("changed"));
                }
                // `dst` changed or is held too, or the swap failed: the old file stays in
                // quarantine and the sweep decides (restore, conflict or delete).
                _ => res[p.job] = Err(Skip("changed")),
            }
            continue;
        }
        q.record(&e);
        res[p.job] = Ok(());
    }
    if let Err(e) = q.sync() {
        q.log.push(format!("quarantine journal sync failed: {e}"));
    }
    res
}

/// Test hooks (`AIVS_DEDUP_TEST_HOOK`), so tests can hit each window of a replacement
/// deterministically. Unset (always, in normal use): every call returns at once. A comma-separated
/// list of:
/// * `<stage>=sleep:<seconds>`: sleep at that stage;
/// * `<stage>=wait:<dir>`: write `<dir>/<stage>.reached` (`dst`, newline, quarantine path), wait
///   for `<dir>/<stage>.go` (at most 120 s), remove both, continue;
/// * `<stage>=kill[:<n>]`: SIGKILL this process the n-th time (default 1st) the stage is reached;
/// * `random=<ms>` (with `seed=<n>`): sleep a random 0..ms at the stages before a swap
///   (`after_clone`, `before_check`, `before_swap`) and in sweeps (`sweep`, `before_delete`),
///   widening the windows where other processes act. Not after a swap: how quickly a changed or
///   written file is put back is what the safeguards are measured by (`<stage>=sleep:` widens
///   those on purpose);
/// * `blind`: process inspection sees nothing (as for processes of other users).
///
/// Stages: `after_clone`, `before_check` (before the last check before the swap), `after_swap`,
/// `before_swap` (after that check, right before the swap), `after_holder` (after the holder check,
/// per file), `sweep` (per quarantine entry), `before_restore`, `after_restore_swap`,
/// `before_delete`.
pub mod hook {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    enum Act {
        Sleep(Duration),
        Wait(PathBuf),
        Kill(u64),
    }

    struct Hooks {
        acts: HashMap<String, Act>,
        random_ms: u64,
        blind: bool,
        seed: AtomicU64,
        counts: Mutex<HashMap<String, u64>>,
    }

    fn get() -> Option<&'static Hooks> {
        static H: OnceLock<Option<Hooks>> = OnceLock::new();
        H.get_or_init(|| {
            let v = std::env::var("AIVS_DEDUP_TEST_HOOK").ok().filter(|v| !v.is_empty())?;
            let mut h = Hooks { acts: HashMap::new(), random_ms: 0, blind: false, seed: AtomicU64::new(0x9e3779b97f4a7c15 ^ std::process::id() as u64), counts: Mutex::new(HashMap::new()) };
            for item in v.split(',') {
                let (k, val) = item.split_once('=').unwrap_or((item, ""));
                match (k, val.split_once(':')) {
                    ("blind", _) => h.blind = true,
                    ("random", _) => h.random_ms = val.parse().unwrap_or(0),
                    ("seed", _) => h.seed = AtomicU64::new(val.parse::<u64>().unwrap_or(1).wrapping_mul(0x9e3779b97f4a7c15) | 1),
                    (_, Some(("sleep", t))) => {
                        h.acts.insert(k.into(), Act::Sleep(Duration::from_secs_f64(t.parse().unwrap_or(0.0))));
                    }
                    (_, Some(("wait", d))) => {
                        h.acts.insert(k.into(), Act::Wait(PathBuf::from(d)));
                    }
                    (_, Some(("kill", n))) => {
                        h.acts.insert(k.into(), Act::Kill(n.parse().unwrap_or(1)));
                    }
                    (_, None) if val == "kill" => {
                        h.acts.insert(k.into(), Act::Kill(1));
                    }
                    _ => eprintln!("AIVS_DEDUP_TEST_HOOK: ignoring {item:?}"),
                }
            }
            Some(h)
        })
        .as_ref()
    }

    /// Any test hook set (traces go to the log then).
    pub fn active() -> bool {
        get().is_some()
    }

    /// A trace line with the time of the event (only with a test hook set).
    pub fn trace(log: &mut Vec<String>, msg: impl FnOnce() -> String) {
        if active() {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            log.push(format!("trace {}.{:03} {}", t.as_secs(), t.subsec_millis(), msg()));
        }
    }

    /// Process inspection disabled (`blind`).
    pub fn blind() -> bool {
        get().is_some_and(|h| h.blind)
    }

    pub fn at(stage: &str, dst: &Path, qpath: &Path) {
        let Some(h) = get() else { return };
        if h.random_ms > 0 && matches!(stage, "after_clone" | "before_check" | "before_swap" | "sweep" | "before_delete") {
            // xorshift
            let mut x = h.seed.load(Ordering::Relaxed);
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            h.seed.store(x, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(x % (h.random_ms + 1)));
        }
        match h.acts.get(stage) {
            None => {}
            Some(Act::Sleep(d)) => std::thread::sleep(*d),
            Some(Act::Kill(n)) => {
                let mut c = h.counts.lock().unwrap();
                let k = c.entry(stage.into()).or_default();
                *k += 1;
                if *k == *n {
                    // SAFETY: plain kill of ourselves.
                    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
                }
            }
            Some(Act::Wait(dir)) => {
                let reached = dir.join(format!("{stage}.reached"));
                let go = dir.join(format!("{stage}.go"));
                let tmp = dir.join(format!(".{stage}.reached.tmp"));
                let _ = std::fs::write(&tmp, format!("{}\n{}\n", dst.display(), qpath.display())).and_then(|_| std::fs::rename(&tmp, &reached));
                let t = Instant::now();
                while !go.exists() && t.elapsed() < Duration::from_secs(120) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = std::fs::remove_file(&go);
                let _ = std::fs::remove_file(&reached);
            }
        }
    }
}

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// The maintenance daemon's home (set by `set_daemon_home`): long loops (scans, removals, size
/// groups) stop when it is gone, and pause while a foreground command holds `fg.lock`.
static DAEMON_HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
static LAST_CHECK: std::sync::Mutex<Option<(Instant, bool)>> = std::sync::Mutex::new(None);

pub fn set_daemon_home(home: &Path) {
    let _ = DAEMON_HOME.set(home.to_path_buf());
}

/// In the daemon: paths that exist for as long as its home and repository do (the home's marker
/// and the daemon's own lock, log and status files, the workspace directory, the repository's
/// `op_heads`/`store`/... and the checkout's `.jj`). Recorded at start (`set_daemon_sentinels`):
/// only those that existed then. `rm -rf` of the repository or the home unlinks some of them
/// early, so a missing one means "being deleted": from then on the daemon writes nothing.
static SENTINELS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
/// A sentinel was found missing once (sticky: the daemon never writes again, and stops).
static GONE: AtomicBool = AtomicBool::new(false);

pub fn set_daemon_sentinels(paths: Vec<PathBuf>) {
    let _ = SENTINELS.set(paths.into_iter().filter(|p| fs::symlink_metadata(p).is_ok()).collect());
}

/// May the daemon create a file now? Checks every sentinel afresh (a few `lstat`s); false
/// forever once one is missing. Always true outside the daemon (no sentinels). Call it right
/// before each file or directory the daemon creates in the home, a workspace or the checkout, so
/// it never adds an entry to a directory `rm -rf` is emptying (`rm` then fails with "Directory
/// not empty"). What remains is the gap between this check and the create (microseconds), while
/// `rm` has not yet unlinked any sentinel.
pub fn daemon_may_write() -> bool {
    if GONE.load(Ordering::Relaxed) {
        return false;
    }
    let Some(v) = SENTINELS.get() else { return true };
    if v.iter().all(|p| fs::symlink_metadata(p).is_ok()) {
        return true;
    }
    GONE.store(true, Ordering::Relaxed);
    false
}

/// Write `tmp` (with `write`) and rename it to `dst`, checking `daemon_may_write` again in between: at background
/// I/O priority the write can take long enough for an `rm -rf` to start.
pub fn write_then_rename(tmp: &Path, dst: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let r = File::create(tmp).and_then(|mut f| write(&mut f)).and_then(|_| {
        if !daemon_may_write() {
            return Err(io::Error::other("the aivs home or the repository is being deleted"));
        }
        fs::rename(tmp, dst)
    });
    if r.is_err() {
        let _ = fs::remove_file(tmp);
    }
    r
}

/// The daemon's home or repository is (being) deleted (sticky; see `daemon_may_write`).
pub fn daemon_gone() -> bool {
    GONE.load(Ordering::Relaxed)
}

/// A stop signal, or (in the daemon; checked at most every 250 ms) its home is gone. Long loops
/// check this every few thousand items, so SIGTERM stops a pass within about a second and a
/// deleted repository doesn't keep the daemon busy.
pub fn interrupted() -> bool {
    if STOP.load(Ordering::Relaxed) {
        return true;
    }
    if GONE.load(Ordering::Relaxed) {
        return true;
    }
    let Some(home) = DAEMON_HOME.get() else { return false };
    let mut g = LAST_CHECK.lock().unwrap();
    match *g {
        Some((t, gone)) if t.elapsed() < Duration::from_millis(250) => gone,
        _ => {
            let gone = !home.is_dir() || !daemon_may_write();
            *g = Some((Instant::now(), gone));
            gone
        }
    }
}

static LAST_YIELD: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// In the daemon: wait (up to 2 min) while a foreground command holds `fg.lock` (trash.rs; held
/// by `jj workspace add`, `jj aivs init`/`import`/`snapshot` while they clone, so the daemon's
/// scans don't compete with them; a precaution: the field re-test measured no difference for the
/// clone itself). Checked at most every 100 ms; free otherwise.
pub fn yield_point() {
    let Some(home) = DAEMON_HOME.get() else { return };
    {
        let mut g = LAST_YIELD.lock().unwrap();
        if g.is_some_and(|t| t.elapsed() < Duration::from_millis(100)) {
            return;
        }
        *g = Some(Instant::now());
    }
    let t = Instant::now();
    let mut said = false;
    while crate::trash::fg_busy(home) && !interrupted() && t.elapsed() < Duration::from_secs(120) {
        if !said {
            progress(|p| p.paused = true);
            said = true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if said {
        progress(|p| p.paused = false);
    }
}

/// What a running pass is doing (the daemon writes it to `maint.json` every 2 s).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Progress {
    /// `scanning`, `deduplicating`, `removing` (a vanished subtree)
    pub phase: String,
    pub full: bool,
    pub started_ms: u64,
    pub files_scanned: u64,
    pub groups_total: usize,
    pub groups_done: usize,
    pub hashed_bytes: u64,
    pub replaced: u64,
    pub bytes_reclaimed: u64,
    /// The quarantine as of the last batch.
    pub quarantine_files: u64,
    pub quarantine_bytes: u64,
    /// Waiting for a foreground command (`fg.lock`).
    #[serde(default)]
    pub paused: bool,
}

pub static PROGRESS: std::sync::Mutex<Option<Progress>> = std::sync::Mutex::new(None);

/// Update the running pass's progress (no-op outside one).
pub fn progress(f: impl FnOnce(&mut Progress)) {
    if let Some(p) = PROGRESS.lock().unwrap().as_mut() {
        f(p);
    }
}

pub fn progress_start(phase: &str, full: bool) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    *PROGRESS.lock().unwrap() = Some(Progress { phase: phase.into(), full, started_ms: now, ..Default::default() });
}

pub fn progress_end() {
    *PROGRESS.lock().unwrap() = None;
}

/// Stop cleanly (after the current replacement) on SIGINT/SIGTERM/SIGHUP, so no temporary
/// clone is left behind.
pub fn install_signal_handlers() {
    for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(s, on_signal as *const () as libc::sighandler_t) };
    }
}

// ---------------------------------------------------------------- lock

/// Serializes dedup passes (gc, a manual run and a watcher) on one home.
pub struct Lock(#[allow(dead_code)] File);

/// The home must exist (it is never created here: the daemon must not recreate a home that was
/// removed or moved away).
pub fn lock(home: &Path) -> Result<Lock> {
    let p = home.join("dedup.lock");
    if !daemon_may_write() {
        anyhow::bail!("the aivs home or the repository is being deleted");
    }
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).with_context(|| format!("open {}", p.display()))?;
    // SAFETY: valid fd.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        eprintln!("Waiting for {} (a pass of the aivs maintenance daemon or of another dedup)...", p.display());
        ok(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) }).with_context(|| format!("lock {}", p.display()))?;
    }
    Ok(Lock(f))
}

/// The lock if it is free now (None: a pass holds it).
pub fn try_lock(home: &Path) -> Option<Lock> {
    if !daemon_may_write() {
        return None;
    }
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(home.join("dedup.lock")).ok()?;
    // SAFETY: valid fd.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(Lock(f))
}

/// The holder enumeration used by sweeps (`blind` for tests).
pub fn holders(set: &HashSet<(u32, u64)>) -> sys::ProcFiles {
    if hook::blind() { sys::ProcFiles::default() } else { sys::proc_holders(set) }
}

/// Re-check the quarantine (with the lock held): see quarantine.rs.
pub fn sweep(q: &mut Quarantine, home: &Path, mnt: &Path, roots: &[Root], grace: Duration) -> crate::quarantine::SweepReport {
    let ctx = crate::quarantine::Ctx { home, mnt, roots };
    q.sweep(&ctx, grace, &holders)
}

/// One full pass over all bases and workspaces. The quarantine is swept first (one-shot runs
/// clean up after the daemon and after each other).
pub fn run(home: &Path, mnt: &Path, checkout: Option<&Path>, opts: &Opts) -> Result<Report> {
    let _l = lock(home)?;
    let roots = roots(home, mnt, checkout);
    let mut q = Quarantine::open(home)?;
    let sw = if opts.dry_run { Default::default() } else { sweep(&mut q, home, mnt, &roots, opts.grace) };
    let ix = Index::scan_roots(&roots, opts.min_size);
    let mut cache = HashCache::load(home);
    let mut pass = Pass::new(opts, &roots, &mut cache, &mut q);
    pass.run(&ix, None);
    let mut report = std::mem::take(&mut pass.report);
    report.sweep = sw;
    report.log = std::mem::take(&mut q.log);
    report.quarantine = q.summary();
    // Keep the entries of files that still exist (hashed or hit in this pass).
    if !opts.dry_run || cache.dirty {
        cache.save(true)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = crate::sys::test_dir(&format!("dedup-{tag}"));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::canonicalize(&d).unwrap()
    }

    fn data(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i as u32).wrapping_mul(2654435761).to_le_bytes()[0] ^ seed).collect()
    }

    fn setup(tag: &str) -> Option<(PathBuf, PathBuf, PathBuf)> {
        let home = tmpdir(tag);
        if crate::reflink::probe(&home).is_err() {
            eprintln!("no reflinks here, skipping");
            return None;
        }
        let mnt = home.join("workspaces");
        for d in ["bases/main.tree/t", "workspaces/a/t", "workspaces/b/t", "workspaces/a/.git", "workspaces/b/.git"] {
            fs::create_dir_all(home.join(d)).unwrap();
        }
        Some((home.clone(), mnt, home))
    }

    fn old_mtime(p: &Path) {
        let c = cstr(p);
        let t = libc::timespec { tv_sec: 1_600_000_000, tv_nsec: 123_456_789 };
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), 0) };
    }

    fn opts() -> Opts {
        Opts { min_size: 16 << 10, quiet: Duration::ZERO, grace: Duration::from_secs(600), dry_run: false, include_busy: true }
    }

    #[test]
    fn kernel_managed_xattrs_are_neither_copied_nor_compared() {
        // `com.apple.provenance`: the kernel keeps its own value whatever is set, so it must not
        // be part of the metadata check (the field test's 782 groups failed `metadata` forever).
        let Some((home, mnt, _)) = setup("prov") else { return };
        let big = data(100_000, 7);
        let (a, b) = (mnt.join("a/t/p.bin"), mnt.join("b/t/p.bin"));
        fs::write(&a, &big).unwrap();
        fs::write(&b, &big).unwrap();
        // Files this process writes usually carry provenance already (apps under app management);
        // a different value can't be forced from user space, so check the filter itself, and that
        // the replacement goes through either way.
        let raw = |p: &Path| std::process::Command::new("xattr").arg(p).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let names = xattr_names(&File::open(&b).unwrap()).unwrap();
        assert!(names.iter().all(|n| !KERNEL_XATTRS.contains(&n.as_bytes())), "{names:?}");
        if raw(&b).contains("com.apple.provenance") {
            eprintln!("provenance present on test files: filter exercised");
        }
        sys::setxattr(&b, "com.apple.quarantine", b"0081;00000000;aivs;").unwrap();
        old_mtime(&a);
        old_mtime(&b);
        let qn = CString::new("com.apple.quarantine").unwrap();
        let before = get_xattr(&File::open(&b).unwrap(), &qn).unwrap();
        let ino = lstat(&b).unwrap().ino;
        let r = run(&home, &mnt, None, &opts()).unwrap();
        // Gatekeeper's quarantine flag is compared like any attribute: the path keeps exactly its
        // value. Replaced, or (when this process is itself quarantine-tracked, as under an app
        // with LSFileQuarantineEnabled: the kernel then rewrites any quarantine value this
        // process sets on the clone) refused as `metadata` with the file untouched.
        let after = get_xattr(&File::open(&b).unwrap(), &qn).unwrap();
        assert_eq!(after, before);
        match r.replaced {
            1 => assert_ne!(lstat(&b).unwrap().ino, ino),
            _ => {
                assert_eq!(r.skipped.get("metadata"), Some(&1), "{r:?}");
                assert_eq!(lstat(&b).unwrap().ino, ino);
            }
        }
        // Without the quarantine flag (provenance only, filtered): replaced.
        let (c, d2) = (mnt.join("a/t/p2.bin"), mnt.join("b/t/p2.bin"));
        let big2 = data(100_000, 8);
        fs::write(&c, &big2).unwrap();
        fs::write(&d2, &big2).unwrap();
        old_mtime(&c);
        old_mtime(&d2);
        let r = run(&home, &mnt, None, &opts()).unwrap();
        assert_eq!(r.replaced, 1, "{r:?}");
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn lasting_failures_are_not_retried_until_the_file_changes() {
        let Some((home, mnt, _)) = setup("failmemo") else { return };
        let big = data(100_000, 9);
        // The source must be another file: a base file with a hard link (never a destination).
        let (a, b, c) = (home.join("bases/main.tree/t/f.bin"), mnt.join("b/t/f.bin"), mnt.join("a/t/g.bin"));
        for p in [&a, &b, &c] {
            fs::write(p, &big).unwrap();
            old_mtime(p);
        }
        fs::hard_link(&a, home.join("bases/main.tree/t/f2.bin")).unwrap();
        let roots = roots(&home, &mnt, None);
        let ix = Index::scan_roots(&roots, opts().min_size);
        let mut cache = HashCache::load(&home);
        let mut q = Quarantine::open(&home).unwrap();
        let st = lstat(&c).unwrap();
        let mut failed = Failed::new();
        failed.insert((st.dev, st.ino), (st.version(), "metadata".into()));
        let o = opts();
        let mut p = Pass::new(&o, &roots, &mut cache, &mut q);
        p.failed = failed;
        p.run(&ix, None);
        let failed = std::mem::take(&mut p.failed);
        let r = std::mem::take(&mut p.report);
        drop(p);
        assert_eq!(r.skipped.get("metadata"), Some(&1), "{r:?}");
        assert_eq!(lstat(&c).unwrap().ino, st.ino, "c was not touched");
        // Changed (a new version): tried again.
        fs::write(&c, &big).unwrap();
        old_mtime(&c);
        let ix = Index::scan_roots(&roots, o.min_size);
        let mut p = Pass::new(&o, &roots, &mut cache, &mut q);
        p.failed = failed;
        p.run(&ix, None);
        let r = std::mem::take(&mut p.report);
        drop(p);
        assert_eq!(r.skipped.get("metadata"), None, "{r:?}");
        assert_ne!(lstat(&c).unwrap().ino, st.ino);
        drop(q);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn index_removes_a_subtree_by_range() {
        let mut ix = Index::default();
        let f = |size: u64| FileInfo { size, id: (1, 1) };
        for i in 0..20_000 {
            ix.insert(PathBuf::from(format!("/r/w/big/d{}/f{i}", i % 100)), f(5000 + (i % 7) as u64));
        }
        ix.insert(PathBuf::from("/r/w/big.txt"), f(5000));
        ix.insert(PathBuf::from("/r/w/bi/x"), f(5000));
        ix.insert(PathBuf::from("/r/w/big-other/x"), f(5000));
        let t = Instant::now();
        assert_eq!(ix.remove_under(Path::new("/r/w/big")), 20_000);
        assert!(t.elapsed() < Duration::from_secs(1));
        let left: Vec<&Path> = ix.files.keys().map(|p| &**p).collect();
        assert_eq!(left, [Path::new("/r/w/bi/x"), Path::new("/r/w/big-other/x"), Path::new("/r/w/big.txt")]);
        assert_eq!(ix.by_size, HashMap::from([(5000, 3)]));
    }

    /// The daemon runs for weeks: what the index and the hash cache hold must follow the files that
    /// exist now, not the number of changes there ever were.
    #[test]
    fn index_and_cache_hold_only_what_exists() {
        let home = tmpdir("bounded");
        let (mut ix, mut c) = (Index::default(), HashCache::load(&home));
        let st = |ino: u64, size: u64, t: i64| Stat { dev: 1, ino, size, nlink: 1, mode: 0, uid: 0, gid: 0, flags: 0, atime: (0, 0), mtime: (t, 0), ctime: (t, 5), btime: (0, 0) };
        let h = |n: i64| blake3::hash(&n.to_le_bytes()).to_hex().to_string();
        for round in 0..50i64 {
            for i in 0..1000u64 {
                // A new size, a new version and (every other file) a new inode each round.
                let ino = if i % 2 == 0 { i } else { i + 1000 * (round as u64 + 1) };
                let s = st(ino, 5000 + i + 1000 * round as u64, round);
                ix.insert(PathBuf::from(format!("/r/w/f{i}")), FileInfo { size: s.size, id: (1, ino) });
                c.put(&s, &h(round));
            }
            c.forget(ix.take_gone());
            assert_eq!((ix.files.len(), ix.by_size.len(), c.map.len()), (1000, 1000, 1000), "round {round}");
        }
        assert_eq!(c.get(&st(0, 5000 + 49_000, 49)), Some(h(49)));
        assert_eq!(c.get(&st(0, 5000 + 48_000, 48)), None, "an old version");
        // Saved and loaded again: the same entries.
        c.save(false).unwrap();
        let mut c2 = HashCache::load(&home);
        assert_eq!(c2.map.len(), 1000);
        assert_eq!(c2.get(&st(0, 5000 + 49_000, 49)), Some(h(49)));
        // A full pass keeps what it used, also right after other passes used more.
        c.start_full();
        assert!(c.get(&st(2, 5000 + 49_002, 49)).is_some());
        c.save(true).unwrap();
        assert_eq!(c.map.len(), 1);
        ix.remove_under(Path::new("/r/w"));
        c.forget(ix.take_gone());
        assert_eq!((ix.files.len(), ix.by_size.len(), c.map.len()), (0, 0, 0));
        assert!(c.map.capacity() <= 4096, "{}", c.map.capacity());
    }

    #[test]
    fn reads_the_cache_file_of_earlier_versions() {
        let home = tmpdir("cachefile");
        let (a, b) = ("ab".repeat(32), "cd".repeat(32));
        let doc = format!(r#"{{"version":1,"hashes":{{"1:7:10:3.4:5.6":"{a}","1:7:10:3.4:9.6":"{b}","1:7:10:3.4:8.6":"{a}","junk":"x"}}}}"#);
        fs::write(home.join("dedup-index.json"), doc).unwrap();
        let mut c = HashCache::load(&home);
        assert_eq!(c.map.len(), 1); // the latest version of the file
        let st = Stat { dev: 1, ino: 7, size: 10, nlink: 1, mode: 0, uid: 0, gid: 0, flags: 0, atime: (0, 0), mtime: (3, 4), ctime: (9, 6), btime: (0, 0) };
        assert_eq!(c.get(&st), Some(b));
    }

    #[test]
    fn dedups_identical_files_and_keeps_metadata() {
        let Some((home, mnt, _)) = setup("basic") else { return };
        let big = data(300_000, 1);
        let (a, b) = (mnt.join("a/t/out.bin"), mnt.join("b/t/out.bin"));
        fs::write(&a, &big).unwrap();
        fs::write(&b, &big).unwrap();
        fs::write(mnt.join("a/.git/x"), &big).unwrap(); // never touched
        fs::write(mnt.join("b/t/small"), b"tiny").unwrap();
        fs::set_permissions(&b, std::os::unix::fs::PermissionsExt::from_mode(0o751)).unwrap();
        sys::setxattr(&b, "user.aivs.test", b"v").unwrap();
        old_mtime(&a);
        old_mtime(&b);
        let before = lstat(&b).unwrap();
        let fa = || extents(&File::open(&a).unwrap(), big.len() as u64);
        let fb = || extents(&File::open(&b).unwrap(), big.len() as u64);
        assert_ne!(fa(), fb());

        // dry run: nothing changes
        let r = run(&home, &mnt, None, &Opts { dry_run: true, ..opts() }).unwrap();
        assert_eq!((r.duplicates, r.replaced, r.groups.len()), (1, 0, 1));
        assert_eq!(lstat(&b).unwrap().ino, before.ino);
        // Hashing read the file (atime may move); the real run must keep what it found.
        let before = lstat(&b).unwrap();

        let r = run(&home, &mnt, None, &opts()).unwrap();
        assert_eq!((r.duplicates, r.replaced, r.bytes_reclaimed), (1, 1, big.len() as u64), "{r:?}");
        assert_eq!(fa(), fb());
        assert_eq!(fs::read(&b).unwrap(), big);
        let after = lstat(&b).unwrap();
        assert_ne!(after.ino, before.ino);
        assert_eq!((after.mode, after.mtime, after.atime, after.size), (before.mode, before.mtime, before.atime, before.size));
        let x = fs::OpenOptions::new().read(true).open(&b).unwrap();
        assert_eq!(get_xattr(&x, &CString::new("user.aivs.test").unwrap()).unwrap(), b"v");
        // Nothing new next to the file; the old one waits in quarantine.
        assert_eq!(fs::read_dir(mnt.join("b/t")).unwrap().count(), 2);
        assert_eq!(r.quarantine.files, 1, "{r:?}");
        let qf = only_entry(&home);
        assert_eq!(fs::read(&qf).unwrap(), big);
        assert_eq!(lstat(&qf).unwrap().ino, before.ino);

        // re-run: no-op, nothing hashed
        let r = run(&home, &mnt, None, &opts()).unwrap();
        assert_eq!((r.duplicates, r.replaced, r.hashed_files), (0, 0, 0), "{r:?}");
        assert_eq!(r.already_shared, 1);

        // Grace over, nobody holds it, unchanged: deleted.
        let r = run(&home, &mnt, None, &Opts { grace: Duration::ZERO, ..opts() }).unwrap();
        assert_eq!((r.sweep.deleted, r.quarantine.files), (1, 0), "{r:?}");
        assert!(!qf.exists());

        // CoW: writing one leaves the other alone
        let mut f = fs::OpenOptions::new().write(true).open(&a).unwrap();
        f.write_all(b"changed").unwrap();
        drop(f);
        assert_eq!(fs::read(&b).unwrap(), big);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn quiet_period_and_open_files_are_skipped() {
        let Some((home, mnt, _)) = setup("quiet") else { return };
        let big = data(100_000, 2);
        let (a, b) = (mnt.join("a/t/f"), mnt.join("b/t/f"));
        fs::write(&a, &big).unwrap();
        fs::write(&b, &big).unwrap();
        let r = run(&home, &mnt, None, &Opts { quiet: Duration::from_secs(30), ..opts() }).unwrap();
        assert_eq!(r.replaced, 0);
        assert_eq!(r.skipped.get("quiet_period"), Some(&2));

        // A process holding `b` (and `a`) open: neither may be replaced.
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 3<\"$1\" 4<\"$2\"; sleep 30")
            .arg("sh")
            .arg(&a)
            .arg(&b)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let r = run(&home, &mnt, None, &opts()).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(r.replaced, 0, "{r:?}");
        assert_eq!(r.skipped.get("open"), Some(&1), "{r:?}");
        fs::remove_dir_all(&home).unwrap();
    }

    /// The quarantined file of the only entry.
    fn only_entry(home: &Path) -> PathBuf {
        let q = Quarantine::open(home).unwrap();
        assert_eq!(q.entries.len(), 1, "{:?}", q.entries);
        q.path(q.entries.keys().next().unwrap())
    }

    /// Replace `b` by a clone of `a` through the batch path (no pass, so no open-file pre-check:
    /// anything holding `b` now did so "in the window").
    fn replace1(home: &Path, mnt: &Path, a: &Path, b: &Path, st: &Stat) -> (Result<(), Skip>, Report) {
        let roots = roots(home, mnt, None);
        let root = roots.iter().position(|r| b.starts_with(&r.path)).unwrap();
        let hash = hash_file(a, st.size).unwrap();
        let mut q = Quarantine::open(home).unwrap();
        let job = Job { src: a.to_path_buf(), dst: b.to_path_buf(), st: *st, hash, root };
        let mut rep = Report::default();
        let r = replace_batch(&mut q, &roots, &[&job], &mut rep).pop().unwrap();
        (r, rep)
    }

    fn sweep_now(home: &Path, mnt: &Path, grace: Duration) -> crate::quarantine::SweepReport {
        let roots = roots(home, mnt, None);
        let mut q = Quarantine::open(home).unwrap();
        sweep(&mut q, home, mnt, &roots, grace)
    }

    fn two(tag: &str, n: usize) -> Option<(PathBuf, PathBuf, PathBuf, PathBuf, Vec<u8>)> {
        let (home, mnt, _) = setup(tag)?;
        let big = data(n, 7);
        let (a, b) = (mnt.join("a/t/f"), mnt.join("b/t/f"));
        fs::write(&a, &big).unwrap();
        fs::write(&b, &big).unwrap();
        Some((home, mnt, a, b, big))
    }

    fn sh(script: &str, args: &[&Path]) -> std::process::Child {
        let mut c = std::process::Command::new("/bin/sh");
        c.arg("-c").arg(script).arg("sh");
        for a in args {
            c.arg(a);
        }
        let ch = c.spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        ch
    }

    #[test]
    fn replace_refuses_a_changed_file() {
        let Some((home, mnt, a, b, _)) = two("changed", 50_000) else { return };
        let st = lstat(&b).unwrap();
        // Changed after it was "hashed": same size, new content.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&b, data(50_000, 4)).unwrap();
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Err(Skip("changed")));
        assert_eq!(fs::read(&b).unwrap(), data(50_000, 4));
        // Stale record with matching version but different bytes: byte comparison refuses.
        let st = lstat(&b).unwrap();
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Err(Skip("content_differs")));
        assert_eq!(fs::read_dir(mnt.join("b/t")).unwrap().count(), 1);
        // No clone left in quarantine.
        let q = Quarantine::open(&home).unwrap();
        assert!(q.entries.is_empty());
        assert_eq!(fs::read_dir(home.join(crate::quarantine::DIR)).unwrap().count(), 1);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn writer_before_the_batch_is_left_alone() {
        // A process that opened `dst` for writing after the pass looked, before the batch: the
        // batch's own holder check leaves it alone. (A writer that opens it after that check, in
        // the window right before the swap, is swapped back: tests/reflink-dedup-safety.sh
        // drives that window with AIVS_DEDUP_TEST_HOOK.)
        for (tag, how) in [("w-rdwr", "exec 3<>\"$1\""), ("w-append", "exec 3>>\"$1\""), ("w-wronly", "exec 3<>\"$1\" 4>>\"$1\"")] {
            let Some((home, mnt, a, b, big)) = two(tag, 40_000) else { return };
            let st = lstat(&b).unwrap();
            let mut ch = sh(&format!("{how}; sleep 1; printf WRITTEN >&3; exec sleep 30"), &[&b]);
            let (r, rep) = replace1(&home, &mnt, &a, &b, &st);
            assert_eq!(r, Err(Skip("open")), "{tag}");
            assert_eq!(rep.swapped_back, 0);
            assert_eq!(lstat(&b).unwrap().ino, st.ino, "{tag}: the original inode stays at the path");
            std::thread::sleep(Duration::from_millis(1500));
            let got = fs::read(&b).unwrap();
            if tag == "w-append" {
                assert_eq!(&got[big.len()..], b"WRITTEN", "{tag}: the write reached the path");
            } else {
                assert_eq!(&got[..7], b"WRITTEN", "{tag}: the write reached the path");
                assert_eq!(&got[7..], &big[7..]);
            }
            ch.kill().unwrap();
            ch.wait().unwrap();
            // Nothing was quarantined.
            assert!(Quarantine::open(&home).unwrap().entries.is_empty());
            fs::remove_dir_all(&home).unwrap();
        }
    }

    #[test]
    fn shared_writable_mapping_is_a_writer_private_and_readonly_are_not() {
        let Some((home, mnt, a, b, _)) = two("mmap", 40_000) else { return };
        let st = lstat(&b).unwrap();
        // Raw mmap (ctypes), fd closed afterwards: only the mapping holds the file. (Python's
        // mmap module keeps a dup of the fd, which alone would count as a writer for "r+b".)
        let py = |flags: u32, rw: bool, prot: u32| {
            format!(
                "import ctypes,os,sys,time\nl=ctypes.CDLL(None)\nl.mmap.restype=ctypes.c_void_p\nl.mmap.argtypes=[ctypes.c_void_p,ctypes.c_size_t,ctypes.c_int,ctypes.c_int,ctypes.c_int,ctypes.c_long]\nfd=os.open(sys.argv[1],{})\na=l.mmap(None,40000,{prot},{flags},fd,0)\nassert a not in (None,ctypes.c_void_p(-1).value)\nos.close(fd)\ntime.sleep(30)",
                if rw { "os.O_RDWR" } else { "os.O_RDONLY" }
            )
        };
        let spawn = |code: String| {
            let c = std::process::Command::new("python3").arg("-c").arg(code).arg(&b).spawn().unwrap();
            std::thread::sleep(Duration::from_millis(800));
            c
        };
        // MAP_SHARED = 1, MAP_PRIVATE = 2, PROT_READ = 1, PROT_WRITE = 2
        // (Seen by the batch's own check before the swap: left alone. Mapped right before the
        // swap instead: tests/reflink-dedup-safety.sh section 4, swapped back.)
        let mut ch = spawn(py(1, true, 3));
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Err(Skip("open")));
        assert_eq!(lstat(&b).unwrap().ino, st.ino);
        ch.kill().unwrap();
        ch.wait().unwrap();
        sweep_now(&home, &mnt, Duration::ZERO);
        // Read-only shared and private (copy-on-write) mappings can't write the file.
        for (fl, rw, prot) in [(1, false, 1), (2, true, 3), (2, false, 3)] {
            let st = lstat(&b).unwrap();
            let mut ch = spawn(py(fl, rw, prot));
            assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Ok(()), "{fl} {rw} {prot}");
            // Held (mapped) at the end of the grace period: kept.
            let s = sweep_now(&home, &mnt, Duration::ZERO);
            assert_eq!((s.deleted, s.extended), (0, 1), "{fl}: {s:?}");
            ch.kill().unwrap();
            ch.wait().unwrap();
            let s = sweep_now(&home, &mnt, Duration::ZERO);
            assert_eq!(s.deleted, 1, "{fl}: {s:?}");
        }
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn reader_keeps_reading_the_same_bytes() {
        let Some((home, mnt, a, b, big)) = two("reader", 40_000) else { return };
        let st = lstat(&b).unwrap();
        let out = home.join("read.out");
        let mut ch = sh("exec 3<\"$1\"; sleep 1; cat <&3 > \"$2\"; exec sleep 30", &[&b, &out]);
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Ok(()));
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(fs::read(&out).unwrap(), big);
        assert_eq!(fs::read(&b).unwrap(), big);
        let s = sweep_now(&home, &mnt, Duration::ZERO);
        assert_eq!(s.extended, 1, "{s:?} {:?}", Quarantine::open(&home).unwrap().entries);
        ch.kill().unwrap();
        ch.wait().unwrap();
        assert_eq!(sweep_now(&home, &mnt, Duration::ZERO).deleted, 1);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn undetected_write_is_restored_from_quarantine() {
        // Safeguard 2: a writer the holder check didn't see (simulated by writing to the
        // quarantined file itself), a same-size write with the mtime restored.
        let Some((home, mnt, a, b, big)) = two("undetected", 40_000) else { return };
        let st = lstat(&b).unwrap();
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Ok(()));
        let qf = only_entry(&home);
        let mut changed = big.clone();
        changed[100] ^= 0xff;
        {
            let mut f = fs::OpenOptions::new().write(true).open(&qf).unwrap();
            f.write_all(&changed).unwrap();
        }
        let c = cstr(&qf);
        let t = [ts(st.atime), ts(st.mtime)];
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), t.as_ptr(), 0) };
        assert_eq!(lstat(&qf).unwrap().mtime, st.mtime);
        // Not due yet, but a change is acted on at once.
        let s = sweep_now(&home, &mnt, Duration::from_secs(600));
        assert_eq!(s.restored, 1, "{s:?}");
        assert_eq!(fs::read(&b).unwrap(), changed);
        assert_eq!(lstat(&b).unwrap().ino, st.ino);
        // The clone now waits in quarantine, and goes after the grace period.
        assert_eq!(sweep_now(&home, &mnt, Duration::ZERO).deleted, 1);
        assert_eq!(fs::read(&b).unwrap(), changed);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn both_changed_is_a_conflict_and_recover_works_both_ways() {
        let Some((home, mnt, a, b, _)) = two("conflict", 40_000) else { return };
        let st = lstat(&b).unwrap();
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Ok(()));
        let qf = only_entry(&home);
        fs::write(&qf, b"quarantined version").unwrap();
        fs::write(&b, b"path version").unwrap();
        let s = sweep_now(&home, &mnt, Duration::ZERO);
        assert_eq!((s.new_conflicts, s.deleted, s.restored), (1, 0, 0), "{s:?}");
        assert_eq!(fs::read(&b).unwrap(), b"path version");
        assert_eq!(fs::read(&qf).unwrap(), b"quarantined version");
        // Stays a conflict, whatever the grace period.
        assert_eq!(sweep_now(&home, &mnt, Duration::ZERO).deleted, 0);
        assert_eq!(crate::quarantine::read_summary(&home).unwrap().conflicts, 1);
        let roots = roots(&home, &mnt, None);
        let ctx = crate::quarantine::Ctx { home: &home, mnt: &mnt, roots: &roots };
        let mut q = Quarantine::open(&home).unwrap();
        let id = q.entries.keys().next().unwrap().clone();
        q.restore_cmd(&id, &ctx).unwrap();
        assert_eq!(fs::read(&b).unwrap(), b"quarantined version");
        assert_eq!(fs::read(&qf).unwrap(), b"path version");
        q.restore_cmd(&id, &ctx).unwrap();
        assert_eq!(fs::read(&b).unwrap(), b"path version");
        q.discard(&id).unwrap();
        assert!(!qf.exists());
        assert!(Quarantine::open(&home).unwrap().entries.is_empty());
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn metadata_changes_before_the_swap_are_refused() {
        for tag in ["link", "chmod", "xattr"] {
            let Some((home, mnt, a, b, _)) = two(&format!("meta-{tag}"), 40_000) else { return };
            let st = lstat(&b).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            match tag {
                "link" => fs::hard_link(&b, mnt.join("b/t/f2")).unwrap(),
                "chmod" => fs::set_permissions(&b, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap(),
                _ => sys::setxattr(&b, "user.x", b"1").unwrap(),
            }
            assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Err(Skip("changed")), "{tag}");
            assert_eq!(lstat(&b).unwrap().ino, st.ino);
            assert!(Quarantine::open(&home).unwrap().entries.is_empty());
            fs::remove_dir_all(&home).unwrap();
        }
    }

    #[test]
    fn metadata_changes_in_quarantine_restore_the_latest() {
        // chmod / xattr / hard link through the old inode after the swap: the user's latest
        // metadata wins (swapped back).
        for tag in ["chmod", "xattr", "link", "flags"] {
            let Some((home, mnt, a, b, big)) = two(&format!("qmeta-{tag}"), 40_000) else { return };
            let st = lstat(&b).unwrap();
            assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Ok(()));
            let qf = only_entry(&home);
            let link = home.join("hl");
            match tag {
                "chmod" => fs::set_permissions(&qf, std::os::unix::fs::PermissionsExt::from_mode(0o640)).unwrap(),
                "xattr" => sys::setxattr(&qf, "user.x", b"1").unwrap(),
                "link" => fs::hard_link(&qf, &link).unwrap(),
                _ => {
                    let c = cstr(&qf);
                    assert_eq!(unsafe { libc::chflags(c.as_ptr(), libc::UF_NODUMP) }, 0);
                }
            }
            let want = lstat(&qf).unwrap();
            let s = sweep_now(&home, &mnt, Duration::from_secs(600));
            assert_eq!(s.restored, 1, "{tag}: {s:?}");
            let got = lstat(&b).unwrap();
            assert_eq!((got.ino, got.mode, got.flags, got.nlink), (want.ino, want.mode, want.flags, want.nlink), "{tag}");
            assert_eq!(fs::read(&b).unwrap(), big);
            fs::remove_dir_all(&home).unwrap();
        }
    }

    #[test]
    fn removed_workspace_entries_are_discarded() {
        let Some((home, mnt, a, b, _)) = two("rmws", 40_000) else { return };
        let st = lstat(&b).unwrap();
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Ok(()));
        let qf = only_entry(&home);
        crate::ops::reflink_rm_ws(&home, &mnt, "b").unwrap();
        assert!(!qf.exists());
        assert!(Quarantine::open(&home).unwrap().entries.is_empty());
        // Removed without discarding (lock busy): the sweep deletes an unchanged one after grace.
        fs::create_dir_all(mnt.join("b/t")).unwrap();
        fs::write(&b, fs::read(&a).unwrap()).unwrap();
        let st = lstat(&b).unwrap();
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Ok(()));
        fs::remove_dir_all(mnt.join("b")).unwrap();
        assert_eq!(sweep_now(&home, &mnt, Duration::ZERO).deleted, 1);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn swapped_object_is_put_back() {
        // The path is replaced (an editor's atomic save) between the prepare step and the swap:
        // the final check refuses; nothing at the path changes.
        let Some((home, mnt, a, b, _)) = two("editor", 40_000) else { return };
        let st = lstat(&b).unwrap();
        let tmp = mnt.join("b/t/.f.swp");
        fs::write(&tmp, b"saved by the editor").unwrap();
        fs::rename(&tmp, &b).unwrap();
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Err(Skip("changed")));
        assert_eq!(fs::read(&b).unwrap(), b"saved by the editor");
        assert!(Quarantine::open(&home).unwrap().entries.is_empty());
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn crash_recovery_of_the_journal() {
        let Some((home, mnt, a, b, big)) = two("journal", 40_000) else { return };
        let st = lstat(&b).unwrap();
        assert_eq!(replace1(&home, &mnt, &a, &b, &st).0, Ok(()));
        let dir = home.join(crate::quarantine::DIR);
        let q = Quarantine::open(&home).unwrap();
        let id = q.entries.keys().next().unwrap().clone();
        let epoch = id.rsplit_once('-').unwrap().0.to_string();
        drop(q);
        // A clone whose record never became durable (current epoch, no record): removed.
        fs::write(dir.join(format!("{epoch}-999")), &big).unwrap();
        // A torn last line: ignored.
        fs::OpenOptions::new().append(true).open(dir.join("journal.jsonl")).unwrap().write_all(b"{\"id\":\"x").unwrap();
        // A file of another epoch (journal lost): kept as an orphan.
        fs::write(dir.join("deadbeef-1"), b"unknown").unwrap();
        let q = Quarantine::open(&home).unwrap();
        assert!(!dir.join(format!("{epoch}-999")).exists());
        assert_eq!(q.entries.len(), 1);
        assert_eq!(q.orphans, vec!["deadbeef-1".to_string()]);
        drop(q);
        assert_eq!(sweep_now(&home, &mnt, Duration::ZERO).deleted, 1);
        assert!(dir.join("deadbeef-1").exists(), "orphans are never deleted automatically");
        // The journal lost: everything left is an orphan.
        fs::remove_file(dir.join("journal.jsonl")).unwrap();
        let mut q = Quarantine::open(&home).unwrap();
        assert_eq!(q.orphans, vec!["deadbeef-1".to_string()]);
        q.discard("deadbeef-1").unwrap();
        drop(q);
        // A user file named like the temporary clones of earlier versions is an ordinary file.
        let user = mnt.join("a/t/.aivs-dedup.123.4");
        fs::write(&user, &big).unwrap();
        old_mtime(&user);
        run(&home, &mnt, None, &Opts { grace: Duration::ZERO, ..opts() }).unwrap();
        run(&home, &mnt, None, &Opts { grace: Duration::ZERO, ..opts() }).unwrap();
        assert_eq!(fs::read(&user).unwrap(), big);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn classify_excludes_metadata() {
        let roots = vec![Root { kind: Kind::Workspace, name: "a".into(), path: "/w/a".into() }];
        assert!(classify(&roots, Path::new("/w/a/src/x")).is_some());
        assert!(classify(&roots, Path::new("/w/a/.git/objects/x")).is_none());
        assert!(classify(&roots, Path::new("/w/a/sub/.jj/x")).is_none());
        assert!(classify(&roots, Path::new("/w/a/.aivs-dedup.1.2")).is_some());
        assert!(classify(&roots, Path::new("/w/a/x/.aivs-dedup-quarantine/1-2")).is_none());
        assert!(classify(&roots, Path::new("/w/b/x")).is_none());
    }
}
