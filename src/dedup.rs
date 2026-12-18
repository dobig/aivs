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
//! Safety of one replacement (`replace`): the duplicate `dst` must have been quiet (mtime and
//! ctime older than `quiet`), have one link, no immutable/append/compressed flags, not be open in
//! any process we can inspect, and not be in a workspace where a process has its working directory
//! (unless `include_busy`). Then:
//! clone the source to a temporary file next to `dst` → check `dst` is still the inode/size/mtime/
//! ctime that was hashed → compare the clone and `dst` byte for byte → copy `dst`'s xattrs, ACL,
//! owner, mode, atime/mtime, creation time and flags onto the clone and check them →
//! re-check `dst` → `renamex_np(RENAME_SWAP)` the clone and `dst` → check the swapped-out old
//! file still has the hashed size and mtime (else swap back) → unlink it.
//! What remains: a process that opens `dst` for writing after the open-file check and before the
//! swap writes into the old inode, which is then unlinked (the write is lost from the path). The
//! window is the few milliseconds of one replacement; files written that recently are excluded
//! by the quiet period, so this needs a writer that keeps a file unmodified for `quiet` and then
//! writes to it through a file descriptor opened in that window.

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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Temporary clones are named `<TMP_PREFIX><pid>.<n>` next to the file they replace.
pub const TMP_PREFIX: &str = ".aivs-dedup.";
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
    pub dry_run: bool,
    /// Also replace files in workspaces where some process has its working directory.
    pub include_busy: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { min_size: DEFAULT_MIN_SIZE, quiet: DEFAULT_QUIET, dry_run: false, include_busy: false }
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
/// or for our temporary files.
pub fn classify<'a>(roots: &[Root], p: &'a Path) -> Option<(usize, &'a Path)> {
    let (i, rel) = classify_any(roots, p)?;
    for c in rel.components() {
        let c = c.as_os_str().as_bytes();
        if c == b".jj" || c == b".git" || c.starts_with(TMP_PREFIX.as_bytes()) {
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
    fn version(&self) -> (u64, u64, u64, (i64, i64), (i64, i64)) {
        (self.dev, self.ino, self.size, self.mtime, self.ctime)
    }

    fn cache_key(&self) -> String {
        format!("{}:{}:{}:{}.{}:{}.{}", self.dev, self.ino, self.size, self.mtime.0, self.mtime.1, self.ctime.0, self.ctime.1)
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

#[derive(Default, Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    /// `dev:ino:size:mtime:ctime` → BLAKE3 hex
    hashes: HashMap<String, String>,
}

/// Persisted (dev, inode, size, mtime, ctime) → BLAKE3. Any write changes mtime or ctime, and a
/// replaced file has a new inode, so a stale entry is never hit.
pub struct HashCache {
    path: PathBuf,
    map: HashMap<String, String>,
    seen: HashSet<String>,
    dirty: bool,
}

impl HashCache {
    pub fn load(home: &Path) -> HashCache {
        let path = home.join("dedup-index.json");
        let map = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<CacheFile>(&b).ok())
            .filter(|c| c.version == 1)
            .map(|c| c.hashes)
            .unwrap_or_default();
        HashCache { path, map, seen: HashSet::new(), dirty: false }
    }

    fn get(&mut self, st: &Stat) -> Option<String> {
        let k = st.cache_key();
        let h = self.map.get(&k).cloned();
        if h.is_some() {
            self.seen.insert(k);
        }
        h
    }

    fn put(&mut self, st: &Stat, h: String) {
        let k = st.cache_key();
        self.seen.insert(k.clone());
        self.map.insert(k, h);
        self.dirty = true;
    }

    /// Write the cache; with `prune`, keep only entries used since the last save.
    pub fn save(&mut self, prune: bool) -> Result<()> {
        if prune {
            let before = self.map.len();
            let seen = std::mem::take(&mut self.seen);
            self.map.retain(|k, _| seen.contains(k));
            self.dirty |= self.map.len() != before;
        }
        if !self.dirty {
            return Ok(());
        }
        let tmp = self.path.with_extension(format!("json.tmp{}", std::process::id()));
        let doc = CacheFile { version: 1, hashes: std::mem::take(&mut self.map) };
        let r = fs::write(&tmp, serde_json::to_vec(&doc)?).and_then(|_| fs::rename(&tmp, &self.path));
        self.map = doc.hashes;
        r.with_context(|| format!("write {}", self.path.display()))?;
        self.dirty = false;
        Ok(())
    }
}

fn hash_file(p: &Path, size: u64) -> io::Result<String> {
    let mut h = blake3::Hasher::new();
    if size >= 4 << 20 {
        h.update_mmap_rayon(p)?;
    } else {
        h.update_mmap(p)?;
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

/// Candidate files (regular, >= min_size, outside .jj/.git) by size.
#[derive(Default)]
pub struct Index {
    pub files: HashMap<PathBuf, u64>,
    pub by_size: HashMap<u64, HashSet<PathBuf>>,
    pub files_scanned: u64,
    pub bytes_scanned: u64,
    /// Temporary clones left by an interrupted run (see `remove_stale_tmp`).
    pub stale_tmp: Vec<PathBuf>,
}

/// Remove temporary clones (`.aivs-dedup.<pid>.<n>`) whose process is gone (killed mid-replace).
/// They are clones, never the only copy of anything.
pub fn remove_stale_tmp(paths: &[PathBuf]) {
    for p in paths {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let pid: Option<i32> = name.strip_prefix(TMP_PREFIX).and_then(|r| r.split('.').next()).and_then(|n| n.parse().ok());
        // SAFETY: kill with signal 0 only checks for existence.
        let gone = pid.is_some_and(|pid| pid as u32 != std::process::id() && unsafe { libc::kill(pid, 0) } != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH));
        if gone {
            let _ = fs::remove_file(p);
        }
    }
}

impl Index {
    pub fn insert(&mut self, p: PathBuf, size: u64) {
        if let Some(old) = self.files.insert(p.clone(), size) {
            if old == size {
                return;
            }
            if let Some(s) = self.by_size.get_mut(&old) {
                s.remove(&p);
            }
        }
        self.by_size.entry(size).or_default().insert(p);
    }

    pub fn remove(&mut self, p: &Path) {
        if let Some(old) = self.files.remove(p) {
            if let Some(s) = self.by_size.get_mut(&old) {
                s.remove(p);
                if s.is_empty() {
                    self.by_size.remove(&old);
                }
            }
        }
    }

    /// Remove every entry under `dir`.
    pub fn remove_under(&mut self, dir: &Path) {
        let gone: Vec<PathBuf> = self.files.keys().filter(|p| p.starts_with(dir)).cloned().collect();
        for p in gone {
            self.remove(&p);
        }
    }

    /// Walk `dir` (a root or a directory inside one) and add its candidates. Stays on the
    /// device of `dir`, never enters `.jj`/`.git`, ignores symlinks and special files.
    pub fn scan(&mut self, dir: &Path, min_size: u64) {
        self.scan_skip(dir, min_size, &[]);
    }

    /// `scan`, not entering the directories `skip` (other roots inside this one).
    pub fn scan_skip(&mut self, dir: &Path, min_size: u64, skip: &[PathBuf]) {
        let Ok(md) = fs::symlink_metadata(dir) else { return };
        if !md.is_dir() {
            return;
        }
        let dev = md.dev();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let name = e.file_name();
                let nb = name.as_bytes();
                if nb == b".jj" || nb == b".git" {
                    continue;
                }
                if nb.starts_with(TMP_PREFIX.as_bytes()) {
                    self.stale_tmp.push(e.path());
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
                    self.bytes_scanned += m.len();
                    if m.len() >= min_size.max(1) {
                        self.insert(p, m.len());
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

/// The state of one dedup pass: processes inspected once, busy roots, the hash cache.
pub struct Pass<'a> {
    pub opts: &'a Opts,
    pub roots: &'a [Root],
    pub cache: &'a mut HashCache,
    pub report: Report,
    busy: HashSet<usize>,
    open: HashSet<(u32, u64)>,
    now: SystemTime,
    t0: Instant,
}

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
    pub fn new(opts: &'a Opts, roots: &'a [Root], cache: &'a mut HashCache) -> Pass<'a> {
        let procs = sys::proc_files();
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
        Pass { opts, roots, cache, report, busy, open: procs.open, now: SystemTime::now(), t0: Instant::now() }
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
        let mut groups: Vec<(u64, Vec<PathBuf>)> = ix
            .by_size
            .iter()
            .filter(|(s, ps)| ps.len() >= 2 && sizes.is_none_or(|w| w.contains(s)))
            .map(|(s, ps)| {
                let mut v: Vec<PathBuf> = ps.iter().cloned().collect();
                v.sort();
                (*s, v)
            })
            .collect();
        // Biggest first: they matter most if the pass is interrupted.
        groups.sort_by(|a, b| b.0.cmp(&a.0));
        for (size, paths) in groups {
            if STOP.load(Ordering::Relaxed) {
                break;
            }
            self.group(size, &paths);
        }
        self.report.ms = self.t0.elapsed().as_millis() as u64;
    }

    fn group(&mut self, size: u64, paths: &[PathBuf]) {
        // Fresh stat, eligibility, physical extents.
        let mut ms: Vec<Member> = vec![];
        for p in paths {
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
            let no_dst = if st.nlink > 1 {
                Some("hard_linked")
            } else if self.open.contains(&(st.dev as u32, st.ino)) {
                Some("open")
            } else if self.busy.contains(&root) {
                Some("busy_workspace")
            } else {
                None
            };
            ms.push(Member { path: p.clone(), root, st, fp: extents(&f, size), no_dst });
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
                    self.cache.put(&m.st, h.clone());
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
        let src = &src_cluster[si];
        let mut g = GroupReport { size, hash, source: src.path.clone(), shared: src_cluster.len() - 1, replace: vec![] };
        self.report.already_shared += (src_cluster.len() - 1) as u64;
        for c in it {
            self.report.already_shared += (c.len() - 1) as u64;
            let mut all = true;
            for m in &c {
                self.report.duplicates += 1;
                if STOP.load(Ordering::Relaxed) {
                    all = false;
                    continue;
                }
                if let Some(why) = m.no_dst {
                    self.report.skip(&m.path, why);
                    all = false;
                    continue;
                }
                if self.opts.dry_run {
                    g.replace.push(m.path.clone());
                    continue;
                }
                match replace(&src.path, &m.path, &m.st) {
                    Ok(()) => {
                        self.report.replaced += 1;
                        g.replace.push(m.path.clone());
                        // The new inode has the same content: no re-hash next time.
                        if let Ok(st) = lstat(&m.path) {
                            self.cache.put(&st, g.hash.clone());
                        }
                    }
                    Err(Skip(why)) => {
                        self.report.skip(&m.path, why);
                        all = false;
                    }
                }
            }
            if all {
                self.report.bytes_reclaimed += size;
            }
        }
        if !g.replace.is_empty() {
            self.report.groups.push(g);
        }
    }
}

// ---------------------------------------------------------------- replace

/// Why a replacement was not done (a stable snake_case reason).
#[derive(Debug, PartialEq, Eq)]
pub struct Skip(pub &'static str);

static TMP_N: AtomicU64 = AtomicU64::new(0);

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).expect("path without NUL")
}

fn ts(t: (i64, i64)) -> libc::timespec {
    libc::timespec { tv_sec: t.0, tv_nsec: t.1 }
}

/// Removes the temporary file unless disarmed.
struct TmpGuard(Option<PathBuf>);

impl Drop for TmpGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

fn same_bytes(a: &File, b: &File) -> io::Result<bool> {
    let (mut a, mut b) = (a, b);
    let mut ba = vec![0u8; 1 << 20];
    let mut bb = vec![0u8; 1 << 20];
    loop {
        let n = read_full(&mut a, &mut ba)?;
        let m = read_full(&mut b, &mut bb)?;
        if n != m || ba[..n] != bb[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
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

fn xattr_names(f: &File) -> io::Result<Vec<CString>> {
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
    let mut v: Vec<CString> = buf.split(|&b| b == 0).filter(|s| !s.is_empty()).map(|s| CString::new(s).unwrap()).collect();
    v.sort();
    Ok(v)
}

fn get_xattr(f: &File, name: &CString) -> io::Result<Vec<u8>> {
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

/// Replace `dst` (recorded as `st` when it was hashed) with a clone of `src`. See the module
/// docs for the sequence. On any failure `dst` is left as it was.
pub fn replace(src: &Path, dst: &Path, st: &Stat) -> Result<(), Skip> {
    let err = |_| Skip("error");
    let dir = dst.parent().ok_or(Skip("error"))?;
    let tmp = dir.join(format!("{TMP_PREFIX}{}.{}", std::process::id(), TMP_N.fetch_add(1, Ordering::Relaxed)));
    let s = open_nofollow(src).map_err(err)?;
    let dirf = File::open(dir).map_err(err)?;
    let tname = CString::new(tmp.file_name().unwrap().as_bytes()).unwrap();
    // SAFETY: valid fds and C string.
    ok(unsafe { libc::fclonefileat(s.as_raw_fd(), dirf.as_raw_fd(), tname.as_ptr(), CLONE_NOFOLLOW) }).map_err(|_| Skip("clone_failed"))?;
    let mut guard = TmpGuard(Some(tmp.clone()));
    let d = open_nofollow(dst).map_err(|_| Skip("changed"))?;
    if fstat(&d).map_err(err)?.version() != st.version() {
        return Err(Skip("changed"));
    }
    let t = File::open(&tmp).map_err(err)?;
    if !same_bytes(&t, &d).map_err(err)? {
        return Err(Skip("content_differs"));
    }
    copy_metadata(&d, &t, st).map_err(|_| Skip("metadata"))?;
    let tst = fstat(&t).map_err(err)?;
    let want = (st.size, st.mode, st.uid, st.gid, st.mtime, st.flags);
    if (tst.size, tst.mode, tst.uid, tst.gid, tst.mtime, tst.flags) != want
        || xattr_names(&t).map_err(err)? != xattr_names(&d).map_err(err)?
    {
        return Err(Skip("metadata"));
    }
    // Last look, then swap atomically.
    if lstat(dst).map_err(|_| Skip("changed"))?.version() != st.version() {
        return Err(Skip("changed"));
    }
    let (ct, cd) = (cstr(&tmp), cstr(dst));
    // SAFETY: valid C strings.
    ok(unsafe { libc::renamex_np(ct.as_ptr(), cd.as_ptr(), libc::RENAME_SWAP) }).map_err(err)?;
    // `tmp` is now the old file. Written in the meantime? Then put it back.
    let old = fstat(&d).map_err(err)?;
    if (old.size, old.mtime) != (st.size, st.mtime) {
        // SAFETY: valid C strings.
        let back = ok(unsafe { libc::renamex_np(ct.as_ptr(), cd.as_ptr(), libc::RENAME_SWAP) });
        if back.is_err() {
            // Can't swap back: keep the old file at tmp rather than delete data.
            guard.0 = None;
            return Err(Skip("changed_unrestored"));
        }
        return Err(Skip("changed"));
    }
    if lstat(&tmp).ok().map(|x| x.ino) != Some(st.ino) {
        guard.0 = None;
        return Err(Skip("error"));
    }
    // The guard unlinks the old file.
    drop(guard);
    Ok(())
}

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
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
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).with_context(|| format!("open {}", p.display()))?;
    // SAFETY: valid fd.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        eprintln!("Waiting for {} (a pass of the aivs maintenance daemon or of another dedup)...", p.display());
        ok(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) }).with_context(|| format!("lock {}", p.display()))?;
    }
    Ok(Lock(f))
}

/// One full pass over all bases and workspaces.
pub fn run(home: &Path, mnt: &Path, checkout: Option<&Path>, opts: &Opts) -> Result<Report> {
    let _l = lock(home)?;
    let roots = roots(home, mnt, checkout);
    let ix = Index::scan_roots(&roots, opts.min_size);
    if !opts.dry_run {
        remove_stale_tmp(&ix.stale_tmp);
    }
    let mut cache = HashCache::load(home);
    let mut pass = Pass::new(opts, &roots, &mut cache);
    pass.run(&ix, None);
    let report = std::mem::take(&mut pass.report);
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
        let d = std::env::temp_dir().join(format!("aivs-dedup-{tag}-{}", std::process::id()));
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
        Opts { min_size: 16 << 10, quiet: Duration::ZERO, dry_run: false, include_busy: true }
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
        assert!(fs::read_dir(mnt.join("b/t")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(TMP_PREFIX)));

        // re-run: no-op, nothing hashed
        let r = run(&home, &mnt, None, &opts()).unwrap();
        assert_eq!((r.duplicates, r.replaced, r.hashed_files), (0, 0, 0), "{r:?}");
        assert_eq!(r.already_shared, 1);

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

    #[test]
    fn replace_refuses_a_changed_file() {
        let Some((_home, mnt, _)) = setup("changed") else { return };
        let big = data(50_000, 3);
        let (a, b) = (mnt.join("a/t/f"), mnt.join("b/t/f"));
        fs::write(&a, &big).unwrap();
        fs::write(&b, &big).unwrap();
        let st = lstat(&b).unwrap();
        // Changed after it was "hashed": same size, new content.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&b, data(50_000, 4)).unwrap();
        assert_eq!(replace(&a, &b, &st), Err(Skip("changed")));
        assert_eq!(fs::read(&b).unwrap(), data(50_000, 4));
        // Stale record with matching version but different bytes: byte comparison refuses.
        let st = lstat(&b).unwrap();
        assert_eq!(replace(&a, &b, &st), Err(Skip("content_differs")));
        assert!(fs::read_dir(mnt.join("b/t")).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(TMP_PREFIX)));
        fs::remove_dir_all(&_home).unwrap();
    }

    #[test]
    fn classify_excludes_metadata() {
        let roots = vec![Root { kind: Kind::Workspace, name: "a".into(), path: "/w/a".into() }];
        assert!(classify(&roots, Path::new("/w/a/src/x")).is_some());
        assert!(classify(&roots, Path::new("/w/a/.git/objects/x")).is_none());
        assert!(classify(&roots, Path::new("/w/a/sub/.jj/x")).is_none());
        assert!(classify(&roots, Path::new("/w/a/.aivs-dedup.1.2")).is_none());
        assert!(classify(&roots, Path::new("/w/b/x")).is_none());
    }
}
