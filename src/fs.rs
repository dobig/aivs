//! FUSE overlay: one mount, every workspace is a top-level directory, plus one *stable path*.
//!
//!   <mnt>/<ws>/...   = base (shared Merkle tree) + per-workspace overridden nodes
//!   <mnt>/ws/...     = the calling process's workspace (resolved per request from its pid)
//!
//! Reads of unmodified files are served from the CAS (loose file or a slice of a pack, kernel page
//! cache kept across opens). Writes go to a per-node upper temp file; when the last writable handle
//! is released the file is hashed *asynchronously* on a thread pool and either stored or, if the
//! content already exists, dropped in favour of the existing object. Path metadata (mode, mtime,
//! size) lives in the node, so cargo's mtime fingerprints are preserved per workspace.
//!
//! Stable path design (see docs/phase1-results.md): every workspace is visible to its own processes
//! at the same absolute path, so compilers produce byte-identical outputs and path-bound caches
//! (rustc incremental) are reusable across workspaces. The kernel has one dcache for the mount, so:
//! * directories below `ws/` get *path-interned* inode numbers ("vids") shared by all workspaces.
//!   A process's cwd dentry therefore never changes identity when another workspace walks the same
//!   path, and getcwd() stays correct. Attributes of vid inodes are never cached (TTL 0) and every
//!   operation on a vid is resolved against the caller's workspace.
//! * files and symlinks keep their per-workspace inodes (page cache, mmap and hard links stay
//!   per workspace) and their dentries get entry TTL 0, so the kernel revalidates them on every
//!   path walk and never hands one workspace's file to another.
//! * the caller's workspace comes from `AIVS_WORKSPACE` in /proc/<pid>/environ (set by `aivs run`),
//!   else from a registered session pid found on the ppid chain; cached per pid for 1 s
//!   (pid_max is 4M, so a pid cannot be recycled within that window).

use crate::base::{self, Base, KIND_DIR, KIND_FILE, KIND_SYMLINK};
use crate::store::{Hash, Obj, Store};
use crate::ws::{self, now_ts, Content, Node, NodeRef, WsState, OWN_START, ROOT_IDX};
use crossbeam_channel::{Receiver, Sender};
use fuser::*;
use parking_lot::{Mutex, RwLock};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MOUNT_ROOT: u64 = 1;
const IDX_BITS: u64 = 40;
const IDX_MASK: u64 = (1 << IDX_BITS) - 1;
/// Inode numbers with this bit set are stable-path directory ids (vids); vid 0 is `<mnt>/ws`.
pub const VID_BIT: u64 = 1 << 62;
const ZERO: Duration = Duration::ZERO;
const CALLER_TTL: Duration = Duration::from_secs(1);

static TRACE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("AIVS_TRACE").is_some());
/// Test knob (AIVS_TEST_COMMIT_DELAY_MS): delay every background commit (of workspace
/// AIVS_TEST_COMMIT_DELAY_WS only, if set).
static COMMIT_DELAY: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    Duration::from_millis(std::env::var("AIVS_TEST_COMMIT_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0))
});
static COMMIT_DELAY_WS: std::sync::LazyLock<Option<String>> =
    std::sync::LazyLock::new(|| std::env::var("AIVS_TEST_COMMIT_DELAY_WS").ok());
macro_rules! trace {
    ($($a:tt)*) => { if *TRACE { eprintln!($($a)*); } };
}

pub use crate::fsopts::{import_lock, DirCache, Opts};

pub struct Ws {
    pub slot: usize,
    pub st: Mutex<WsState>,
    pub dirty: AtomicBool,
    /// Mirror of `st.dirty.queries` readable without the lock (writers check it on every write).
    pub dirty_queries: AtomicU64,
}

#[derive(Default)]
struct Table {
    slots: Vec<Option<Arc<Ws>>>,
    by_name: BTreeMap<String, usize>,
}

enum Src {
    File(File),
    Obj(Obj),
}

struct Handle {
    src: Src,
    ws: Arc<Ws>,
    idx: u64,
    writable: bool,
    _backing: Option<Arc<BackingId>>,
    /// Object this handle reads (Src::Obj): gc keeps it while the handle is open.
    pin: Option<Hash>,
    /// Value of `Ws::dirty_queries` when this (writable) handle last marked its node dirty.
    marked: AtomicU64,
}

struct Job {
    ws: Arc<Ws>,
    idx: u64,
    generation: u64,
    path: PathBuf,
    /// Ticket (set by `enqueue`): `drain` waits for the tickets issued before it was called.
    ticket: u64,
}

#[derive(Default)]
pub struct Stats {
    pub commits: AtomicU64,
    pub dedup_hits: AtomicU64,
    pub new_blobs: AtomicU64,
    pub new_bytes: AtomicU64,
    pub dedup_bytes: AtomicU64,
    pub copy_ups: AtomicU64,
    pub copy_up_bytes: AtomicU64,
    pub passthrough_opens: AtomicU64,
    pub passthrough_fail: AtomicU64,
    pub saves: AtomicU64,
    pub gc_runs: AtomicU64,
    pub gc_objects: AtomicU64,
    pub gc_bytes: AtomicU64,
    pub cross_links: AtomicU64,
    pub caller_misses: AtomicU64,
    pub heals: AtomicU64,
}

type Listing = Arc<Vec<(u64, FileType, String)>>;

/// An open directory handle.
enum DirH {
    /// Listing taken at opendir (mount root, stable-path directories: resolved per caller).
    Ready(Listing),
    /// Per-workspace directory: listed at the first readdir (with a cached listing the kernel
    /// usually never asks), re-listed on a rewind.
    Lazy { ws: Arc<Ws>, idx: u64, ino: u64, snap: Mutex<Option<Listing>> },
}

/// Stable-path directory ids: (parent vid, name) <-> vid, shared by all workspaces.
struct VidTable {
    by_key: HashMap<(u64, String), u64>,
    info: Vec<(u64, String)>,
}

/// What an inode number refers to.
#[derive(Clone, Copy)]
enum Sel {
    Idx(u64),
    Vid(u64),
}

pub struct Shared {
    pub home: PathBuf,
    pub store: Store,
    bases: Mutex<HashMap<String, Arc<Base>>>,
    table: RwLock<Table>,
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    dir_snaps: Mutex<HashMap<u64, Arc<DirH>>>,
    /// DirCache::Full: listing being read in chunks, per directory inode.
    dir_memo: Mutex<HashMap<u64, Listing>>,
    backing: Mutex<HashMap<(usize, u64), (PathBuf, Weak<BackingId>)>>,
    next_fh: AtomicU64,
    /// Held shared by every operation that creates a reference to a store object (commit, save,
    /// snapshot, cross-workspace link); gc holds it exclusively only to open its epoch.
    gc_lock: RwLock<()>,
    /// One gc at a time.
    gc_run: Mutex<()>,
    /// A gc requested through the mount root's xattr is queued (runs in the background).
    gc_queued: AtomicBool,
    pub opts: Opts,
    passthrough_ok: AtomicBool,
    uid: u32,
    gid: u32,
    commit_tx: Sender<Job>,
    pub stats: Stats,
    pending: AtomicU64,
    /// Commit tickets: last issued, and those not finished yet.
    tickets: AtomicU64,
    inflight: Mutex<std::collections::BTreeSet<u64>>,
    vids: RwLock<VidTable>,
    callers: Mutex<HashMap<u32, (Instant, Option<usize>)>>,
    sessions: Mutex<HashMap<u32, (u64, String)>>,
    notifier: OnceLock<Notifier>,
    /// Per-workspace-path dentries to invalidate after a name changed via the stable path.
    inval_tx: Sender<(u64, Option<String>, Option<Sender<()>>)>,
    /// Bumped by every change that can create garbage (commit, save, delete).
    changes: AtomicU64,
    /// Random id of this daemon run: dirty-set sequence numbers are only meaningful within it.
    pub instance: u64,
}

pub struct AivsFs(pub Arc<Shared>);

fn ino_of(slot: usize, idx: u64) -> u64 {
    ((slot as u64 + 1) << IDX_BITS) | idx
}

fn split(ino: u64) -> Option<(usize, u64)> {
    if ino & VID_BIT != 0 {
        return None;
    }
    let hi = ino >> IDX_BITS;
    if hi == 0 { None } else { Some(((hi - 1) as usize, ino & IDX_MASK)) }
}

fn ts(s: i64, ns: u32) -> SystemTime {
    if s >= 0 { UNIX_EPOCH + Duration::new(s as u64, ns) } else { UNIX_EPOCH }
}

fn ftype(kind: u8) -> FileType {
    match kind {
        KIND_DIR => FileType::Directory,
        KIND_SYMLINK => FileType::Symlink,
        _ => FileType::RegularFile,
    }
}

fn errno(e: io::Error) -> Errno {
    Errno::from(e)
}

fn time_or_now(t: TimeOrNow) -> (i64, u32) {
    match t {
        TimeOrNow::Now => now_ts(),
        TimeOrNow::SpecificTime(st) => {
            let d = st.duration_since(UNIX_EPOCH).unwrap_or_default();
            (d.as_secs() as i64, d.subsec_nanos())
        }
    }
}

fn set_file_mtime(path: &Path, s: i64, ns: u32) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let times = [libc::timespec { tv_sec: s, tv_nsec: ns as i64 }, libc::timespec { tv_sec: s, tv_nsec: ns as i64 }];
    let r = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub use crate::sys::proc_stat;

// renameat2 flags; macOS (renamex_np) calls them RENAME_SWAP / RENAME_EXCL.
#[cfg(target_os = "linux")]
const RENAME_EXCHANGE: RenameFlags = RenameFlags::RENAME_EXCHANGE;
#[cfg(target_os = "linux")]
const RENAME_NOREPLACE: RenameFlags = RenameFlags::RENAME_NOREPLACE;
#[cfg(target_os = "macos")]
const RENAME_EXCHANGE: RenameFlags = RenameFlags::RENAME_SWAP;
#[cfg(target_os = "macos")]
const RENAME_NOREPLACE: RenameFlags = RenameFlags::RENAME_EXCL;

impl Shared {
    pub fn new(home: &Path, opts: Opts) -> io::Result<Arc<Shared>> {
        let store = Store::open(&home.join("store"))?;
        fs::create_dir_all(home.join("ws"))?;
        fs::create_dir_all(home.join("bases"))?;
        let (tx, rx) = crossbeam_channel::unbounded::<Job>();
        let (itx, irx) = crossbeam_channel::unbounded::<(u64, Option<String>, Option<Sender<()>>)>();
        let sh = Arc::new(Shared {
            home: home.to_path_buf(),
            store,
            bases: Mutex::new(HashMap::new()),
            table: RwLock::new(Table::default()),
            handles: Mutex::new(HashMap::new()),
            dir_snaps: Mutex::new(HashMap::new()),
            dir_memo: Mutex::new(HashMap::new()),
            backing: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            gc_lock: RwLock::new(()),
            gc_run: Mutex::new(()),
            gc_queued: AtomicBool::new(false),
            passthrough_ok: AtomicBool::new(opts.passthrough),
            opts,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            commit_tx: tx,
            stats: Stats::default(),
            pending: AtomicU64::new(0),
            tickets: AtomicU64::new(0),
            inflight: Mutex::new(std::collections::BTreeSet::new()),
            vids: RwLock::new(VidTable { by_key: HashMap::new(), info: vec![(0, String::new())] }),
            callers: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            notifier: OnceLock::new(),
            inval_tx: itx,
            changes: AtomicU64::new(0),
            instance: {
                let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
                (t ^ ((std::process::id() as u64) << 32)) | 1
            },
        });
        sh.load_workspaces()?;
        for _ in 0..sh.opts.hash_threads.max(1) {
            let w = Arc::downgrade(&sh);
            let rx: Receiver<Job> = rx.clone();
            std::thread::spawn(move || {
                while let Ok(job) = rx.recv() {
                    let Some(sh) = w.upgrade() else { break };
                    let t = job.ticket;
                    sh.commit(job);
                    sh.inflight.lock().remove(&t);
                    sh.pending.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
        {
            // The same workspace is visible at <mnt>/<ws>/... and (for its processes) at <mnt>/ws/...
            // The kernel caches entries per path. Stable-path entries are never cached for files
            // (TTL 0); per-workspace entries are, so a name removed or replaced through the stable
            // path must be invalidated under the per-workspace path too. Per-workspace directory
            // listings are cached too (FOPEN_CACHE_DIR): (ino, None) drops an inode's cached
            // listing and attributes.
            let w = Arc::downgrade(&sh);
            std::thread::spawn(move || {
                while let Ok((parent, name, done)) = irx.recv() {
                    let Some(sh) = w.upgrade() else { break };
                    if let Some(n) = sh.notifier.get() {
                        match &name {
                            Some(name) => {
                                let _ = n.inval_entry(INodeNo(parent), OsStr::new(name));
                            }
                            None => {
                                let _ = n.inval_inode(INodeNo(parent), 0, 0);
                            }
                        }
                    }
                    if let Some(d) = done {
                        let _ = d.send(());
                    }
                }
            });
        }
        let w = Arc::downgrade(&sh);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            let Some(sh) = w.upgrade() else { break };
            if let Err(e) = sh.flush_all(false) {
                eprintln!("aivs: flush failed: {e}");
            }
        });
        if !sh.opts.gc_interval.is_zero() {
            let w = Arc::downgrade(&sh);
            let every = sh.opts.gc_interval;
            std::thread::spawn(move || {
                let mut seen = u64::MAX;
                loop {
                    std::thread::sleep(every);
                    let Some(sh) = w.upgrade() else { break };
                    let now = sh.changes.load(Ordering::SeqCst);
                    if now == seen {
                        continue;
                    }
                    // Persist first so that superseded trees are garbage too.
                    let _ = sh.flush_all(false);
                    match sh.gc(0.25) {
                        Ok(Some((n, b))) => {
                            seen = sh.changes.load(Ordering::SeqCst);
                            if n > 0 {
                                eprintln!("aivs: auto-gc removed {n} objects, {b} bytes");
                            }
                        }
                        Ok(None) => {} // an import holds the store lock; retry next tick
                        Err(e) => eprintln!("aivs: auto-gc failed: {e}"),
                    }
                }
            });
        }
        Ok(sh)
    }

    pub fn get_base(&self, name: &str) -> io::Result<Arc<Base>> {
        let mut b = self.bases.lock();
        if let Some(x) = b.get(name) {
            return Ok(x.clone());
        }
        self.store.refresh()?;
        let base = Arc::new(Base::load(&self.store, &self.home, name)?);
        b.insert(name.to_string(), base.clone());
        Ok(base)
    }

    fn load_workspaces(self: &Arc<Self>) -> io::Result<()> {
        let hdrs = ws::list_ws_headers(&self.home)?;
        let mut t = self.table.write();
        for hdr in hdrs {
            let st = WsState::load(&self.store, &hdr, &mut |b| self.get_base(b))?;
            // Re-queue uncommitted upper files left from a previous run.
            let uppers: Vec<(u64, PathBuf)> = st
                .nodes
                .iter()
                .filter_map(|(&i, n)| match &n.content {
                    Content::Upper { path, .. } => Some((i, path.clone())),
                    _ => None,
                })
                .collect();
            let slot = t.slots.len();
            let ws = Arc::new(Ws { slot, st: Mutex::new(st), dirty: AtomicBool::new(false), dirty_queries: AtomicU64::new(0) });
            t.by_name.insert(hdr.name.clone(), slot);
            t.slots.push(Some(ws.clone()));
            for (idx, path) in uppers {
                self.enqueue(Job { ws: ws.clone(), idx, generation: 0, path, ticket: 0 });
            }
        }
        Ok(())
    }

    /// Persist one workspace (tree objects + header).
    fn save_ws(&self, ws: &Ws) -> io::Result<()> {
        let _g = self.gc_lock.read();
        let mut st = ws.st.lock();
        if st.deleted {
            return Ok(());
        }
        let root = st.save_tree(&self.store)?;
        if st.saved_root != Some(root) {
            ws::write_ws_header(&self.home, &st.header(&root))?;
            st.saved_root = Some(root);
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
        self.stats.saves.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn flush_all(&self, force: bool) -> io::Result<()> {
        let wss: Vec<Arc<Ws>> = self.table.read().slots.iter().flatten().cloned().collect();
        for ws in wss {
            if force || ws.dirty.swap(false, Ordering::SeqCst) {
                if let Err(e) = self.save_ws(&ws) {
                    ws.dirty.store(true, Ordering::SeqCst);
                    return Err(e);
                }
            }
        }
        let s = &self.stats;
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let j = serde_json::json!({
            "commits": l(&s.commits), "dedup_hits": l(&s.dedup_hits), "dedup_bytes": l(&s.dedup_bytes),
            "new_blobs": l(&s.new_blobs), "new_bytes": l(&s.new_bytes),
            "copy_ups": l(&s.copy_ups), "copy_up_bytes": l(&s.copy_up_bytes),
            "passthrough_enabled": self.passthrough_ok.load(Ordering::Relaxed),
            "passthrough_opens": l(&s.passthrough_opens), "passthrough_fail": l(&s.passthrough_fail),
            "saves": l(&s.saves), "gc_runs": l(&s.gc_runs), "gc_objects": l(&s.gc_objects), "gc_bytes": l(&s.gc_bytes),
            "cross_ws_links": l(&s.cross_links), "caller_lookups": l(&s.caller_misses), "stable_heals": l(&s.heals),
            "pending_commits": self.pending.load(Ordering::Relaxed),
        });
        fs::write(self.home.join("daemon-stats.json"), serde_json::to_vec_pretty(&j).unwrap())?;
        Ok(())
    }

    fn ws(&self, slot: usize) -> Option<Arc<Ws>> {
        self.table.read().slots.get(slot).cloned().flatten()
    }

    fn ws_by_name(&self, name: &str) -> Option<Arc<Ws>> {
        let t = self.table.read();
        t.by_name.get(name).and_then(|&s| t.slots[s].clone())
    }

    fn enqueue(&self, mut job: Job) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        let mut inf = self.inflight.lock();
        job.ticket = self.tickets.fetch_add(1, Ordering::SeqCst) + 1;
        inf.insert(job.ticket);
        drop(inf);
        let _ = self.commit_tx.send(job);
    }

    /// Wait until the commits queued *before* this call are done (flush, snapshot, unmount).
    /// Commits queued later are not waited for, so this ends even under writes that never pause.
    pub fn drain(&self) {
        let target = self.tickets.load(Ordering::SeqCst);
        loop {
            match self.inflight.lock().first() {
                Some(&t) if t <= target => {}
                _ => return,
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Hash an upper file and turn it into an object reference (or drop it on a dedup hit).
    fn commit(&self, job: Job) {
        if *COMMIT_DELAY > Duration::ZERO && COMMIT_DELAY_WS.as_ref().is_none_or(|w| *w == job.ws.st.lock().name) {
            std::thread::sleep(*COMMIT_DELAY); // test knob: widen the "still hashing" window
        }
        let Ok((hash, len, data)) = Store::hash_file_keep(&job.path) else { return };
        let _g = self.gc_lock.read();
        let mut st = job.ws.st.lock();
        if st.deleted {
            let _ = fs::remove_file(&job.path);
            return;
        }
        if st.writers.get(&job.idx).copied().unwrap_or(0) > 0 {
            return;
        }
        let Some(n) = st.nodes.get(&job.idx) else {
            let _ = fs::remove_file(&job.path);
            return;
        };
        match &n.content {
            Content::Upper { path, generation } if *path == job.path && (*generation == job.generation || job.generation == 0) => {}
            _ => return, // stale: file was reopened for writing / replaced
        }
        if let Err(e) = self.commit_locked(&mut st, job.idx, &job.path, hash, len, data.as_deref()) {
            eprintln!("aivs: commit failed for {:?}: {e}", job.path);
        }
        job.ws.dirty.store(true, Ordering::Relaxed);
    }

    /// Store the upper file of node `idx` (caller holds gc_lock.read and the ws lock).
    fn commit_locked(&self, st: &mut WsState, idx: u64, path: &Path, hash: Hash, len: u64, data: Option<&[u8]>) -> io::Result<()> {
        let md = fs::metadata(path)?;
        if md.len() != len {
            return Err(io::Error::other("file changed while hashing"));
        }
        let created = self.store.adopt(path, &hash, len, data)?;
        self.stats.commits.fetch_add(1, Ordering::Relaxed);
        if created {
            self.stats.new_blobs.fetch_add(1, Ordering::Relaxed);
            self.stats.new_bytes.fetch_add(len, Ordering::Relaxed);
        } else {
            self.stats.dedup_hits.fetch_add(1, Ordering::Relaxed);
            self.stats.dedup_bytes.fetch_add(len, Ordering::Relaxed);
        }
        let n = st.nodes.get_mut(&idx).unwrap();
        n.content = Content::Blob(hash);
        n.size = len;
        n.mtime_s = md.mtime();
        n.mtime_ns = md.mtime_nsec() as u32;
        self.changes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Mark-and-sweep: every object not reachable from a base or a workspace (in memory or its
    /// last saved tree) is deleted. Returns None if an offline import holds the store lock.
    ///
    /// Concurrent with everything else (no wait for pending commits, no long lock):
    /// 1. open an epoch: under the exclusive gc lock (which only waits for reference-creating
    ///    operations already in progress: a commit's link/append, a tree save) the store starts
    ///    recording every object stored or re-referenced from now on (`Store::touch`);
    /// 2. mark: roots are read one workspace at a time (own blobs, last saved tree), plus bases,
    ///    git index objects and objects pinned by open handles. Pending upper files are not
    ///    objects yet; when they are committed later they are touched;
    /// 3. sweep: an object is deleted only if it was unmarked *and* not touched since the epoch
    ///    began, checked per object atomically with `touch` (a dedup hit racing with the sweep
    ///    either keeps the object or finds it gone and stores it again).
    pub fn gc(&self, min_dead_ratio: f64) -> io::Result<Option<(u64, u64)>> {
        let _run = self.gc_run.lock();
        let Some(_imp) = import_lock(&self.store, false)? else { return Ok(None) };
        let t0 = Instant::now();
        self.store.refresh()?;
        {
            let _g = self.gc_lock.write();
            self.store.begin_gc_epoch();
        }
        let r = self.gc_mark_sweep(min_dead_ratio);
        let touched = self.store.end_gc_epoch();
        let (n, b, live, pinned) = r?;
        self.stats.gc_runs.fetch_add(1, Ordering::Relaxed);
        self.stats.gc_objects.fetch_add(n, Ordering::Relaxed);
        self.stats.gc_bytes.fetch_add(b, Ordering::Relaxed);
        let _ = fs::write(
            self.home.join("last-gc.json"),
            format!(
                "{{\"objects\":{n},\"bytes\":{b},\"live\":{live},\"pinned_by_handles\":{pinned},\"touched_during_gc\":{touched},\"ms\":{},\"time\":{}}}",
                t0.elapsed().as_millis(),
                now_ts().0
            ),
        );
        Ok(Some((n, b)))
    }

    fn gc_mark_sweep(&self, min_dead_ratio: f64) -> io::Result<(u64, u64, usize, usize)> {
        let mut live: HashSet<Hash> = HashSet::new();
        for name in base::list_bases(&self.home)? {
            let b = self.get_base(&name)?;
            live.extend(b.all_hashes().copied());
        }
        // Git indexes generated for bases (worktrees hard-link them; see gitwt.rs).
        live.extend(crate::gitwt::all_base_index_hashes(&self.home));
        let wss: Vec<Arc<Ws>> = self.table.read().slots.iter().flatten().cloned().collect();
        let mut roots = vec![];
        for ws in wss {
            let (own, root) = {
                let st = ws.st.lock();
                (st.own_blobs().copied().collect::<Vec<Hash>>(), st.saved_root)
            };
            live.extend(own);
            roots.extend(root);
        }
        for r in &roots {
            base::reachable(&self.store, r, &mut live)?;
        }
        // Open handles pin what they read, even after the name is gone (unlink, rename-over): an
        // object handle pins its hash; an upper-file handle pins the file's inode, which becomes
        // a loose object if the content is committed while the handle is open.
        let mut pinned_files: HashSet<(u64, u64)> = HashSet::new();
        let mut pinned = 0usize;
        let hs: Vec<Arc<Handle>> = self.handles.lock().values().cloned().collect();
        for h in hs {
            if let Some(p) = h.pin {
                pinned += live.insert(p) as usize;
            }
            if let Src::File(f) = &h.src {
                if let Ok(md) = f.metadata() {
                    pinned_files.insert((md.dev(), md.ino()));
                }
            }
        }
        let (n, b) = self.store.sweep(&live, min_dead_ratio, &pinned_files)?;
        Ok((n, b, live.len(), pinned))
    }

    /// gc requested through the mount root's xattr: the kernel holds the root directory's lock
    /// until the request is answered (blocking `ls <mnt>` and lookups at the root), so the gc
    /// runs in the background and the request returns at once. `jj aivs gc` uses the control
    /// socket instead (synchronous, no kernel lock).
    fn gc_async(self: &Arc<Self>, ratio: f64) {
        if self.gc_queued.swap(true, Ordering::SeqCst) {
            return; // one is queued already and will run after the current one
        }
        let sh = self.clone();
        std::thread::spawn(move || {
            let _ = sh.flush_all(true);
            sh.gc_queued.store(false, Ordering::SeqCst);
            match sh.gc(ratio) {
                Ok(Some((n, b))) => eprintln!("aivs: gc removed {n} objects, {b} bytes"),
                Ok(None) => {}
                Err(e) => eprintln!("aivs: gc failed: {e}"),
            }
        });
    }

    /// Paths of `ws_name` changed after sequence `since` of daemon run `instance`.
    /// Returns (current sequence, None = scan everything | Some(paths)).
    pub fn dirty_query(&self, ws_name: &str, instance: u64, since: u64) -> io::Result<(u64, Option<Vec<String>>)> {
        let ws = self.ws_by_name(ws_name).ok_or(io::Error::from_raw_os_error(libc::ENOENT))?;
        let mut st = ws.st.lock();
        st.dirty.queries += 1;
        ws.dirty_queries.store(st.dirty.queries, Ordering::SeqCst);
        let cur = st.dirty.seq;
        if instance != self.instance || since < st.dirty.floor || since > cur {
            return Ok((cur, None));
        }
        let paths = st.dirty.paths.iter().filter(|(_, q)| **q > since).map(|(p, _)| p.clone()).collect();
        Ok((cur, Some(paths)))
    }

    /// Like `dirty_query`, for observers (`jj aivs overlap`): does not count as a query, so it
    /// changes nothing for the snapshotting client. `since == 0` with the current instance: every
    /// path recorded since the daemon started (or since the log was last reset).
    pub fn dirty_peek(&self, ws_name: &str, instance: u64, since: u64) -> io::Result<(u64, Option<Vec<String>>)> {
        let ws = self.ws_by_name(ws_name).ok_or(io::Error::from_raw_os_error(libc::ENOENT))?;
        let st = ws.st.lock();
        let cur = st.dirty.seq;
        if instance != self.instance || since < st.dirty.floor || since > cur {
            return Ok((cur, None));
        }
        let paths = st.dirty.paths.iter().filter(|(_, q)| **q > since).map(|(p, _)| p.clone()).collect();
        Ok((cur, Some(paths)))
    }

    /// Freeze a workspace's current view into a new base (zero copy: same objects).
    /// `jj_rev`: the jj commit whose tree the view matches (the caller provides its tree_state).
    fn snapshot(&self, ws_name: &str, base_name: &str, jj_rev: Option<&str>) -> io::Result<()> {
        let ws = self.ws_by_name(ws_name).ok_or(io::Error::from_raw_os_error(libc::ENOENT))?;
        self.drain();
        let _g = self.gc_lock.read();
        let mut st = ws.st.lock();
        if st.nodes.values().any(|n| matches!(n.content, Content::Upper { .. })) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let root = st.save_tree(&self.store)?;
        ws::write_ws_header(&self.home, &st.header(&root))?;
        st.saved_root = Some(root);
        // The base excludes the workspace's own VCS metadata, like `aivs import` does.
        let entries: Vec<crate::tree::Entry> = crate::tree::decode(&self.store.read(&root)?)?
            .into_iter()
            .filter(|e| e.name != ".jj" && e.name != ".git")
            .collect();
        let root = self.store.put(&crate::tree::encode(&entries))?.0;
        if jj_rev.is_none() {
            if let Some(b) = &st.base {
                let _ = fs::copy(base::tree_state_path(&self.home, b.name()), base::tree_state_path(&self.home, base_name));
            }
        }
        let jj_rev = match jj_rev {
            Some(r) => Some(r.to_string()),
            None => st.base.as_ref().and_then(|b| b.header.jj_rev.clone()),
        };
        let src = st.base.as_ref().map(|b| b.header.source_dir.clone()).unwrap_or_default();
        base::write_header(
            &self.home,
            &base::BaseHeader { name: base_name.into(), root: crate::store::hex(&root), source_dir: src, jj_rev, created: now_ts().0, auto: false, trusted: false },
        )?;
        self.bases.lock().remove(base_name);
        Ok(())
    }

    // ---------- stable path ----------

    fn intern(&self, parent: u64, name: &str) -> u64 {
        if let Some(&v) = self.vids.read().by_key.get(&(parent, name.to_string())) {
            return v;
        }
        let mut t = self.vids.write();
        if let Some(&v) = t.by_key.get(&(parent, name.to_string())) {
            return v;
        }
        let v = t.info.len() as u64;
        t.info.push((parent, name.to_string()));
        t.by_key.insert((parent, name.to_string()), v);
        v
    }

    /// Workspace slot of the process that sent a request.
    fn caller_slot(&self, pid: u32) -> Option<usize> {
        if pid == 0 {
            return None;
        }
        if let Some((t, s)) = self.callers.lock().get(&pid) {
            if t.elapsed() < CALLER_TTL {
                return *s;
            }
        }
        self.stats.caller_misses.fetch_add(1, Ordering::Relaxed);
        let s = self.resolve_pid(pid);
        let mut c = self.callers.lock();
        if c.len() > 100_000 {
            c.retain(|_, (t, _)| t.elapsed() < CALLER_TTL);
        }
        c.insert(pid, (Instant::now(), s));
        s
    }

    fn resolve_pid(&self, pid: u32) -> Option<usize> {
        let name = |n: &str| self.table.read().by_name.get(n).copied();
        if let Some(v) = crate::sys::proc_env(pid, "AIVS_WORKSPACE") {
            return name(&String::from_utf8_lossy(&v));
        }
        let sessions = self.sessions.lock().clone();
        if sessions.is_empty() {
            return None;
        }
        let mut p = pid;
        for _ in 0..128 {
            let (ppid, start) = proc_stat(p)?;
            if let Some((st, ws)) = sessions.get(&p) {
                if *st == start {
                    return name(ws);
                }
            }
            if ppid <= 1 {
                return None;
            }
            p = ppid;
        }
        None
    }

    fn caller_ws(&self, req: &Request) -> Option<Arc<Ws>> {
        self.caller_slot(req.pid()).and_then(|s| self.ws(s))
    }

    /// Node index of stable directory `vid` in `st`. Err(ENOENT) if the caller's workspace has no
    /// directory there; if it has a non-directory, the kernel's cached dentry is expired.
    fn resolve_vid(&self, st: &mut WsState, vid: u64) -> Result<u64, Errno> {
        if vid == 0 {
            return Ok(ROOT_IDX);
        }
        if let Some(&i) = st.vid_memo.get(&vid) {
            return Ok(i);
        }
        let (p, name) = self.vids.read().info.get(vid as usize).cloned().ok_or(Errno::ENOENT)?;
        let pi = self.resolve_vid(st, p)?;
        let c = st.lookup_child(pi, &name).ok_or(Errno::ENOENT)?;
        if st.get(c).map(|r| r.kind()) != Some(KIND_DIR) {
            self.heal(p, &name);
            return Err(Errno::ENOENT);
        }
        st.vid_memo.insert(vid, c);
        Ok(c)
    }

    /// Ask the kernel to revalidate a stable-path dentry (asynchronously: the kernel may hold
    /// the parent's lock until the current request is answered).
    fn heal(&self, parent_vid: u64, name: &str) {
        let Some(n) = self.notifier.get().cloned() else { return };
        self.stats.heals.fetch_add(1, Ordering::Relaxed);
        let name = name.to_string();
        std::thread::spawn(move || {
            let p = INodeNo(VID_BIT | parent_vid);
            if n.expire_entry(p, OsStr::new(&name)).is_err() {
                let _ = n.inval_entry(p, OsStr::new(&name));
            }
        });
    }

    /// After the entry `name` of directory `dir` of workspace `slot` was created, removed or
    /// replaced via the stable path (pid mode: a different kernel inode than the per-workspace
    /// directory), drop what the kernel caches under the per-workspace path: the entry, and the
    /// directory's cached listing and attributes (its mtime changed).
    /// Waits (bounded) until the kernel has processed both, so the caller's next operation
    /// through the per-workspace path already sees the change. Must be called before replying
    /// and without holding the workspace lock.
    fn inval_perws(&self, slot: usize, dir: u64, name: &str) {
        let (tx, rx) = crossbeam_channel::bounded(2);
        let ino = ino_of(slot, dir);
        let _ = self.inval_tx.send((ino, Some(name.to_string()), Some(tx.clone())));
        let _ = self.inval_tx.send((ino, None, Some(tx)));
        for _ in 0..2 {
            let _ = rx.recv_timeout(Duration::from_millis(50));
        }
    }

    /// The daemon itself changed directory `dir` of workspace `slot` (not through a kernel
    /// operation on that inode): drop its cached listing and attributes (waits, bounded), and
    /// cached entries for `names` (asynchronously: the caller may be a request that holds the
    /// directory's lock, which an entry invalidation needs).
    fn inval_dir(&self, slot: usize, dir: u64, names: &[String]) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let ino = ino_of(slot, dir);
        let _ = self.inval_tx.send((ino, None, Some(tx)));
        let _ = rx.recv_timeout(Duration::from_millis(50));
        for n in names {
            let _ = self.inval_tx.send((ino, Some(n.clone()), None));
        }
    }

    fn register_session(&self, pid: u32, ws: &str) -> io::Result<()> {
        let (_, start) = proc_stat(pid).ok_or(io::Error::from_raw_os_error(libc::ESRCH))?;
        if self.ws_by_name(ws).is_none() {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        let mut s = self.sessions.lock();
        s.retain(|p, (st, _)| proc_stat(*p).map(|x| x.1) == Some(*st));
        s.insert(pid, (start, ws.to_string()));
        drop(s);
        self.callers.lock().clear();
        Ok(())
    }

    // ---------- attributes ----------

    fn mk_attr(&self, ino: u64, kind: u8, perm: u16, size: u64, ms: i64, mns: u32) -> FileAttr {
        let t = ts(ms, mns);
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: ftype(kind),
            perm,
            nlink: if kind == KIND_DIR { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn attr_of(&self, ino: u64, r: &NodeRef) -> FileAttr {
        match r {
            NodeRef::Base(b, i) => {
                let n = b.node(*i);
                // lstat's st_size of a symlink is its target's length (git relies on it).
                let size = if n.kind == KIND_SYMLINK { n.target.as_ref().map_or(0, |t| t.len() as u64) } else { n.size };
                self.mk_attr(ino, n.kind, n.perm, size, n.mtime_s, n.mtime_ns)
            }
            NodeRef::Own(n) => {
                if let Content::Upper { path, .. } = &n.content {
                    if let Ok(md) = fs::metadata(path) {
                        let mut a = self.mk_attr(ino, KIND_FILE, n.perm, md.len(), md.mtime(), md.mtime_nsec() as u32);
                        a.nlink = n.nlink;
                        return a;
                    }
                }
                let size = if let Content::Symlink(t) = &n.content { t.len() as u64 } else { n.size };
                let mut a = self.mk_attr(ino, n.kind(), n.perm, size, n.mtime_s, n.mtime_ns);
                if n.kind() != KIND_DIR {
                    a.nlink = n.nlink;
                }
                a
            }
        }
    }

    fn root_attr(&self) -> FileAttr {
        let mut a = self.mk_attr(MOUNT_ROOT, KIND_DIR, 0o755, 0, 0, 0);
        a.mtime = SystemTime::now();
        a
    }

    /// Inode number and TTLs (attr, entry) for child `c` named `name` of a directory that was
    /// reached via `stable` (the directory's vid) or via a per-workspace path (None).
    fn child_ino(&self, slot: usize, st: &mut WsState, stable: Option<u64>, name: &str, c: u64) -> (u64, Duration, Duration) {
        let kind = st.get(c).map(|r| r.kind()).unwrap_or(KIND_FILE);
        match stable {
            None => (ino_of(slot, c), self.opts.ttl, self.opts.ttl),
            Some(pv) if kind == KIND_DIR => {
                let v = self.intern(pv, name);
                st.vid_memo.insert(v, c);
                (VID_BIT | v, ZERO, self.opts.stable_dir_ttl)
            }
            Some(_) => (ino_of(slot, c), self.opts.ttl, ZERO),
        }
    }

    fn reply_entry(&self, slot: usize, st: &mut WsState, stable: Option<u64>, name: &str, c: u64, reply: ReplyEntry) {
        let (attr, attr_ttl, entry_ttl) = self.entry_of(slot, st, stable, name, c);
        reply.entry_with_ttls(&attr_ttl, &entry_ttl, &attr, Generation(0));
    }

    fn entry_of(&self, slot: usize, st: &mut WsState, stable: Option<u64>, name: &str, c: u64) -> (FileAttr, Duration, Duration) {
        let (ino, attr_ttl, entry_ttl) = self.child_ino(slot, st, stable, name, c);
        let r = st.get(c).unwrap();
        (self.attr_of(ino, &r), attr_ttl, entry_ttl)
    }

    /// Reply to a create-like request (mknod, mkdir, symlink, link) for new entry `name` -> `c`
    /// in `dir`. Through the stable path, the per-workspace view is invalidated first (and the
    /// workspace lock released for that).
    fn reply_created(&self, slot: usize, mut st: parking_lot::MutexGuard<'_, WsState>, stable: Option<u64>, dir: u64, name: &str, c: u64, reply: ReplyEntry) {
        let (attr, attr_ttl, entry_ttl) = self.entry_of(slot, &mut st, stable, name, c);
        drop(st);
        if stable.is_some() {
            self.inval_perws(slot, dir, name);
        }
        reply.entry_with_ttls(&attr_ttl, &entry_ttl, &attr, Generation(0));
    }

    // ---------- tree mutations ----------

    fn touch_dir(st: &mut WsState, dir: u64) {
        let (s, ns) = now_ts();
        if let Some(n) = st.materialize(dir) {
            n.mtime_s = s;
            n.mtime_ns = ns;
        }
    }

    fn dir_insert(st: &mut WsState, dir: u64, name: &str, child: u64) -> Result<(), Errno> {
        Self::touch_dir(st, dir);
        match st.materialize(dir).map(|n| &mut n.content) {
            Some(Content::Dir(m)) => {
                m.insert(name.to_string(), child);
                st.name_added(dir, name, child);
                Ok(())
            }
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn dir_remove(st: &mut WsState, dir: u64, name: &str) -> Option<u64> {
        Self::touch_dir(st, dir);
        let c = match st.materialize(dir).map(|n| &mut n.content) {
            Some(Content::Dir(m)) => m.remove(name),
            _ => None,
        };
        if let Some(c) = c {
            st.name_removed(dir, name, c);
        }
        c
    }

    /// Forget a node that is no longer reachable. Upper files are removed (open fds stay valid).
    fn drop_node(st: &mut WsState, idx: u64) {
        if let Some(n) = st.nodes.get_mut(&idx) {
            if n.nlink > 1 {
                n.nlink -= 1;
                return;
            }
        }
        if let Some(n) = st.nodes.remove(&idx) {
            if let Content::Upper { path, .. } = n.content {
                let _ = fs::remove_file(path);
            }
        }
        if st.names.get(&idx).is_some_and(|v| v.is_empty()) && idx >= OWN_START {
            st.names.remove(&idx);
        }
        if idx < OWN_START {
            // A base node that was never overridden: shadow it out of every map (it is simply no
            // longer referenced by its parent, which was materialized by dir_remove).
        }
    }

    fn new_upper(&self, slot: usize, idx_hint: u64) -> io::Result<(PathBuf, File)> {
        let p = self.store.new_tmp_path(&format!("w{slot}-{idx_hint}"));
        let f = OpenOptions::new().read(true).write(true).create_new(true).mode(0o644).open(&p)?;
        Ok((p, f))
    }

    /// Ensure the node is an upper file (copy-up from its object unless truncating) and return its path.
    fn copy_up(&self, slot: usize, st: &mut WsState, idx: u64, truncate: bool) -> io::Result<PathBuf> {
        let hash = match &st.materialize(idx).ok_or(io::Error::from_raw_os_error(libc::ENOENT))?.content {
            Content::Upper { path, .. } => {
                let path = path.clone();
                if truncate {
                    OpenOptions::new().write(true).open(&path)?.set_len(0)?;
                }
                let n = st.nodes.get_mut(&idx).unwrap();
                if let Content::Upper { generation, .. } = &mut n.content {
                    *generation += 1;
                }
                return Ok(path);
            }
            Content::Blob(h) => *h,
            Content::Dir(_) => return Err(io::Error::from_raw_os_error(libc::EISDIR)),
            Content::Symlink(_) => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        };
        let (p, f) = self.new_upper(slot, idx)?;
        if !truncate {
            let n = match self.store.open_obj(&hash)? {
                Obj::Loose(mut src) => {
                    let mut dst = f;
                    io::copy(&mut src, &mut dst)?
                }
                o @ Obj::Packed { .. } => {
                    let data = o.read_all()?;
                    f.write_all_at(&data, 0)?;
                    data.len() as u64
                }
            };
            self.stats.copy_ups.fetch_add(1, Ordering::Relaxed);
            self.stats.copy_up_bytes.fetch_add(n, Ordering::Relaxed);
            // Preserve the node's mtime on the upper file until it is actually written.
            let node = st.nodes.get(&idx).unwrap();
            let _ = set_file_mtime(&p, node.mtime_s, node.mtime_ns);
        }
        let n = st.nodes.get_mut(&idx).unwrap();
        n.content = Content::Upper { path: p.clone(), generation: 1 };
        Ok(p)
    }

    fn register_handle(&self, h: Handle) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles.lock().insert(fh, Arc::new(h));
        fh
    }

    /// Try to obtain a passthrough backing id for (slot, idx) backed by `file`.
    fn backing_for(
        &self,
        slot: usize,
        idx: u64,
        path: &Path,
        file: &File,
        open: &dyn Fn(&File) -> io::Result<BackingId>,
    ) -> Option<Arc<BackingId>> {
        if !self.passthrough_ok.load(Ordering::Relaxed) {
            return None;
        }
        let mut cache = self.backing.lock();
        if let Some((p, w)) = cache.get(&(slot, idx)) {
            if let Some(b) = w.upgrade() {
                return if p == path { Some(b) } else { None };
            }
        }
        match open(file) {
            Ok(b) => {
                let b = Arc::new(b);
                cache.insert((slot, idx), (path.to_path_buf(), Arc::downgrade(&b)));
                self.stats.passthrough_opens.fetch_add(1, Ordering::Relaxed);
                Some(b)
            }
            Err(e) => {
                self.stats.passthrough_fail.fetch_add(1, Ordering::Relaxed);
                if e.raw_os_error() == Some(libc::EPERM) || e.raw_os_error() == Some(libc::EINVAL) {
                    eprintln!("aivs: passthrough unavailable ({e}); disabling");
                    self.passthrough_ok.store(false, Ordering::Relaxed);
                }
                None
            }
        }
    }

    fn create_ws(&self, name: &str) -> io::Result<Arc<Ws>> {
        if name == self.opts.stable_name {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let mut t = self.table.write();
        if t.by_name.contains_key(name) {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let slot = t.slots.len();
        let ws = Arc::new(Ws { slot, st: Mutex::new(WsState::new(name)), dirty: AtomicBool::new(true), dirty_queries: AtomicU64::new(0) });
        t.by_name.insert(name.to_string(), slot);
        t.slots.push(Some(ws.clone()));
        drop(t);
        self.callers.lock().clear();
        Ok(ws)
    }

    fn delete_ws(&self, name: &str) -> io::Result<()> {
        let ws = {
            let mut t = self.table.write();
            let slot = t.by_name.remove(name).ok_or(io::Error::from_raw_os_error(libc::ENOENT))?;
            t.slots[slot].take().unwrap()
        };
        self.callers.lock().clear();
        let mut st = ws.st.lock();
        st.deleted = true;
        for n in st.nodes.values() {
            if let Content::Upper { path, .. } = &n.content {
                let _ = fs::remove_file(path);
            }
        }
        st.nodes.clear();
        st.saved_root = None;
        let _ = fs::remove_file(ws::ws_header_path(&self.home, name));
        self.changes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Hard link across workspaces: the new name gets the source's committed content and
    /// metadata (a copy-on-write "snapshot link": later writes through one name are not seen
    /// through the other). Uncommitted sources are committed inline first.
    fn cross_link(&self, src: &Arc<Ws>, sidx: u64) -> Result<Node, Errno> {
        let mut st = src.st.lock();
        let n = match st.get(sidx) {
            None => return Err(Errno::ENOENT),
            Some(NodeRef::Base(b, i)) => {
                let bn = b.node(i);
                match bn.kind {
                    KIND_DIR => return Err(Errno::EPERM),
                    KIND_SYMLINK => Node { perm: bn.perm, mtime_s: bn.mtime_s, mtime_ns: bn.mtime_ns, size: bn.size, content: Content::Symlink(bn.target.clone().unwrap_or_default()), nlink: 1 },
                    _ => Node { perm: bn.perm, mtime_s: bn.mtime_s, mtime_ns: bn.mtime_ns, size: bn.size, content: Content::Blob(bn.hash.unwrap()), nlink: 1 },
                }
            }
            Some(NodeRef::Own(n)) => {
                let n = n.clone();
                match &n.content {
                    Content::Dir(_) => return Err(Errno::EPERM),
                    Content::Upper { path, .. } => {
                        if st.writers.get(&sidx).copied().unwrap_or(0) > 0 {
                            return Err(Errno::EXDEV);
                        }
                        let path = path.clone();
                        let (h, len, data) = Store::hash_file_keep(&path).map_err(errno)?;
                        self.commit_locked(&mut st, sidx, &path, h, len, data.as_deref()).map_err(errno)?;
                        src.dirty.store(true, Ordering::Relaxed);
                        let mut n = st.nodes[&sidx].clone();
                        n.nlink = 1;
                        n
                    }
                    Content::Blob(h) => {
                        // A new reference to an existing object (gc epoch, see Store::touch).
                        self.store.touch(h);
                        Node { nlink: 1, ..n }
                    }
                    _ => Node { nlink: 1, ..n },
                }
            }
        };
        Ok(n)
    }
}

macro_rules! tryr {
    ($reply:expr, $e:expr) => {
        match $e {
            Ok(v) => v,
            Err(err) => {
                $reply.error(err);
                return;
            }
        }
    };
}

impl AivsFs {
    /// Workspace and node selector for an inode (vids resolve to the caller's workspace).
    fn sel(&self, req: &Request, ino: u64) -> Result<(Arc<Ws>, Sel), Errno> {
        if ino & VID_BIT != 0 {
            if self.0.opts.dir_cache == DirCache::Full {
                return Err(Errno::EOPNOTSUPP); // pid mode is unavailable (see DirCache::Full)
            }
            let ws = self.0.caller_ws(req).ok_or(Errno::ENOENT)?;
            return Ok((ws, Sel::Vid(ino & !VID_BIT)));
        }
        let (slot, idx) = split(ino).ok_or(Errno::EPERM)?;
        Ok((self.0.ws(slot).ok_or(Errno::ENOENT)?, Sel::Idx(idx)))
    }

    fn res(&self, st: &mut WsState, s: Sel) -> Result<(u64, Option<u64>), Errno> {
        match s {
            Sel::Idx(i) => Ok((i, None)),
            Sel::Vid(v) => Ok((self.0.resolve_vid(st, v)?, Some(v))),
        }
    }

    /// Listing of a directory by inode (DirCache::Full: no handle). Stable-path directories are
    /// refused (pid mode is unavailable in that mode).
    fn list_by_ino(&self, ino: u64) -> Result<Listing, Errno> {
        let sh = &self.0;
        let mut entries: Vec<(u64, FileType, String)> =
            vec![(ino, FileType::Directory, ".".into()), (ino, FileType::Directory, "..".into())];
        if ino == MOUNT_ROOT {
            if !sh.opts.stable_name.is_empty() {
                entries.push((VID_BIT, FileType::Directory, sh.opts.stable_name.clone()));
            }
            let t = sh.table.read();
            for (n, &s) in &t.by_name {
                entries.push((ino_of(s, ROOT_IDX), FileType::Directory, n.clone()));
            }
            return Ok(Arc::new(entries));
        }
        let (slot, idx) = split(ino).ok_or(Errno::EOPNOTSUPP)?;
        let ws = sh.ws(slot).ok_or(Errno::ENOENT)?;
        let st = ws.st.lock();
        if st.get(idx).map(|r| r.kind()) != Some(KIND_DIR) {
            return Err(Errno::ENOTDIR);
        }
        for (n, c) in st.children(idx) {
            let k = st.get(c).map(|r| r.kind()).unwrap_or(KIND_FILE);
            entries.push((ino_of(ws.slot, c), ftype(k), n));
        }
        Ok(Arc::new(entries))
    }

    fn stable_root_attr(&self, req: &Request) -> FileAttr {
        let sh = &self.0;
        if let Some(ws) = sh.caller_ws(req) {
            let st = ws.st.lock();
            if let Some(r) = st.get(ROOT_IDX) {
                return sh.attr_of(VID_BIT, &r);
            }
        }
        sh.mk_attr(VID_BIT, KIND_DIR, 0o755, 0, 0, 0)
    }
}


// Per-op call counts and time (debug aid): `setfattr -n user.aivs.stats <mnt>` dumps and resets them.
const OP_NAMES: [&str; 24] = ["lookup", "getattr", "setattr", "readlink", "mknod", "mkdir", "unlink", "rmdir", "symlink", "rename", "link", "open", "read", "write", "flush", "fsync", "release", "opendir", "readdir", "releasedir", "access", "statfs", "setxattr", "create"];
static OP_STATS: [(AtomicU64, AtomicU64); 24] = [const { (AtomicU64::new(0), AtomicU64::new(0)) }; 24];
struct OpStat(usize, Instant);
impl OpStat {
    fn new(i: usize) -> Self { OpStat(i, Instant::now()) }
}
impl Drop for OpStat {
    fn drop(&mut self) {
        OP_STATS[self.0].0.fetch_add(1, Ordering::Relaxed);
        OP_STATS[self.0].1.fetch_add(self.1.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}
fn dump_op_stats() {
    for (i, n) in OP_NAMES.iter().enumerate() {
        let c = OP_STATS[i].0.swap(0, Ordering::Relaxed);
        let t = OP_STATS[i].1.swap(0, Ordering::Relaxed);
        if c > 0 { eprintln!("opstat {n:<10} {c:>8} calls {:>9.1} ms", t as f64 / 1e6); }
    }
}

impl Filesystem for AivsFs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let _ = config.set_max_write(1 << 20);
        let _ = config.set_max_readahead(1 << 20);
        let _ = config.add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS);
        let _ = config.add_capabilities(InitFlags::FUSE_CACHE_SYMLINKS);
        if self.0.opts.dir_cache != DirCache::Off {
            // With a cached directory listing, the kernel re-checks the directory's mtime at
            // each opendir (refreshing its attributes if they were invalidated) and drops the
            // listing if it changed. This closes the window where a listing being cached races
            // with an invalidation from the daemon.
            let _ = config.add_capabilities(InitFlags::FUSE_AUTO_INVAL_DATA);
        }
        let _ = config.set_max_background(256);
        let _ = config.set_congestion_threshold(192);
        if self.0.opts.writeback && config.add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE).is_err() {
            eprintln!("aivs: kernel refused writeback cache");
        }
        if self.0.opts.passthrough {
            if config.add_capabilities(InitFlags::FUSE_PASSTHROUGH).is_err() {
                eprintln!("aivs: kernel does not offer FUSE_PASSTHROUGH");
                self.0.passthrough_ok.store(false, Ordering::Relaxed);
            } else {
                let _ = config.set_max_stack_depth(1);
            }
        }
        Ok(())
    }

    fn destroy(&mut self) {
        self.0.drain();
        let _ = self.0.flush_all(true);
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let _g = OpStat::new(0);
        let sh = &self.0;
        let name = name.to_string_lossy();
        if parent.0 == MOUNT_ROOT {
            if !sh.opts.stable_name.is_empty() && name == sh.opts.stable_name {
                // The stable entry itself is the same inode for everyone (cached); its attributes
                // depend on the caller (never cached).
                return reply.entry_with_ttls(&ZERO, &sh.opts.ttl, &self.stable_root_attr(req), Generation(0));
                // (the root entry itself never diverges: it is the same inode for every caller)
            }
            let Some(ws) = sh.ws_by_name(&name) else { return reply.error(Errno::ENOENT) };
            let st = ws.st.lock();
            let r = st.get(ROOT_IDX).unwrap();
            return reply.entry(&sh.opts.ttl, &sh.attr_of(ino_of(ws.slot, ROOT_IDX), &r), Generation(0));
        }
        let (ws, s) = tryr!(reply, self.sel(req, parent.0));
        let mut st = ws.st.lock();
        let (dir, stable) = tryr!(reply, self.res(&mut st, s));
        let Some(c) = st.lookup_child(dir, &name) else {
            if stable.is_none() && !sh.opts.neg_ttl.is_zero() {
                // Negative entry (node id 0) cached for neg_ttl. Creation through this inode
                // replaces it in the kernel; through the stable path, inval_perws drops it.
                let mut a = sh.mk_attr(0, KIND_FILE, 0, 0, 0, 0);
                a.ino = INodeNo(0);
                return reply.entry_with_ttls(&ZERO, &sh.opts.neg_ttl, &a, Generation(0));
            }
            return reply.error(Errno::ENOENT);
        };
        sh.reply_entry(ws.slot, &mut st, stable, &name, c, reply);
    }

    fn getattr(&self, req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let _g = OpStat::new(1);
        let sh = &self.0;
        trace!("getattr ino={:#x} fh={fh:?} pid={}", ino.0, req.pid());
        if ino.0 == MOUNT_ROOT {
            return reply.attr(&Duration::from_secs(1), &sh.root_attr());
        }
        if ino.0 == VID_BIT {
            return reply.attr(&ZERO, &self.stable_root_attr(req));
        }
        let (ws, s) = tryr!(reply, self.sel(req, ino.0));
        let mut st = ws.st.lock();
        let (idx, stable) = tryr!(reply, self.res(&mut st, s));
        match st.get(idx) {
            Some(r) => reply.attr(if stable.is_some() { &ZERO } else { &sh.opts.ttl }, &sh.attr_of(ino.0, &r)),
            None => {
                // Unlinked but still open: answer from the handle.
                if let Some(h) = fh.and_then(|f| sh.handles.lock().get(&f.0).cloned()) {
                    let (len, ms, mns) = match &h.src {
                        Src::File(f) => match f.metadata() {
                            Ok(md) => (md.len(), md.mtime(), md.mtime_nsec() as u32),
                            Err(e) => return reply.error(errno(e)),
                        },
                        Src::Obj(o) => (match o { Obj::Loose(f) => f.metadata().map(|m| m.len()).unwrap_or(0), Obj::Packed { len, .. } => *len }, 0, 0),
                    };
                    return reply.attr(&sh.opts.ttl, &sh.mk_attr(ino.0, KIND_FILE, 0o644, len, ms, mns));
                }
                reply.error(Errno::ENOENT)
            }
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill: bool,
        reply: ReplyAttr,
    ) {
        let _g = OpStat::new(2);
        let sh = &self.0;
        trace!("setattr ino={:#x} mode={mode:?} size={size:?} mtime={mtime:?} ctime={_ctime:?} fh={_fh:?}", ino.0);
        if ino.0 == MOUNT_ROOT {
            return reply.attr(&Duration::from_secs(1), &sh.root_attr());
        }
        let (ws, s) = tryr!(reply, self.sel(req, ino.0));
        let mut st = ws.st.lock();
        let (idx, stable) = tryr!(reply, self.res(&mut st, s));
        if st.get(idx).is_none() {
            // Unlinked but still open (the kernel flushes cached times/size on close, and
            // ftruncate works on an unlinked fd): apply to the handle, never fail the close.
            drop(st);
            let h = _fh.and_then(|f| sh.handles.lock().get(&f.0).cloned());
            let mut len = 0;
            if let Some(h) = &h {
                if let Src::File(f) = &h.src {
                    if let Some(sz) = size {
                        tryr!(reply, f.set_len(sz).map_err(errno));
                    }
                    len = f.metadata().map(|m| m.len()).unwrap_or(0);
                } else if let Src::Obj(o) = &h.src {
                    len = match o { Obj::Loose(f) => f.metadata().map(|m| m.len()).unwrap_or(0), Obj::Packed { len, .. } => *len };
                }
            } else if size.is_some() {
                return reply.error(Errno::ENOENT);
            }
            let (ms, mns) = mtime.map(time_or_now).unwrap_or((0, 0));
            let perm = mode.map(|m| (m & 0o7777) as u16).unwrap_or(0o644);
            let mut a = sh.mk_attr(ino.0, KIND_FILE, perm, len, ms, mns);
            a.nlink = 0;
            return reply.attr(&ZERO, &a);
        }
        if let Some(sz) = size {
            let p = tryr!(reply, sh.copy_up(ws.slot, &mut st, idx, sz == 0).map_err(errno));
            tryr!(reply, OpenOptions::new().write(true).open(&p).and_then(|f| f.set_len(sz)).map_err(errno));
            if st.writers.get(&idx).copied().unwrap_or(0) == 0 {
                if let Some(Node { content: Content::Upper { path, generation }, .. }) = st.nodes.get(&idx) {
                    sh.enqueue(Job { ws: ws.clone(), idx, generation: *generation, path: path.clone(), ticket: 0 });
                }
            }
        }
        if size.is_some() || mode.is_some() || mtime.is_some() {
            st.mark_node(idx);
        }
        let n = st.materialize(idx).unwrap();
        if let Some(m) = mode {
            n.perm = (m & 0o7777) as u16;
        }
        if let Some(t) = mtime {
            let (s, ns) = time_or_now(t);
            n.mtime_s = s;
            n.mtime_ns = ns;
            if let Content::Upper { path, .. } = &n.content {
                let _ = set_file_mtime(path, s, ns);
            }
        }
        ws.dirty.store(true, Ordering::Relaxed);
        let r = st.get(idx).unwrap();
        reply.attr(if stable.is_some() { &ZERO } else { &sh.opts.ttl }, &sh.attr_of(ino.0, &r));
    }

    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        let _g = OpStat::new(3);
        let (ws, s) = tryr!(reply, self.sel(req, ino.0));
        let mut st = ws.st.lock();
        let (idx, _) = tryr!(reply, self.res(&mut st, s));
        match st.get(idx) {
            Some(NodeRef::Base(b, i)) => reply.data(b.node(i).target.as_deref().unwrap_or("").as_bytes()),
            Some(NodeRef::Own(Node { content: Content::Symlink(t), .. })) => reply.data(t.as_bytes()),
            _ => reply.error(Errno::EINVAL),
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let _g = OpStat::new(4);
        if mode & libc::S_IFMT as u32 != libc::S_IFREG as u32 {
            return reply.error(Errno::EPERM);
        }
        let sh = &self.0;
        let (ws, s) = tryr!(reply, self.sel(req, parent.0));
        let name = name.to_string_lossy();
        let mut st = ws.st.lock();
        let (dir, stable) = tryr!(reply, self.res(&mut st, s));
        if st.lookup_child(dir, &name).is_some() {
            return reply.error(Errno::EEXIST);
        }
        let (p, _f) = tryr!(reply, sh.new_upper(ws.slot, 0).map_err(errno));
        let now = now_ts();
        let idx = st.alloc(Node {
            nlink: 1,
            perm: (mode & !umask & 0o7777) as u16,
            mtime_s: now.0,
            mtime_ns: now.1,
            size: 0,
            content: Content::Upper { path: p.clone(), generation: 1 },
        });
        tryr!(reply, Shared::dir_insert(&mut st, dir, &name, idx));
        st.mark_name(dir, &name);
        ws.dirty.store(true, Ordering::Relaxed);
        sh.enqueue(Job { ws: ws.clone(), idx, generation: 1, path: p, ticket: 0 });
        sh.reply_created(ws.slot, st, stable, dir, &name, idx, reply);
    }

    fn mkdir(&self, req: &Request, parent: INodeNo, name: &OsStr, mode: u32, umask: u32, _owner: Owner, reply: ReplyEntry) {
        let _g = OpStat::new(5);
        let sh = &self.0;
        let name = name.to_string_lossy();
        if parent.0 == MOUNT_ROOT {
            let ws = tryr!(reply, sh.create_ws(&name).map_err(errno));
            tryr!(reply, sh.save_ws(&ws).map_err(errno));
            let st = ws.st.lock();
            let r = st.get(ROOT_IDX).unwrap();
            return reply.entry(&sh.opts.ttl, &sh.attr_of(ino_of(ws.slot, ROOT_IDX), &r), Generation(0));
        }
        let (ws, s) = tryr!(reply, self.sel(req, parent.0));
        let mut st = ws.st.lock();
        let (dir, stable) = tryr!(reply, self.res(&mut st, s));
        if st.lookup_child(dir, &name).is_some() {
            return reply.error(Errno::EEXIST);
        }
        let now = now_ts();
        let idx = st.alloc(Node {
            nlink: 1,
            perm: (mode & !umask & 0o7777) as u16,
            mtime_s: now.0,
            mtime_ns: now.1,
            size: 0,
            content: Content::Dir(BTreeMap::new()),
        });
        tryr!(reply, Shared::dir_insert(&mut st, dir, &name, idx));
        ws.dirty.store(true, Ordering::Relaxed);
        sh.reply_created(ws.slot, st, stable, dir, &name, idx, reply);
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _g = OpStat::new(6);
        let (ws, s) = tryr!(reply, self.sel(req, parent.0));
        let name = name.to_string_lossy();
        let mut st = ws.st.lock();
        let (dir, stable) = tryr!(reply, self.res(&mut st, s));
        let Some(c) = st.lookup_child(dir, &name) else { return reply.error(Errno::ENOENT) };
        if st.get(c).map(|r| r.kind()) == Some(KIND_DIR) {
            return reply.error(Errno::EISDIR);
        }
        st.mark_name(dir, &name);
        Shared::dir_remove(&mut st, dir, &name);
        Shared::drop_node(&mut st, c);
        ws.dirty.store(true, Ordering::Relaxed);
        drop(st);
        if stable.is_some() {
            self.0.inval_perws(ws.slot, dir, &name);
        }
        reply.ok();
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _g = OpStat::new(7);
        let sh = &self.0;
        let name = name.to_string_lossy();
        if parent.0 == MOUNT_ROOT {
            if name == sh.opts.stable_name {
                return reply.error(Errno::EBUSY);
            }
            // rmdir of a workspace root behaves like any rmdir: only an empty one goes away.
            // (Tools remove "empty" parent directories by trying rmdir and expecting ENOTEMPTY;
            // jj's checkout does that up to the workspace root.) Deleting a workspace with
            // contents is explicit: setxattr user.aivs.rmws on the mount root.
            let Some(ws) = sh.ws_by_name(&name) else { return reply.error(Errno::ENOENT) };
            if !ws.st.lock().children(ROOT_IDX).is_empty() {
                return reply.error(Errno::ENOTEMPTY);
            }
            tryr!(reply, sh.delete_ws(&name).map_err(errno));
            return reply.ok();
        }
        let (ws, s) = tryr!(reply, self.sel(req, parent.0));
        let mut st = ws.st.lock();
        let (dir, stable) = tryr!(reply, self.res(&mut st, s));
        let Some(c) = st.lookup_child(dir, &name) else { return reply.error(Errno::ENOENT) };
        if st.get(c).map(|r| r.kind()) != Some(KIND_DIR) {
            return reply.error(Errno::ENOTDIR);
        }
        if !st.children(c).is_empty() {
            return reply.error(Errno::ENOTEMPTY);
        }
        Shared::dir_remove(&mut st, dir, &name);
        Shared::drop_node(&mut st, c);
        st.vid_memo.clear();
        ws.dirty.store(true, Ordering::Relaxed);
        drop(st);
        if stable.is_some() {
            self.0.inval_perws(ws.slot, dir, &name);
        }
        reply.ok();
    }

    fn symlink(&self, req: &Request, parent: INodeNo, link_name: &OsStr, target: &Path, _owner: Owner, reply: ReplyEntry) {
        let _g = OpStat::new(8);
        let sh = &self.0;
        let (ws, s) = tryr!(reply, self.sel(req, parent.0));
        let name = link_name.to_string_lossy();
        let mut st = ws.st.lock();
        let (dir, stable) = tryr!(reply, self.res(&mut st, s));
        if st.lookup_child(dir, &name).is_some() {
            return reply.error(Errno::EEXIST);
        }
        let now = now_ts();
        let idx = st.alloc(Node {
            nlink: 1,
            perm: 0o777,
            mtime_s: now.0,
            mtime_ns: now.1,
            size: target.as_os_str().len() as u64,
            content: Content::Symlink(target.to_string_lossy().to_string()),
        });
        tryr!(reply, Shared::dir_insert(&mut st, dir, &name, idx));
        st.mark_name(dir, &name);
        ws.dirty.store(true, Ordering::Relaxed);
        sh.reply_created(ws.slot, st, stable, dir, &name, idx, reply);
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let _g = OpStat::new(9);
        if parent.0 == MOUNT_ROOT || newparent.0 == MOUNT_ROOT {
            return reply.error(Errno::EPERM);
        }
        let (ws, s1) = tryr!(reply, self.sel(req, parent.0));
        let (ws2, s2) = tryr!(reply, self.sel(req, newparent.0));
        if ws.slot != ws2.slot {
            return reply.error(Errno::EXDEV);
        }
        if flags.contains(RENAME_EXCHANGE) {
            return reply.error(Errno::EINVAL);
        }
        let name = name.to_string_lossy();
        let newname = newname.to_string_lossy();
        let mut st = ws.st.lock();
        let (dir, ostable) = tryr!(reply, self.res(&mut st, s1));
        let (ndir, nstable) = tryr!(reply, self.res(&mut st, s2));
        let Some(src) = st.lookup_child(dir, &name) else { return reply.error(Errno::ENOENT) };
        let src_kind = st.get(src).map(|r| r.kind()).unwrap_or(KIND_FILE);
        if let Some(dst) = st.lookup_child(ndir, &newname) {
            if dst == src {
                return reply.ok();
            }
            if flags.contains(RENAME_NOREPLACE) {
                return reply.error(Errno::EEXIST);
            }
            let dst_kind = st.get(dst).map(|r| r.kind()).unwrap_or(KIND_FILE);
            if dst_kind == KIND_DIR {
                if src_kind != KIND_DIR {
                    return reply.error(Errno::EISDIR);
                }
                if !st.children(dst).is_empty() {
                    return reply.error(Errno::ENOTEMPTY);
                }
            } else if src_kind == KIND_DIR {
                return reply.error(Errno::ENOTDIR);
            }
            Shared::dir_remove(&mut st, ndir, &newname);
            Shared::drop_node(&mut st, dst);
        }
        if src_kind == KIND_DIR {
            st.mark_tree(dir, &name);
        } else {
            st.mark_name(dir, &name);
        }
        Shared::dir_remove(&mut st, dir, &name);
        tryr!(reply, Shared::dir_insert(&mut st, ndir, &newname, src));
        if src_kind == KIND_DIR {
            st.mark_tree(ndir, &newname);
        } else {
            st.mark_name(ndir, &newname);
        }
        if src_kind == KIND_DIR {
            st.vid_memo.clear();
        }
        ws.dirty.store(true, Ordering::Relaxed);
        drop(st);
        if ostable.is_some() || nstable.is_some() {
            self.0.inval_perws(ws.slot, dir, &name);
            self.0.inval_perws(ws.slot, ndir, &newname);
        }
        reply.ok();
        // The kernel moved the old directory dentry (old vid) to the new name; under the stable
        // path the new name has its own vid, so make the kernel look it up again.
        if src_kind == KIND_DIR {
            if let Some(nv) = nstable {
                self.0.heal(nv, &newname);
            }
        }
    }

    fn link(&self, req: &Request, ino: INodeNo, newparent: INodeNo, newname: &OsStr, reply: ReplyEntry) {
        let _g = OpStat::new(10);
        // A hard link is the same node index under a second name. cargo uplifts every final
        // artifact with hard links on *every* build, and rustc's incremental cache uses them too.
        let sh = &self.0;
        let (ws, s) = tryr!(reply, self.sel(req, ino.0));
        let (ws2, s2) = tryr!(reply, self.sel(req, newparent.0));
        let newname = newname.to_string_lossy();
        if ws.slot != ws2.slot {
            // Across workspaces (e.g. pnpm linking from a store that lives in another top-level dir).
            let Sel::Idx(sidx) = s else { return reply.error(Errno::EPERM) };
            let _g = sh.gc_lock.read();
            let node = tryr!(reply, sh.cross_link(&ws, sidx));
            let mut st = ws2.st.lock();
            let (ndir, nstable) = tryr!(reply, self.res(&mut st, s2));
            if st.lookup_child(ndir, &newname).is_some() {
                return reply.error(Errno::EEXIST);
            }
            let idx = st.alloc(node);
            tryr!(reply, Shared::dir_insert(&mut st, ndir, &newname, idx));
            st.mark_name(ndir, &newname);
            ws2.dirty.store(true, Ordering::Relaxed);
            sh.stats.cross_links.fetch_add(1, Ordering::Relaxed);
            return sh.reply_created(ws2.slot, st, nstable, ndir, &newname, idx, reply);
        }
        let mut st = ws.st.lock();
        let (idx, _) = tryr!(reply, self.res(&mut st, s));
        let (ndir, nstable) = tryr!(reply, self.res(&mut st, s2));
        match st.get(idx).map(|r| r.kind()) {
            None => return reply.error(Errno::ENOENT),
            Some(KIND_DIR) => return reply.error(Errno::EPERM),
            _ => {}
        }
        if st.lookup_child(ndir, &newname).is_some() {
            return reply.error(Errno::EEXIST);
        }
        st.materialize(idx).unwrap().nlink += 1;
        tryr!(reply, Shared::dir_insert(&mut st, ndir, &newname, idx));
        st.mark_name(ndir, &newname);
        ws.dirty.store(true, Ordering::Relaxed);
        sh.reply_created(ws.slot, st, nstable, ndir, &newname, idx, reply);
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let _g = OpStat::new(11);
        let sh = &self.0;
        let (ws, s) = tryr!(reply, self.sel(req, ino.0));
        let writable = flags.0 & libc::O_ACCMODE != libc::O_RDONLY;
        let trunc = flags.0 & libc::O_TRUNC != 0;
        let mut st = ws.st.lock();
        let (idx, _) = tryr!(reply, self.res(&mut st, s));
        let mut mq = u64::MAX;
        let (src, path, fopen, pin) = if writable || trunc {
            // No default_permissions on this mount: enforce the owner write bit ourselves.
            let perm = match st.get(idx) {
                Some(NodeRef::Base(b, i)) => b.node(i).perm,
                Some(NodeRef::Own(n)) => n.perm,
                None => return reply.error(Errno::ENOENT),
            };
            if perm & 0o200 == 0 {
                return reply.error(Errno::EACCES);
            }
            let p = tryr!(reply, sh.copy_up(ws.slot, &mut st, idx, trunc).map_err(errno));
            let f = tryr!(reply, OpenOptions::new().read(true).write(true).open(&p).map_err(errno));
            *st.writers.entry(idx).or_insert(0) += 1;
            st.mark_node(idx);
            mq = st.dirty.queries;
            ws.dirty.store(true, Ordering::Relaxed);
            (Src::File(f), Some(p), FopenFlags::empty(), None)
        } else {
            let hash = match st.get(idx) {
                Some(NodeRef::Base(b, i)) => match (b.node(i).kind, b.node(i).hash) {
                    (KIND_FILE, Some(h)) => Ok(h),
                    _ => return reply.error(Errno::EISDIR),
                },
                Some(NodeRef::Own(n)) => match &n.content {
                    Content::Blob(h) => Ok(*h),
                    Content::Upper { path, .. } => Err(path.clone()),
                    _ => return reply.error(Errno::EISDIR),
                },
                None => return reply.error(Errno::ENOENT),
            };
            match hash {
                Ok(h) => {
                    let o = tryr!(reply, sh.store.open_obj(&h).map_err(errno));
                    let p = match &o {
                        Obj::Loose(_) => Some(sh.store.loose_path(&h)),
                        _ => None,
                    };
                    (Src::Obj(o), p, FopenFlags::FOPEN_KEEP_CACHE, Some(h))
                }
                Err(p) => (Src::File(tryr!(reply, File::open(&p).map_err(errno))), Some(p), FopenFlags::empty(), None),
            }
        };
        drop(st);
        let backing = match (&src, &path) {
            (Src::File(f), Some(p)) | (Src::Obj(Obj::Loose(f)), Some(p)) => {
                sh.backing_for(ws.slot, idx, p, f, &|f| reply.open_backing(f))
            }
            _ => None,
        };
        let marked = AtomicU64::new(mq);
        let fh = sh.register_handle(Handle { src, ws: ws.clone(), idx, writable: writable || trunc, _backing: backing.clone(), pin, marked });
        match backing {
            Some(b) => reply.opened_passthrough(FileHandle(fh), fopen, &b),
            None => reply.opened(FileHandle(fh), fopen),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let _g = OpStat::new(12);
        let Some(h) = self.0.handles.lock().get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
        let mut buf = vec![0u8; size as usize];
        let mut n = 0;
        while n < buf.len() {
            let r = match &h.src {
                Src::File(f) => f.read_at(&mut buf[n..], offset + n as u64),
                Src::Obj(o) => o.read_at(&mut buf[n..], offset + n as u64),
            };
            match r {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return reply.error(errno(e)),
            }
        }
        reply.data(&buf[..n]);
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _wf: WriteFlags,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let _g = OpStat::new(13);
        let Some(h) = self.0.handles.lock().get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
        let Src::File(f) = &h.src else { return reply.error(Errno::EBADF) };
        if !h.writable {
            return reply.error(Errno::EBADF);
        }
        tryr!(reply, f.write_all_at(data, offset).map_err(errno));
        // The node was marked dirty when opened; mark it again if a client has read the dirty
        // set since then (otherwise this write would be missed by its next incremental scan).
        let q = h.ws.dirty_queries.load(Ordering::SeqCst);
        if h.marked.load(Ordering::SeqCst) != q {
            let mut st = h.ws.st.lock();
            st.mark_node(h.idx);
            h.marked.store(st.dirty.queries, Ordering::SeqCst);
        }
        reply.written(data.len() as u32);
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lo: LockOwner, reply: ReplyEmpty) {
        let _g = OpStat::new(14);
        trace!("flush ino={:#x}", _ino.0);
        // Nothing to do on close(): the kernel still writes back dirty pages before sending
        // FLUSH, and ENOSYS makes it stop sending FLUSH at all (one round trip less per close).
        reply.error(Errno::ENOSYS);
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _ds: bool, reply: ReplyEmpty) {
        let _g = OpStat::new(15);
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lo: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let _g = OpStat::new(16);
        let sh = &self.0;
        let Some(h) = sh.handles.lock().remove(&fh.0) else { return reply.ok() };
        if h.writable {
            let mut st = h.ws.st.lock();
            let w = st.writers.entry(h.idx).or_insert(1);
            *w -= 1;
            if *w == 0 {
                st.writers.remove(&h.idx);
                if let Some(Node { content: Content::Upper { path, generation }, .. }) = st.nodes.get(&h.idx) {
                    // Return immediately; hash + dedup happens on the commit pool.
                    sh.enqueue(Job { ws: h.ws.clone(), idx: h.idx, generation: *generation, path: path.clone(), ticket: 0 });
                }
            }
        }
        reply.ok();
    }

    fn opendir(&self, req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let _g = OpStat::new(17);
        let sh = &self.0;
        if sh.opts.dir_cache == DirCache::Full {
            // The kernel stops sending OPENDIR and caches every listing (see DirCache::Full).
            return reply.error(Errno::ENOSYS);
        }
        let mut entries: Vec<(u64, FileType, String)> =
            vec![(ino.0, FileType::Directory, ".".into()), (ino.0, FileType::Directory, "..".into())];
        let mut flags = FopenFlags::empty();
        let h = if ino.0 == MOUNT_ROOT {
            if !sh.opts.stable_name.is_empty() {
                entries.push((VID_BIT, FileType::Directory, sh.opts.stable_name.clone()));
            }
            let t = sh.table.read();
            for (n, &s) in &t.by_name {
                entries.push((ino_of(s, ROOT_IDX), FileType::Directory, n.clone()));
            }
            DirH::Ready(Arc::new(entries))
        } else {
            let (ws, s) = tryr!(reply, self.sel(req, ino.0));
            let mut st = ws.st.lock();
            let (idx, stable) = tryr!(reply, self.res(&mut st, s));
            if st.get(idx).map(|r| r.kind()) != Some(KIND_DIR) {
                return reply.error(Errno::ENOTDIR);
            }
            match stable {
                None => {
                    drop(st);
                    if sh.opts.dir_cache == DirCache::PerWs {
                        // Kept across opens; the kernel drops it itself when it changes the
                        // directory through this inode, and the daemon invalidates it for
                        // changes made through the stable path (inval_perws) or by itself.
                        flags = FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE;
                    }
                    DirH::Lazy { ws: ws.clone(), idx, ino: ino.0, snap: Mutex::new(None) }
                }
                Some(pv) => {
                    for (n, c) in st.children(idx) {
                        let k = st.get(c).map(|r| r.kind()).unwrap_or(KIND_FILE);
                        let ino = if k == KIND_DIR { VID_BIT | sh.intern(pv, &n) } else { ino_of(ws.slot, c) };
                        entries.push((ino, ftype(k), n));
                    }
                    DirH::Ready(Arc::new(entries))
                }
            }
        };
        let fh = sh.next_fh.fetch_add(1, Ordering::Relaxed);
        sh.dir_snaps.lock().insert(fh, Arc::new(h));
        reply.opened(FileHandle(fh), flags);
    }

    fn readdir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let _g = OpStat::new(18);
        let sh = &self.0;
        let h = match sh.dir_snaps.lock().get(&fh.0).cloned() {
            Some(h) => h,
            // No OPENDIR (DirCache::Full): list by inode; the kernel reads a listing in chunks
            // (offset > 0), served from the listing taken at offset 0.
            None if fh.0 == 0 => {
                let mut memo = sh.dir_memo.lock();
                let l = match memo.get(&_ino.0) {
                    Some(l) if offset > 0 => l.clone(),
                    _ => {
                        let l = match self.list_by_ino(_ino.0) {
                            Ok(l) => l,
                            Err(e) => return reply.error(e),
                        };
                        if memo.len() > 4096 {
                            memo.clear();
                        }
                        memo.insert(_ino.0, l.clone());
                        l
                    }
                };
                drop(memo);
                let mut full = false;
                for (i, (ino, kind, name)) in l.iter().enumerate().skip(offset as usize) {
                    if reply.add(INodeNo(*ino), (i + 1) as u64, *kind, name) {
                        full = true;
                        break;
                    }
                }
                if !full {
                    sh.dir_memo.lock().remove(&_ino.0);
                }
                return reply.ok();
            }
            None => return reply.error(Errno::EBADF),
        };
        let snap = match &*h {
            DirH::Ready(l) => l.clone(),
            DirH::Lazy { ws, idx, ino, snap } => {
                let mut g = snap.lock();
                match &*g {
                    Some(l) if offset > 0 => l.clone(),
                    _ => {
                        let mut entries: Vec<(u64, FileType, String)> =
                            vec![(*ino, FileType::Directory, ".".into()), (*ino, FileType::Directory, "..".into())];
                        let st = ws.st.lock();
                        for (n, c) in st.children(*idx) {
                            let k = st.get(c).map(|r| r.kind()).unwrap_or(KIND_FILE);
                            entries.push((ino_of(ws.slot, c), ftype(k), n));
                        }
                        drop(st);
                        let l = Arc::new(entries);
                        *g = Some(l.clone());
                        l
                    }
                }
            }
        };
        for (i, (ino, kind, name)) in snap.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*ino), (i + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        let _g = OpStat::new(19);
        self.0.dir_snaps.lock().remove(&fh.0);
        reply.ok();
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        let _g = OpStat::new(20);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let _g = OpStat::new(21);
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(self.0.store.root.as_os_str().as_bytes()).unwrap();
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return reply.statfs(0, 0, 0, 0, 0, 4096, 255, 4096);
        }
        #[allow(clippy::unnecessary_cast)]
        reply.statfs(s.f_blocks as u64, s.f_bfree as u64, s.f_bavail as u64, s.f_files as u64, s.f_ffree as u64, s.f_bsize as u32, 255, s.f_frsize as u32);
    }

    fn setxattr(&self, req: &Request, ino: INodeNo, name: &OsStr, value: &[u8], _flags: i32, _pos: u32, reply: ReplyEmpty) {
        let _g = OpStat::new(22);
        let sh = &self.0;
        let name = name.to_string_lossy();
        let val = String::from_utf8_lossy(value).to_string();
        if ino.0 == MOUNT_ROOT {
            match name.as_ref() {
                "user.aivs.gc" => {
                    // Asynchronous (see gc_async); `jj aivs gc` waits through the control socket.
                    sh.gc_async(val.trim().parse::<f64>().unwrap_or(0.0));
                    return reply.ok();
                }
                "user.aivs.stats" => {
                    dump_op_stats();
                    return reply.ok();
                }
                "user.aivs.flush" => {
                    sh.drain();
                    tryr!(reply, sh.flush_all(true).map_err(errno));
                    return reply.ok();
                }
                "user.aivs.snapshot" => {
                    let mut it = val.split_whitespace();
                    let (Some(w), Some(b)) = (it.next(), it.next()) else { return reply.error(Errno::EINVAL) };
                    tryr!(reply, sh.snapshot(w, b, it.next()).map_err(errno));
                    return reply.ok();
                }
                "user.aivs.rmws" => {
                    tryr!(reply, sh.delete_ws(val.trim()).map_err(errno));
                    // Drop the kernel's cached entry for <mnt>/<ws> (asynchronously: the kernel
                    // holds the mount root's lock until this request is answered).
                    let _ = sh.inval_tx.send((MOUNT_ROOT, Some(val.trim().to_string()), None));
                    let _ = sh.inval_tx.send((MOUNT_ROOT, None, None));
                    return reply.ok();
                }
                "user.aivs.session" if sh.opts.dir_cache == DirCache::Full => {
                    // pid mode needs listings that the kernel does not cache (DirCache::Full).
                    return reply.error(Errno::EOPNOTSUPP);
                }
                "user.aivs.session" => {
                    let mut it = val.split_whitespace();
                    let (Some(p), Some(w)) = (it.next().and_then(|p| p.parse().ok()), it.next()) else {
                        return reply.error(Errno::EINVAL);
                    };
                    tryr!(reply, sh.register_session(p, w).map_err(errno));
                    return reply.ok();
                }
                _ => return reply.error(Errno::ENOTSUP),
            }
        }
        let (ws, s) = tryr!(reply, self.sel(req, ino.0));
        if let Sel::Idx(ROOT_IDX) = s {
            if name == "user.aivs.bind" {
                let base = tryr!(reply, sh.get_base(&val).map_err(errno));
                let mut st = ws.st.lock();
                st.bind(base);
                let names: Vec<String> = st.children(ROOT_IDX).into_iter().map(|(n, _)| n).collect();
                drop(st);
                // The root's entries changed without a kernel operation on it.
                sh.inval_dir(ws.slot, ROOT_IDX, &names);
                // Persist right away: the header names the base (used when releasing the workspace).
                ws.dirty.store(true, Ordering::Relaxed);
                tryr!(reply, sh.save_ws(&ws).map_err(errno));
                return reply.ok();
            }
        }
        reply.error(Errno::ENOTSUP)
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let _g = OpStat::new(23);
        let sh = &self.0;
        let (ws, s) = tryr!(reply, self.sel(req, parent.0));
        let name = name.to_string_lossy();
        let mut st = ws.st.lock();
        let (dir, stable) = tryr!(reply, self.res(&mut st, s));
        if st.lookup_child(dir, &name).is_some() {
            return reply.error(Errno::EEXIST);
        }
        let (p, f) = tryr!(reply, sh.new_upper(ws.slot, 0).map_err(errno));
        let now = now_ts();
        let idx = st.alloc(Node {
            nlink: 1,
            perm: (mode & !umask & 0o7777) as u16,
            mtime_s: now.0,
            mtime_ns: now.1,
            size: 0,
            content: Content::Upper { path: p.clone(), generation: 1 },
        });
        tryr!(reply, Shared::dir_insert(&mut st, dir, &name, idx));
        st.mark_name(dir, &name);
        let mq = st.dirty.queries;
        st.writers.insert(idx, 1);
        ws.dirty.store(true, Ordering::Relaxed);
        let attr = sh.attr_of(ino_of(ws.slot, idx), &st.get(idx).unwrap());
        drop(st);
        if stable.is_some() {
            sh.inval_perws(ws.slot, dir, &name);
        }
        // Under the stable path a file dentry must be revalidated on every walk (TTL 0).
        let ttl = if stable.is_some() { ZERO } else { sh.opts.ttl };
        let backing = sh.backing_for(ws.slot, idx, &p, &f, &|f| reply.open_backing(f));
        let marked = AtomicU64::new(mq);
        let fh = sh.register_handle(Handle { src: Src::File(f), ws: ws.clone(), idx, writable: true, _backing: backing.clone(), pin: None, marked });
        match backing {
            Some(b) => reply.created_passthrough(&ttl, &attr, Generation(0), FileHandle(fh), FopenFlags::empty(), &b),
            None => reply.created(&ttl, &attr, Generation(0), FileHandle(fh), FopenFlags::empty()),
        }
    }
}

pub fn mount(home: &Path, mnt: &Path, opts: Opts) -> io::Result<()> {
    let sh = Shared::new(home, opts.clone())?;
    let mut cfg = Config::default();
    // No DefaultPermissions: the kernel would otherwise fetch attributes for every path component
    // (stable-path directories have attribute TTL 0). Single-user mount; open() checks write bits.
    #[cfg(target_os = "linux")]
    {
        cfg.mount_options = vec![MountOption::FSName("aivs".into()), MountOption::Subtype("aivs".into()), MountOption::NoAtime];
        cfg.n_threads = Some(opts.threads.max(1));
        cfg.clone_fd = opts.threads > 1;
    }
    // macFUSE: no subtype; no AppleDouble `._*` files or `.DS_Store` writes from Finder, not
    // shown in Finder's sidebar. fuser serves a macFUSE session from one thread only.
    #[cfg(target_os = "macos")]
    let session = {
        let _ = opts.threads; // --threads has no effect here
        cfg.n_threads = Some(1);
        let mut o = vec!["fsname=aivs", "noatime", "volname=aivs", "noappledouble", "nobrowse"].into_iter().map(String::from).collect::<Vec<_>>();
        // Extra macFUSE mount options, comma-separated.
        if let Ok(extra) = std::env::var("AIVS_MACFUSE_OPTS") {
            o.extend(extra.split(',').filter(|x| !x.is_empty()).map(String::from));
        }
        let fd = macfuse::mount(mnt, &o)?;
        Session::from_fd(AivsFs(sh.clone()), fd, SessionACL::Owner, cfg)?
    };
    #[cfg(not(target_os = "macos"))]
    let session = Session::new(AivsFs(sh.clone()), mnt, &cfg)?;
    let _ = sh.notifier.set(session.notifier());
    crate::ctl::serve(&sh)?;
    let r = session.run();
    crate::ctl::cleanup(&sh.home);
    r
}

/// macFUSE 5's libfuse has `fuse_mount_compat25` (what fuser's own mount calls) only as a stub
/// that returns -1. Mount with `fuse_mount` instead and give fuser the device fd. Only the
/// kernel-extension backend has one (`/dev/macfuseN`); FSKit mounts have no fd (-1).
/// Untested: the kernel extension was not loaded on the machine this was written on.
#[cfg(target_os = "macos")]
mod macfuse {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    #[repr(C)]
    struct FuseArgs {
        argc: c_int,
        argv: *mut *mut c_char,
        allocated: c_int,
    }

    unsafe extern "C" {
        fn fuse_mount(mountpoint: *const c_char, args: *mut FuseArgs) -> *mut c_void;
        fn fuse_chan_fd(ch: *mut c_void) -> c_int;
    }

    pub fn mount(mnt: &Path, opts: &[String]) -> io::Result<OwnedFd> {
        let mp = CString::new(mnt.as_os_str().as_bytes()).map_err(io::Error::other)?;
        let mut owned: Vec<CString> = vec![CString::new("aivs").unwrap()];
        for o in opts {
            owned.push(CString::new("-o").unwrap());
            owned.push(CString::new(o.as_str()).map_err(io::Error::other)?);
        }
        let mut argv: Vec<*mut c_char> = owned.iter().map(|c| c.as_ptr() as *mut c_char).collect();
        let mut args = FuseArgs { argc: argv.len() as c_int, argv: argv.as_mut_ptr(), allocated: 0 };
        // SAFETY: valid C strings that outlive the call; libfuse copies what it keeps. The channel
        // is never freed: its fd is handed to fuser for the life of the process.
        let ch = unsafe { fuse_mount(mp.as_ptr(), &mut args) };
        let fd = if ch.is_null() { -1 } else { unsafe { fuse_chan_fd(ch) } };
        if fd < 0 {
            return Err(io::Error::other(
                "macFUSE could not mount (no FUSE device). aivs needs macFUSE's kernel extension (its FSKit \
                 backend has no device fd): allow it in System Settings > Privacy & Security (Apple Silicon: \
                 first enable Reduced Security in Recovery) and reboot, or use the reflink backend",
            ));
        }
        // SAFETY: an fd owned by the leaked channel, now owned by the session.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

/// Used by tests: whether `ino` encodes a workspace-local own node.
#[allow(dead_code)]
pub fn is_own(ino: u64) -> bool {
    split(ino).map(|(_, i)| i >= OWN_START).unwrap_or(false)
}
