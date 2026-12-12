//! FUSE overlay: one mount, every workspace is a top-level directory.
//!
//!   <mnt>/<ws>/...   = base manifest (shared) + per-workspace overridden nodes
//!
//! Reads of unmodified files are served from the CAS blob (kernel page cache kept across opens).
//! Writes go to a per-node upper temp file; when the last writable handle is released the file
//! is hashed *asynchronously* on a thread pool and either linked into the store or, if the
//! content already exists, dropped in favour of the existing blob. Until then it is served
//! from the upper file. Path metadata (mode, mtime, size) lives in the node, independent of the
//! shared blob, so cargo's mtime fingerprints are preserved per workspace.

use crate::base::{Base, KIND_DIR, KIND_FILE, KIND_SYMLINK};
use crate::store::{Hash, Store};
use crate::ws::{now_ts, Content, Node, NodeRef, WsState, OWN_START, ROOT_IDX};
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
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MOUNT_ROOT: u64 = 1;
const IDX_BITS: u64 = 40;
const IDX_MASK: u64 = (1 << IDX_BITS) - 1;

#[derive(Clone, Debug)]
pub struct Opts {
    pub ttl: Duration,
    pub threads: usize,
    pub hash_threads: usize,
    pub passthrough: bool,
    pub writeback: bool,
}

pub struct Ws {
    pub slot: usize,
    pub st: Mutex<WsState>,
    pub dirty: AtomicBool,
}

#[derive(Default)]
struct Table {
    slots: Vec<Option<Arc<Ws>>>,
    by_name: BTreeMap<String, usize>,
}

struct Handle {
    file: File,
    ws: Arc<Ws>,
    idx: u64,
    writable: bool,
    _backing: Option<Arc<BackingId>>,
}

struct Job {
    ws: Arc<Ws>,
    idx: u64,
    generation: u64,
    path: PathBuf,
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
}

pub struct Shared {
    pub home: PathBuf,
    pub store: Store,
    bases: Mutex<HashMap<String, Arc<Base>>>,
    table: RwLock<Table>,
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    dir_snaps: Mutex<HashMap<u64, Arc<Vec<(u64, FileType, String)>>>>,
    backing: Mutex<HashMap<(usize, u64), (PathBuf, Weak<BackingId>)>>,
    next_fh: AtomicU64,
    gc_lock: RwLock<()>,
    pub opts: Opts,
    passthrough_ok: AtomicBool,
    uid: u32,
    gid: u32,
    commit_tx: Sender<Job>,
    pub stats: Stats,
    pending: AtomicU64,
}

pub struct AivsFs(pub Arc<Shared>);

fn ino_of(slot: usize, idx: u64) -> u64 {
    ((slot as u64 + 1) << IDX_BITS) | idx
}

fn split(ino: u64) -> Option<(usize, u64)> {
    let hi = ino >> IDX_BITS;
    if hi == 0 { None } else { Some(((hi - 1) as usize, ino & IDX_MASK)) }
}

fn ts(s: i64, ns: u32) -> SystemTime {
    if s >= 0 {
        UNIX_EPOCH + Duration::new(s as u64, ns)
    } else {
        UNIX_EPOCH
    }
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
    let times = [
        libc::timespec { tv_sec: s, tv_nsec: ns as i64 },
        libc::timespec { tv_sec: s, tv_nsec: ns as i64 },
    ];
    let r = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

impl Shared {
    pub fn new(home: &Path, opts: Opts) -> io::Result<Arc<Shared>> {
        let store = Store::open(&home.join("store"))?;
        fs::create_dir_all(home.join("ws"))?;
        fs::create_dir_all(home.join("bases"))?;
        let (tx, rx) = crossbeam_channel::unbounded::<Job>();
        let sh = Arc::new(Shared {
            home: home.to_path_buf(),
            store,
            bases: Mutex::new(HashMap::new()),
            table: RwLock::new(Table::default()),
            handles: Mutex::new(HashMap::new()),
            dir_snaps: Mutex::new(HashMap::new()),
            backing: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            gc_lock: RwLock::new(()),
            passthrough_ok: AtomicBool::new(opts.passthrough),
            opts,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            commit_tx: tx,
            stats: Stats::default(),
            pending: AtomicU64::new(0),
        });
        sh.load_workspaces()?;
        for _ in 0..sh.opts.hash_threads.max(1) {
            let w = Arc::downgrade(&sh);
            let rx: Receiver<Job> = rx.clone();
            std::thread::spawn(move || {
                while let Ok(job) = rx.recv() {
                    let Some(sh) = w.upgrade() else { break };
                    sh.commit(job);
                    sh.pending.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }
        let w = Arc::downgrade(&sh);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            let Some(sh) = w.upgrade() else { break };
            let _ = sh.flush_all(false);
        });
        Ok(sh)
    }

    pub fn get_base(&self, name: &str) -> io::Result<Arc<Base>> {
        let mut b = self.bases.lock();
        if let Some(x) = b.get(name) {
            return Ok(x.clone());
        }
        let base = Arc::new(Base::load(&self.home.join("bases").join(format!("{name}.json")))?);
        b.insert(name.to_string(), base.clone());
        Ok(base)
    }

    fn load_workspaces(self: &Arc<Self>) -> io::Result<()> {
        let mut names = vec![];
        for e in fs::read_dir(self.home.join("ws"))? {
            let p = e?.path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") {
                names.push(p);
            }
        }
        names.sort();
        let mut t = self.table.write();
        for p in names {
            let st = WsState::load(&p, &mut |b| self.get_base(b))?;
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
            let ws = Arc::new(Ws { slot, st: Mutex::new(st), dirty: AtomicBool::new(false) });
            let name = ws.st.lock().name.clone();
            t.by_name.insert(name, slot);
            t.slots.push(Some(ws.clone()));
            for (idx, path) in uppers {
                self.enqueue(Job { ws: ws.clone(), idx, generation: 0, path });
            }
        }
        Ok(())
    }

    fn ws_path(&self, name: &str) -> PathBuf {
        self.home.join("ws").join(format!("{name}.json"))
    }

    pub fn flush_all(&self, force: bool) -> io::Result<()> {
        let wss: Vec<Arc<Ws>> = self.table.read().slots.iter().flatten().cloned().collect();
        for ws in wss {
            if force || ws.dirty.swap(false, Ordering::SeqCst) {
                let st = ws.st.lock();
                if !st.deleted {
                    st.save(&self.ws_path(&st.name))?;
                }
            }
        }
        let s = &self.stats;
        let j = serde_json::json!({
            "commits": s.commits.load(Ordering::Relaxed),
            "dedup_hits": s.dedup_hits.load(Ordering::Relaxed),
            "dedup_bytes": s.dedup_bytes.load(Ordering::Relaxed),
            "new_blobs": s.new_blobs.load(Ordering::Relaxed),
            "new_bytes": s.new_bytes.load(Ordering::Relaxed),
            "copy_ups": s.copy_ups.load(Ordering::Relaxed),
            "copy_up_bytes": s.copy_up_bytes.load(Ordering::Relaxed),
            "passthrough_enabled": self.passthrough_ok.load(Ordering::Relaxed),
            "passthrough_opens": s.passthrough_opens.load(Ordering::Relaxed),
            "passthrough_fail": s.passthrough_fail.load(Ordering::Relaxed),
            "pending_commits": self.pending.load(Ordering::Relaxed),
        });
        fs::write(self.home.join("daemon-stats.json"), serde_json::to_vec_pretty(&j).unwrap())?;
        Ok(())
    }

    fn ws(&self, slot: usize) -> Option<Arc<Ws>> {
        self.table.read().slots.get(slot).cloned().flatten()
    }

    fn enqueue(&self, job: Job) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        let _ = self.commit_tx.send(job);
    }

    /// Wait until all queued commits are done (used before verify/gc).
    pub fn drain(&self) {
        while self.pending.load(Ordering::SeqCst) > 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Hash an upper file and turn it into a blob reference (or drop it on dedup hit).
    fn commit(&self, job: Job) {
        let Ok((hash, _len)) = Store::hash_file(&job.path) else { return };
        let _g = self.gc_lock.read();
        let mut st = job.ws.st.lock();
        if st.deleted {
            let _ = fs::remove_file(&job.path);
            return;
        }
        if st.writers.get(&job.idx).copied().unwrap_or(0) > 0 {
            return;
        }
        let Some(n) = st.nodes.get_mut(&job.idx) else {
            let _ = fs::remove_file(&job.path);
            return;
        };
        match &n.content {
            Content::Upper { path, generation } if *path == job.path && (*generation == job.generation || job.generation == 0) => {}
            _ => return, // stale: file was reopened for writing / replaced
        }
        let Ok(md) = fs::metadata(&job.path) else { return };
        let size = md.len();
        match self.store.adopt(&job.path, &hash) {
            Ok(created) => {
                self.stats.commits.fetch_add(1, Ordering::Relaxed);
                if created {
                    self.stats.new_blobs.fetch_add(1, Ordering::Relaxed);
                    self.stats.new_bytes.fetch_add(size, Ordering::Relaxed);
                } else {
                    self.stats.dedup_hits.fetch_add(1, Ordering::Relaxed);
                    self.stats.dedup_bytes.fetch_add(size, Ordering::Relaxed);
                }
                n.content = Content::Blob(hash);
                n.size = size;
                n.mtime_s = md.mtime();
                n.mtime_ns = md.mtime_nsec() as u32;
                job.ws.dirty.store(true, Ordering::Relaxed);
            }
            Err(e) => eprintln!("aivs: commit failed for {:?}: {e}", job.path),
        }
    }

    /// Mark-and-sweep: every blob not referenced by any base or any workspace node is deleted.
    pub fn gc(&self) -> io::Result<(u64, u64)> {
        self.drain();
        let _g = self.gc_lock.write();
        let mut live: HashSet<Hash> = HashSet::new();
        for e in fs::read_dir(self.home.join("bases"))? {
            let p = e?.path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") {
                let name = p.file_stem().unwrap().to_string_lossy().to_string();
                let b = self.get_base(&name)?;
                live.extend(b.all_hashes().copied());
            }
        }
        for ws in self.table.read().slots.iter().flatten() {
            let st = ws.st.lock();
            live.extend(st.own_blobs().copied());
        }
        self.store.sweep(&live)
    }

    fn attr_base(&self, ino: u64, b: &Base, i: u32) -> FileAttr {
        let n = b.node(i);
        self.mk_attr(ino, n.kind, n.perm, n.size, n.mtime_s, n.mtime_ns)
    }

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

    fn attr_of(&self, slot: usize, idx: u64, r: &NodeRef) -> FileAttr {
        let ino = ino_of(slot, idx);
        match r {
            NodeRef::Base(b, i) => self.attr_base(ino, b, *i),
            NodeRef::Own(n) => {
                if let Content::Upper { path, .. } = &n.content {
                    if let Ok(md) = fs::metadata(path) {
                        let mut a = self.mk_attr(ino, KIND_FILE, n.perm, md.len(), md.mtime(), md.mtime_nsec() as u32);
                        a.nlink = n.nlink;
                        return a;
                    }
                }
                let mut a = self.mk_attr(ino, n.kind(), n.perm, n.size, n.mtime_s, n.mtime_ns);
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
                Ok(())
            }
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn dir_remove(st: &mut WsState, dir: u64, name: &str) -> Option<u64> {
        Self::touch_dir(st, dir);
        match st.materialize(dir).map(|n| &mut n.content) {
            Some(Content::Dir(m)) => m.remove(name),
            _ => None,
        }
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
    }

    fn new_upper(&self, slot: usize, idx_hint: u64) -> io::Result<(PathBuf, File)> {
        let p = self.store.new_tmp_path(&format!("w{slot}-{idx_hint}"));
        let f = OpenOptions::new().read(true).write(true).create_new(true).mode(0o644).open(&p)?;
        Ok((p, f))
    }

    /// Ensure the node is an upper file (copy-up from its blob unless truncating) and return its path.
    fn copy_up(&self, slot: usize, st: &mut WsState, idx: u64, truncate: bool) -> io::Result<PathBuf> {
        let blob_path = match &st.materialize(idx).ok_or(io::Error::from_raw_os_error(libc::ENOENT))?.content {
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
            Content::Blob(h) => self.store.blob_path(h),
            Content::Dir(_) => return Err(io::Error::from_raw_os_error(libc::EISDIR)),
            Content::Symlink(_) => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        };
        let (p, f) = self.new_upper(slot, idx)?;
        if !truncate {
            let mut src = File::open(&blob_path)?;
            let mut dst = f;
            let n = io::copy(&mut src, &mut dst)?;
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
                if p == path {
                    return Some(b);
                }
                // Inode already has a different backing file attached; fall back.
                return None;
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
        let mut t = self.table.write();
        if t.by_name.contains_key(name) {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let slot = t.slots.len();
        let st = WsState::new(name);
        let ws = Arc::new(Ws { slot, st: Mutex::new(st), dirty: AtomicBool::new(true) });
        t.by_name.insert(name.to_string(), slot);
        t.slots.push(Some(ws.clone()));
        Ok(ws)
    }

    fn delete_ws(&self, name: &str) -> io::Result<()> {
        let ws = {
            let mut t = self.table.write();
            let slot = t.by_name.remove(name).ok_or(io::Error::from_raw_os_error(libc::ENOENT))?;
            t.slots[slot].take().unwrap()
        };
        let mut st = ws.st.lock();
        st.deleted = true;
        for n in st.nodes.values() {
            if let Content::Upper { path, .. } = &n.content {
                let _ = fs::remove_file(path);
            }
        }
        st.nodes.clear();
        let _ = fs::remove_file(self.ws_path(name));
        Ok(())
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
    fn ws_of(&self, ino: u64) -> Result<(Arc<Ws>, u64), Errno> {
        let (slot, idx) = split(ino).ok_or(Errno::EPERM)?;
        Ok((self.0.ws(slot).ok_or(Errno::ENOENT)?, idx))
    }
}

impl Filesystem for AivsFs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let _ = config.set_max_write(1 << 20);
        let _ = config.set_max_readahead(1 << 20);
        let _ = config.add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS);
        let _ = config.add_capabilities(InitFlags::FUSE_CACHE_SYMLINKS);
        let _ = config.set_max_background(256);
        let _ = config.set_congestion_threshold(192);
        if self.0.opts.writeback {
            if config.add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE).is_err() {
                eprintln!("aivs: kernel refused writeback cache");
            }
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

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let sh = &self.0;
        let name = name.to_string_lossy();
        if parent.0 == MOUNT_ROOT {
            let slot = sh.table.read().by_name.get(name.as_ref()).copied();
            let Some(slot) = slot else { return reply.error(Errno::ENOENT) };
            let ws = sh.ws(slot).unwrap();
            let st = ws.st.lock();
            let r = st.get(ROOT_IDX).unwrap();
            return reply.entry(&sh.opts.ttl, &sh.attr_of(slot, ROOT_IDX, &r), Generation(0));
        }
        let (ws, dir) = tryr!(reply, self.ws_of(parent.0));
        let st = ws.st.lock();
        let Some(c) = st.lookup_child(dir, &name) else { return reply.error(Errno::ENOENT) };
        let r = st.get(c).unwrap();
        reply.entry(&sh.opts.ttl, &sh.attr_of(ws.slot, c, &r), Generation(0));
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let sh = &self.0;
        if ino.0 == MOUNT_ROOT {
            return reply.attr(&Duration::from_secs(1), &sh.root_attr());
        }
        let (ws, idx) = tryr!(reply, self.ws_of(ino.0));
        let st = ws.st.lock();
        match st.get(idx) {
            Some(r) => reply.attr(&sh.opts.ttl, &sh.attr_of(ws.slot, idx, &r)),
            None => {
                // Unlinked but still open: answer from the handle.
                if let Some(h) = fh.and_then(|f| sh.handles.lock().get(&f.0).cloned()) {
                    if let Ok(md) = h.file.metadata() {
                        return reply.attr(
                            &sh.opts.ttl,
                            &sh.mk_attr(ino.0, KIND_FILE, 0o644, md.len(), md.mtime(), md.mtime_nsec() as u32),
                        );
                    }
                }
                reply.error(Errno::ENOENT)
            }
        }
    }

    fn setattr(
        &self,
        _req: &Request,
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
        let sh = &self.0;
        if ino.0 == MOUNT_ROOT {
            return reply.attr(&Duration::from_secs(1), &sh.root_attr());
        }
        let (ws, idx) = tryr!(reply, self.ws_of(ino.0));
        let mut st = ws.st.lock();
        if st.get(idx).is_none() {
            return reply.error(Errno::ENOENT);
        }
        if let Some(sz) = size {
            let p = tryr!(reply, sh.copy_up(ws.slot, &mut st, idx, sz == 0).map_err(errno));
            tryr!(reply, OpenOptions::new().write(true).open(&p).and_then(|f| f.set_len(sz)).map_err(errno));
            if st.writers.get(&idx).copied().unwrap_or(0) == 0 {
                if let Some(Node { content: Content::Upper { path, generation }, .. }) = st.nodes.get(&idx) {
                    sh.enqueue(Job { ws: ws.clone(), idx, generation: *generation, path: path.clone() });
                }
            }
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
        reply.attr(&sh.opts.ttl, &sh.attr_of(ws.slot, idx, &r));
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let (ws, idx) = tryr!(reply, self.ws_of(ino.0));
        let st = ws.st.lock();
        match st.get(idx) {
            Some(NodeRef::Base(b, i)) => reply.data(b.node(i).target.as_deref().unwrap_or("").as_bytes()),
            Some(NodeRef::Own(Node { content: Content::Symlink(t), .. })) => reply.data(t.as_bytes()),
            _ => reply.error(Errno::EINVAL),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        if mode & libc::S_IFMT != libc::S_IFREG {
            return reply.error(Errno::EPERM);
        }
        let sh = &self.0;
        let (ws, dir) = tryr!(reply, self.ws_of(parent.0));
        let name = name.to_string_lossy();
        let mut st = ws.st.lock();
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
        ws.dirty.store(true, Ordering::Relaxed);
        sh.enqueue(Job { ws: ws.clone(), idx, generation: 1, path: p });
        let r = st.get(idx).unwrap();
        reply.entry(&sh.opts.ttl, &sh.attr_of(ws.slot, idx, &r), Generation(0));
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let sh = &self.0;
        let name = name.to_string_lossy();
        if parent.0 == MOUNT_ROOT {
            let ws = tryr!(reply, sh.create_ws(&name).map_err(errno));
            let st = ws.st.lock();
            let _ = st.save(&sh.ws_path(&name));
            let r = st.get(ROOT_IDX).unwrap();
            return reply.entry(&sh.opts.ttl, &sh.attr_of(ws.slot, ROOT_IDX, &r), Generation(0));
        }
        let (ws, dir) = tryr!(reply, self.ws_of(parent.0));
        let mut st = ws.st.lock();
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
        let r = st.get(idx).unwrap();
        reply.entry(&sh.opts.ttl, &sh.attr_of(ws.slot, idx, &r), Generation(0));
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (ws, dir) = tryr!(reply, self.ws_of(parent.0));
        let name = name.to_string_lossy();
        let mut st = ws.st.lock();
        let Some(c) = st.lookup_child(dir, &name) else { return reply.error(Errno::ENOENT) };
        if st.get(c).map(|r| r.kind()) == Some(KIND_DIR) {
            return reply.error(Errno::EISDIR);
        }
        Shared::dir_remove(&mut st, dir, &name);
        Shared::drop_node(&mut st, c);
        ws.dirty.store(true, Ordering::Relaxed);
        reply.ok();
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let sh = &self.0;
        let name = name.to_string_lossy();
        if parent.0 == MOUNT_ROOT {
            // Removing a top-level directory deletes the whole workspace.
            tryr!(reply, sh.delete_ws(&name).map_err(errno));
            return reply.ok();
        }
        let (ws, dir) = tryr!(reply, self.ws_of(parent.0));
        let mut st = ws.st.lock();
        let Some(c) = st.lookup_child(dir, &name) else { return reply.error(Errno::ENOENT) };
        if st.get(c).map(|r| r.kind()) != Some(KIND_DIR) {
            return reply.error(Errno::ENOTDIR);
        }
        if !st.children(c).is_empty() {
            return reply.error(Errno::ENOTEMPTY);
        }
        Shared::dir_remove(&mut st, dir, &name);
        Shared::drop_node(&mut st, c);
        ws.dirty.store(true, Ordering::Relaxed);
        reply.ok();
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let sh = &self.0;
        let (ws, dir) = tryr!(reply, self.ws_of(parent.0));
        let name = link_name.to_string_lossy();
        let mut st = ws.st.lock();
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
        ws.dirty.store(true, Ordering::Relaxed);
        let r = st.get(idx).unwrap();
        reply.entry(&sh.opts.ttl, &sh.attr_of(ws.slot, idx, &r), Generation(0));
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if parent.0 == MOUNT_ROOT || newparent.0 == MOUNT_ROOT {
            return reply.error(Errno::EPERM);
        }
        let (ws, dir) = tryr!(reply, self.ws_of(parent.0));
        let (ws2, ndir) = tryr!(reply, self.ws_of(newparent.0));
        if ws.slot != ws2.slot {
            return reply.error(Errno::EXDEV);
        }
        if flags.contains(RenameFlags::RENAME_EXCHANGE) {
            return reply.error(Errno::EINVAL);
        }
        let name = name.to_string_lossy();
        let newname = newname.to_string_lossy();
        let mut st = ws.st.lock();
        let Some(src) = st.lookup_child(dir, &name) else { return reply.error(Errno::ENOENT) };
        let src_kind = st.get(src).map(|r| r.kind()).unwrap_or(KIND_FILE);
        if let Some(dst) = st.lookup_child(ndir, &newname) {
            if dst == src {
                return reply.ok();
            }
            if flags.contains(RenameFlags::RENAME_NOREPLACE) {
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
        Shared::dir_remove(&mut st, dir, &name);
        tryr!(reply, Shared::dir_insert(&mut st, ndir, &newname, src));
        ws.dirty.store(true, Ordering::Relaxed);
        reply.ok();
    }

    fn link(&self, _req: &Request, ino: INodeNo, newparent: INodeNo, newname: &OsStr, reply: ReplyEntry) {
        // A hard link is the same node index under a second name. cargo uplifts every final
        // artifact with hard links on *every* build, and rustc's incremental cache uses them too.
        let sh = &self.0;
        let (ws, idx) = tryr!(reply, self.ws_of(ino.0));
        let (ws2, ndir) = tryr!(reply, self.ws_of(newparent.0));
        if ws.slot != ws2.slot {
            return reply.error(Errno::EXDEV);
        }
        let newname = newname.to_string_lossy();
        let mut st = ws.st.lock();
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
        ws.dirty.store(true, Ordering::Relaxed);
        let r = st.get(idx).unwrap();
        reply.entry(&sh.opts.ttl, &sh.attr_of(ws.slot, idx, &r), Generation(0));
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let sh = &self.0;
        let (ws, idx) = tryr!(reply, self.ws_of(ino.0));
        let writable = flags.0 & libc::O_ACCMODE != libc::O_RDONLY;
        let trunc = flags.0 & libc::O_TRUNC != 0;
        let mut st = ws.st.lock();
        let (path, file, fopen) = if writable || trunc {
            let p = tryr!(reply, sh.copy_up(ws.slot, &mut st, idx, trunc).map_err(errno));
            let f = tryr!(reply, OpenOptions::new().read(true).write(true).open(&p).map_err(errno));
            *st.writers.entry(idx).or_insert(0) += 1;
            ws.dirty.store(true, Ordering::Relaxed);
            (p, f, FopenFlags::empty())
        } else {
            let (p, keep) = match st.get(idx) {
                Some(NodeRef::Base(b, i)) => match b.hashes[i as usize] {
                    Some(h) => (sh.store.blob_path(&h), true),
                    None => return reply.error(Errno::EISDIR),
                },
                Some(NodeRef::Own(n)) => match &n.content {
                    Content::Blob(h) => (sh.store.blob_path(h), true),
                    Content::Upper { path, .. } => (path.clone(), false),
                    _ => return reply.error(Errno::EISDIR),
                },
                None => return reply.error(Errno::ENOENT),
            };
            let f = tryr!(reply, File::open(&p).map_err(errno));
            (p, f, if keep { FopenFlags::FOPEN_KEEP_CACHE } else { FopenFlags::empty() })
        };
        drop(st);
        let backing = sh.backing_for(ws.slot, idx, &path, &file, &|f| reply.open_backing(f));
        let fh = sh.register_handle(Handle { file, ws: ws.clone(), idx, writable: writable || trunc, _backing: backing.clone() });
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
        let Some(h) = self.0.handles.lock().get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
        let mut buf = vec![0u8; size as usize];
        let mut n = 0;
        while n < buf.len() {
            match h.file.read_at(&mut buf[n..], offset + n as u64) {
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
        let Some(h) = self.0.handles.lock().get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
        if !h.writable {
            return reply.error(Errno::EBADF);
        }
        tryr!(reply, h.file.write_all_at(data, offset).map_err(errno));
        reply.written(data.len() as u32);
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lo: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _ds: bool, reply: ReplyEmpty) {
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
                    sh.enqueue(Job { ws: h.ws.clone(), idx: h.idx, generation: *generation, path: path.clone() });
                }
            }
        }
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let sh = &self.0;
        let mut entries: Vec<(u64, FileType, String)> = vec![
            (ino.0, FileType::Directory, ".".into()),
            (ino.0, FileType::Directory, "..".into()),
        ];
        if ino.0 == MOUNT_ROOT {
            let t = sh.table.read();
            for (n, &s) in &t.by_name {
                entries.push((ino_of(s, ROOT_IDX), FileType::Directory, n.clone()));
            }
        } else {
            let (ws, idx) = tryr!(reply, self.ws_of(ino.0));
            let st = ws.st.lock();
            if st.get(idx).map(|r| r.kind()) != Some(KIND_DIR) {
                return reply.error(Errno::ENOTDIR);
            }
            for (n, c) in st.children(idx) {
                let k = st.get(c).map(|r| r.kind()).unwrap_or(KIND_FILE);
                entries.push((ino_of(ws.slot, c), ftype(k), n));
            }
        }
        let fh = sh.next_fh.fetch_add(1, Ordering::Relaxed);
        sh.dir_snaps.lock().insert(fh, Arc::new(entries));
        reply.opened(FileHandle(fh), FopenFlags::empty());
    }

    fn readdir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Some(snap) = self.0.dir_snaps.lock().get(&fh.0).cloned() else { return reply.error(Errno::EBADF) };
        for (i, (ino, kind, name)) in snap.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*ino), (i + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.0.dir_snaps.lock().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(self.0.store.root.as_os_str().as_bytes()).unwrap();
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return reply.statfs(0, 0, 0, 0, 0, 4096, 255, 4096);
        }
        reply.statfs(s.f_blocks, s.f_bfree, s.f_bavail, s.f_files, s.f_ffree, s.f_bsize as u32, 255, s.f_frsize as u32);
    }

    fn setxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        _flags: i32,
        _pos: u32,
        reply: ReplyEmpty,
    ) {
        let sh = &self.0;
        let name = name.to_string_lossy();
        let val = String::from_utf8_lossy(value).to_string();
        if ino.0 == MOUNT_ROOT {
            match name.as_ref() {
                "user.aivs.gc" => {
                    let (n, b) = tryr!(reply, sh.gc().map_err(errno));
                    eprintln!("aivs: gc removed {n} blobs, {b} bytes");
                    let _ = fs::write(sh.home.join("last-gc.json"), format!("{{\"blobs\":{n},\"bytes\":{b}}}"));
                    return reply.ok();
                }
                "user.aivs.flush" => {
                    sh.drain();
                    tryr!(reply, sh.flush_all(true).map_err(errno));
                    return reply.ok();
                }
                _ => return reply.error(Errno::ENOTSUP),
            }
        }
        let (ws, idx) = tryr!(reply, self.ws_of(ino.0));
        if idx == ROOT_IDX && name == "user.aivs.bind" {
            let base = tryr!(reply, sh.get_base(&val).map_err(errno));
            let mut st = ws.st.lock();
            st.bind(base);
            ws.dirty.store(true, Ordering::Relaxed);
            return reply.ok();
        }
        reply.error(Errno::ENOTSUP)
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let sh = &self.0;
        let (ws, dir) = tryr!(reply, self.ws_of(parent.0));
        let name = name.to_string_lossy();
        let mut st = ws.st.lock();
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
        st.writers.insert(idx, 1);
        ws.dirty.store(true, Ordering::Relaxed);
        let attr = sh.attr_of(ws.slot, idx, &st.get(idx).unwrap());
        drop(st);
        let backing = sh.backing_for(ws.slot, idx, &p, &f, &|f| reply.open_backing(f));
        let fh = sh.register_handle(Handle { file: f, ws: ws.clone(), idx, writable: true, _backing: backing.clone() });
        match backing {
            Some(b) => reply.created_passthrough(&sh.opts.ttl, &attr, Generation(0), FileHandle(fh), FopenFlags::empty(), &b),
            None => reply.created(&sh.opts.ttl, &attr, Generation(0), FileHandle(fh), FopenFlags::empty()),
        }
    }
}

pub fn mount(home: &Path, mnt: &Path, opts: Opts) -> io::Result<()> {
    let sh = Shared::new(home, opts.clone())?;
    let mut cfg = Config::default();
    cfg.mount_options = vec![
        MountOption::FSName("aivs".into()),
        MountOption::Subtype("aivs".into()),
        MountOption::DefaultPermissions,
        MountOption::NoAtime,
    ];
    cfg.n_threads = Some(opts.threads.max(1));
    cfg.clone_fd = opts.threads > 1;
    fuser::mount(AivsFs(sh), mnt, &cfg)
}

/// Used by tests: whether `ino` encodes a workspace-local own node.
#[allow(dead_code)]
pub fn is_own(ino: u64) -> bool {
    split(ino).map(|(_, i)| i >= OWN_START).unwrap_or(false)
}
