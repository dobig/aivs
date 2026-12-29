//! Continuous dedup for the reflink backend (macOS): `jj aivs dedup --watch` and the maintenance
//! daemon (maint.rs).
//!
//! An FSEvents stream (CoreServices, file-level events) on the aivs home, the workspace directory
//! and the user's checkout feeds a per-path debounce: a path is processed once no event touched it
//! for the quiet period. Processing updates an in-memory index of candidate files by size and runs
//! the normal dedup pass (`dedup::Pass`) on the size groups of the changed files only, so an idle
//! watcher costs nothing and a change costs about one size group. Files skipped because they were
//! open, in a busy workspace or not yet quiet are retried after another quiet period. When
//! FSEvents reports dropped events (or must-scan-subdirs), and every `rescan_every`, the index is
//! rebuilt with a full scan and pass.
//!
//! The quarantine of replaced files (quarantine.rs) is swept every `SWEEP_EVERY` while it has
//! entries: restores, conflicts and deletions after the grace period happen here.
//!
//! In the daemon, a root (workspace, checkout) where a process has its working directory is not
//! "busy" once no file in it changed for the quiet period (`idle_busy_ok`): an agent idling in its
//! shell doesn't keep its workspace from being deduplicated; a running build does.

use crate::dedup::{self, HashCache, Index, Opts, Pass, Root};
use crate::quarantine::Quarantine;
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void, CStr};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

type CFRef = *const c_void;
type Callback = extern "C" fn(stream: *const c_void, info: *mut c_void, n: usize, paths: *mut c_void, flags: *const u32, ids: *const u64);

#[repr(C)]
struct FSEventStreamContext {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(alloc: CFRef, cb: Callback, ctx: *const FSEventStreamContext, paths: CFRef, since: u64, latency: f64, flags: u32) -> *mut c_void;
    fn FSEventStreamSetDispatchQueue(s: *mut c_void, q: *mut c_void);
    fn FSEventStreamStart(s: *mut c_void) -> u8;
    fn FSEventStreamStop(s: *mut c_void);
    fn FSEventStreamInvalidate(s: *mut c_void);
    fn FSEventStreamRelease(s: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(alloc: CFRef, bytes: *const u8, n: isize, encoding: u32, external: u8) -> CFRef;
    fn CFArrayCreate(alloc: CFRef, values: *const CFRef, n: isize, callbacks: *const c_void) -> CFRef;
    fn CFRelease(r: CFRef);
    static kCFTypeArrayCallBacks: [usize; 5];
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
}

const UTF8: u32 = 0x0800_0100;
const SINCE_NOW: u64 = u64::MAX;
const CREATE_NO_DEFER: u32 = 0x02;
const CREATE_WATCH_ROOT: u32 = 0x04;
const CREATE_FILE_EVENTS: u32 = 0x10;
const MUST_SCAN_SUBDIRS: u32 = 0x01;
const USER_DROPPED: u32 = 0x02;
const KERNEL_DROPPED: u32 = 0x04;
const ROOT_CHANGED: u32 = 0x20;
/// How often a non-empty quarantine is re-checked (stats only; processes are enumerated only when
/// an entry's grace period is over).
pub const SWEEP_EVERY: Duration = Duration::from_secs(2);
/// Changed paths processed per `step` at most (the rest stay pending): keeps every step short, so
/// signals and a vanished home are noticed quickly even after a storm of 300k events.
const MAX_DUE: usize = 50_000;

type Batch = Vec<(PathBuf, u32)>;

extern "C" fn on_events(_s: *const c_void, info: *mut c_void, n: usize, paths: *mut c_void, flags: *const u32, _ids: *const u64) {
    // SAFETY: `info` is the Sender owned by the Stream (alive until the stream is released);
    // without kFSEventStreamCreateFlagUseCFTypes, `paths` is a `char **` of `n` C strings.
    let tx = unsafe { &*(info as *const crossbeam_channel::Sender<Batch>) };
    let paths = paths as *const *const c_char;
    let mut b = Vec::with_capacity(n);
    for i in 0..n {
        let (p, f) = unsafe { (CStr::from_ptr(*paths.add(i)), *flags.add(i)) };
        b.push((PathBuf::from(std::ffi::OsStr::from_bytes(p.to_bytes())), f));
    }
    let _ = tx.send(b);
}

/// A running FSEvents stream; stopped and released on drop.
struct Stream {
    s: *mut c_void,
    _tx: Box<crossbeam_channel::Sender<Batch>>,
}

impl Stream {
    fn start(paths: &[&Path], latency: f64, tx: crossbeam_channel::Sender<Batch>) -> Result<Stream> {
        let tx = Box::new(tx);
        // SAFETY: CF objects are created and released here; the context's `info` points at the
        // boxed Sender, which lives as long as the stream.
        unsafe {
            let strs: Vec<CFRef> = paths
                .iter()
                .map(|p| {
                    let b = p.as_os_str().as_bytes();
                    CFStringCreateWithBytes(std::ptr::null(), b.as_ptr(), b.len() as isize, UTF8, 0)
                })
                .collect();
            if strs.iter().any(|s| s.is_null()) {
                bail!("CFStringCreateWithBytes failed");
            }
            let arr = CFArrayCreate(std::ptr::null(), strs.as_ptr(), strs.len() as isize, kCFTypeArrayCallBacks.as_ptr() as *const c_void);
            for s in strs {
                CFRelease(s);
            }
            let ctx = FSEventStreamContext {
                version: 0,
                info: &*tx as *const _ as *mut c_void,
                retain: std::ptr::null(),
                release: std::ptr::null(),
                copy_description: std::ptr::null(),
            };
            let s = FSEventStreamCreate(std::ptr::null(), on_events, &ctx, arr, SINCE_NOW, latency, CREATE_NO_DEFER | CREATE_WATCH_ROOT | CREATE_FILE_EVENTS);
            CFRelease(arr);
            if s.is_null() {
                bail!("FSEventStreamCreate failed");
            }
            let q = dispatch_queue_create(c"aivs.dedup.fsevents".as_ptr(), std::ptr::null());
            FSEventStreamSetDispatchQueue(s, q);
            if FSEventStreamStart(s) == 0 {
                FSEventStreamInvalidate(s);
                FSEventStreamRelease(s);
                bail!("FSEventStreamStart failed");
            }
            Ok(Stream { s, _tx: tx })
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: a started stream; stop, then invalidate (unschedules from the queue), release.
        unsafe {
            FSEventStreamStop(self.s);
            FSEventStreamInvalidate(self.s);
            FSEventStreamRelease(self.s);
        }
    }
}

pub fn log(msg: &str) {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    println!("[{}.{:03}] {msg}", t.as_secs(), t.subsec_millis());
}

pub fn summary(r: &dedup::Report) -> String {
    let mut s = String::new();
    if r.swapped_back > 0 {
        s += &format!("swapped back {} (changed or open for writing right after the swap); ", r.swapped_back);
    }
    s += &format!(
        "{} duplicates, replaced {}, reclaimed ~{}, hashed {} ({}), {} ms",
        r.duplicates,
        r.replaced,
        crate::ops::human(r.bytes_reclaimed),
        r.hashed_files,
        crate::ops::human(r.hashed_bytes),
        r.ms
    );
    if !r.skipped.is_empty() {
        let v: Vec<String> = r.skipped.iter().map(|(k, v)| format!("{k} {v}")).collect();
        s += &format!("; skipped {}", v.join(", "));
    }
    s
}

/// Totals since the watcher started.
#[derive(Default, Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Totals {
    pub passes: u64,
    pub full_passes: u64,
    pub replaced: u64,
    pub bytes_reclaimed: u64,
    pub hashed_bytes: u64,
    pub events: u64,
    /// Safeguard 1: put back right after the swap.
    #[serde(default)]
    pub swapped_back: u64,
    /// Safeguard 2 (quarantine sweeps).
    #[serde(default)]
    pub quarantine_deleted: u64,
    #[serde(default)]
    pub quarantine_restored: u64,
    #[serde(default)]
    pub quarantine_conflicts: u64,
}

pub struct Watcher {
    home: PathBuf,
    trash: PathBuf,
    quarantine_dir: PathBuf,
    /// Files whose replacement failed for a reason that doesn't go away by itself (`metadata`,
    /// `clone_failed`, `permission`), by (dev, inode) with the version that failed: not tried
    /// again until they change or the next full rescan.
    failed: HashMap<(u64, u64), ((u64, u64, u64, (i64, i64), (i64, i64)), String)>,
    mnt: PathBuf,
    checkout: Option<PathBuf>,
    bases_dir: PathBuf,
    opts: Opts,
    rx: crossbeam_channel::Receiver<Batch>,
    _stream: Stream,
    cache: HashCache,
    roots: Vec<Root>,
    ix: Index,
    pending: HashMap<PathBuf, Instant>,
    /// Skipped files to retry, with the reason.
    retry: HashMap<PathBuf, String>,
    retry_at: Instant,
    rescan_at: Option<Instant>,
    last_full: Instant,
    last_save: Instant,
    /// Last FSEvent per root (for `idle_busy_ok`).
    root_events: HashMap<PathBuf, Instant>,
    /// Files this watcher replaced (their events are ours, not activity).
    ours: HashMap<PathBuf, Instant>,
    /// Sizes of the files in roots that appeared (a new workspace, a warm build renamed into
    /// place): their events name only the root, so they are deduplicated by size group.
    new_sizes: HashSet<u64>,
    /// Full rescan and pass this often (None: only when FSEvents drops events).
    pub rescan_every: Option<Duration>,
    /// Busy roots without file changes for the quiet period may be deduplicated.
    pub idle_busy_ok: bool,
    /// The quarantine after the last pass or sweep.
    pub quarantine: crate::quarantine::Summary,
    last_sweep: Instant,
    q_logged: HashSet<String>,
    pub totals: Totals,
    pub initial_done: bool,
    pub last_event: Option<Instant>,
}

impl Watcher {
    /// Start the FSEvents stream (before any scan, so nothing written during the scan is missed).
    /// Call `full_pass` next.
    pub fn new(home: &Path, mnt: &Path, checkout: Option<&Path>, opts: &Opts) -> Result<Watcher> {
        let home = std::fs::canonicalize(home)?;
        let mnt = std::fs::canonicalize(mnt).unwrap_or_else(|_| mnt.to_path_buf());
        let checkout = checkout.and_then(|c| std::fs::canonicalize(c).ok());
        let (tx, rx) = crossbeam_channel::unbounded::<Batch>();
        // The roots live in `<home>/bases`, `mnt` and the checkout. Not the whole home: its
        // quarantine and trash (`trash.rs`: a forgotten workspace is deleted there, in the
        // background) would send an event per file and are never roots.
        let bases_dir = home.join("bases");
        if dedup::daemon_may_write() {
            let _ = std::fs::create_dir(&bases_dir); // inside an existing home only
        }
        let mut watched: Vec<&Path> = vec![];
        for p in [Some(&checkout).and_then(|c| c.as_deref()), Some(bases_dir.as_path()), Some(mnt.as_path())].into_iter().flatten() {
            if !watched.iter().any(|w| p.starts_with(w)) {
                watched.push(p);
            }
        }
        let stream = Stream::start(&watched, 0.5, tx)?;
        let roots = dedup::roots(&home, &mnt, checkout.as_deref());
        Ok(Watcher {
            trash: home.join(crate::trash::DIR),
            quarantine_dir: home.join(crate::quarantine::DIR),
            failed: HashMap::new(),
            bases_dir,
            cache: HashCache::load(&home),
            home,
            mnt,
            checkout,
            opts: opts.clone(),
            rx,
            _stream: stream,
            roots,
            ix: Index::default(),
            pending: HashMap::new(),
            retry: HashMap::new(),
            retry_at: Instant::now(),
            rescan_at: None,
            last_full: Instant::now(),
            last_save: Instant::now(),
            root_events: HashMap::new(),
            ours: HashMap::new(),
            new_sizes: HashSet::new(),
            rescan_every: None,
            idle_busy_ok: false,
            quarantine: Default::default(),
            last_sweep: Instant::now(),
            q_logged: HashSet::new(),
            totals: Totals::default(),
            initial_done: false,
            last_event: None,
        })
    }

    pub fn roots(&self) -> &[Root] {
        &self.roots
    }

    /// Roots that are idle: no FSEvent (other than our own replacements) for the quiet period.
    fn idle_roots(&self) -> HashSet<PathBuf> {
        if !self.idle_busy_ok {
            return HashSet::new();
        }
        let now = Instant::now();
        self.roots
            .iter()
            .filter(|r| self.root_events.get(&r.path).is_none_or(|t| now.duration_since(*t) >= self.opts.quiet))
            .map(|r| r.path.clone())
            .collect()
    }

    fn pass(&mut self, sizes: Option<&HashSet<u64>>) -> Result<dedup::Report> {
        let _l = dedup::lock(&self.home)?;
        let mut q = Quarantine::open(&self.home)?;
        q.extended_logged = std::mem::take(&mut self.q_logged);
        let sw = dedup::sweep(&mut q, &self.home, &self.mnt, &self.roots, self.opts.grace);
        self.last_sweep = Instant::now();
        let idle = self.idle_roots();
        let mut p = Pass::new(&self.opts, &self.roots, &mut self.cache, &mut q);
        p.allow_idle(&idle);
        p.failed = std::mem::take(&mut self.failed);
        p.run(&self.ix, sizes);
        self.failed = std::mem::take(&mut p.failed);
        let mut r = std::mem::take(&mut p.report);
        r.sweep = sw;
        r.log = std::mem::take(&mut q.log);
        r.quarantine = q.summary();
        self.quarantine = r.quarantine.clone();
        self.q_logged = std::mem::take(&mut q.extended_logged);
        self.note_sweep(&r.sweep);
        self.totals.swapped_back += r.swapped_back;
        self.totals.quarantine_conflicts += r.conflicts;
        for l in &r.log {
            log(l);
        }
        let now = Instant::now();
        for g in &r.groups {
            for f in &g.replace {
                self.ours.insert(f.clone(), now);
            }
        }
        self.totals.passes += 1;
        self.totals.replaced += r.replaced;
        self.totals.bytes_reclaimed += r.bytes_reclaimed;
        self.totals.hashed_bytes += r.hashed_bytes;
        for s in r.skipped_files.iter().filter(|s| retryable(&s.reason)) {
            self.retry.insert(s.path.clone(), s.reason.clone());
        }
        Ok(r)
    }

    fn note_sweep(&mut self, s: &crate::quarantine::SweepReport) {
        self.totals.quarantine_deleted += s.deleted;
        self.totals.quarantine_restored += s.restored;
        self.totals.quarantine_conflicts += s.new_conflicts;
    }

    /// Re-check the quarantine if it has entries and `SWEEP_EVERY` has passed (`force`: now), unless
    /// a pass of another process holds the lock. Returns what it did.
    pub fn sweep(&mut self, force: bool) -> Result<Option<crate::quarantine::SweepReport>> {
        if !force && (self.quarantine.files == 0 || self.last_sweep.elapsed() < SWEEP_EVERY) {
            return Ok(None);
        }
        self.last_sweep = Instant::now();
        let Some(_l) = dedup::try_lock(&self.home) else { return Ok(None) };
        let mut q = Quarantine::open(&self.home)?;
        q.extended_logged = std::mem::take(&mut self.q_logged);
        let sw = dedup::sweep(&mut q, &self.home, &self.mnt, &self.roots, self.opts.grace);
        for l in std::mem::take(&mut q.log) {
            log(&l);
        }
        self.quarantine = q.summary();
        self.q_logged = std::mem::take(&mut q.extended_logged);
        self.note_sweep(&sw);
        Ok(Some(sw))
    }

    /// Scan every root and dedup everything (the start, dropped events, `rescan_every`).
    pub fn full_pass(&mut self) -> Result<dedup::Report> {
        dedup::progress_start("scanning", true);
        let r = self.full_pass_inner();
        dedup::progress_end();
        r
    }

    fn full_pass_inner(&mut self) -> Result<dedup::Report> {
        self.roots = dedup::roots(&self.home, &self.mnt, self.checkout.as_deref());
        // The old index first: two of them would double the daemon's memory during every rescan.
        self.ix = Index::default();
        self.ix = Index::scan_roots(&self.roots, self.opts.min_size);
        self.cache.start_full();
        self.pending = HashMap::new();
        self.retry = HashMap::new();
        self.new_sizes = HashSet::new();
        self.failed.clear(); // retried at every full rescan
        self.rescan_at = None;
        if dedup::interrupted() {
            bail!("interrupted");
        }
        let r = self.pass(None)?;
        self.cache.save(true)?;
        self.last_save = Instant::now();
        self.last_full = Instant::now();
        self.retry_at = Instant::now() + self.opts.quiet;
        self.totals.full_passes += 1;
        self.initial_done = true;
        Ok(r)
    }

    /// Did a file in a workspace or the checkout change (not by us) within `d`?
    pub fn active_within(&self, d: Duration) -> bool {
        let now = Instant::now();
        self.roots
            .iter()
            .filter(|r| r.kind != dedup::Kind::Base)
            .any(|r| self.root_events.get(&r.path).is_some_and(|t| now.duration_since(*t) < d))
    }

    /// The workspace and checkout roots.
    pub fn work_roots(&self) -> Vec<PathBuf> {
        self.roots.iter().filter(|r| r.kind != dedup::Kind::Base).map(|r| r.path.clone()).collect()
    }

    pub fn files_indexed(&self) -> (u64, usize) {
        (self.ix.files_scanned, self.ix.files.len())
    }

    /// Nothing known left to do: no change waiting for its quiet period, no rescan due, and every
    /// skipped file is blocked by something outside (open in a process, a busy workspace).
    pub fn caught_up(&self) -> bool {
        self.initial_done && self.pending.is_empty() && self.new_sizes.is_empty() && self.rescan_at.is_none() && self.retry.values().all(|r| !matches!(r.as_str(), "quiet_period" | "changed"))
    }

    /// (changes waiting, files to retry, of which blocked by an open file or busy workspace)
    pub fn backlog(&self) -> (usize, usize, usize) {
        let blocked = self.retry.values().filter(|r| matches!(r.as_str(), "open" | "open_for_writing" | "busy_workspace")).count();
        (self.pending.len(), self.retry.len(), blocked)
    }

    /// Wait up to `wait` for events and process what is due. Returns the report of a pass that
    /// ran (None if none did) and whether it was a full one. Bounded: at most `MAX_DUE` changed
    /// paths per call (the rest stay pending), vanished paths collapse to their topmost missing
    /// directory (one index range removal for a whole deleted tree), and it returns early on a
    /// stop signal or when the home is gone (`dedup::interrupted`).
    pub fn step(&mut self, wait: Duration) -> Result<Option<(dedup::Report, bool)>> {
        let first = self.rx.recv_timeout(wait);
        let now = Instant::now();
        let mut batches = vec![];
        match first {
            Ok(b) => batches.push(b),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => bail!("FSEvents stream ended"),
        }
        batches.extend(self.rx.try_iter());
        self.ours.retain(|_, t| now.duration_since(*t) < Duration::from_secs(10));
        let mut roots_changed = false;
        for (k, (p, fl)) in batches.into_iter().flatten().enumerate() {
            if k % 4096 == 4095 && dedup::interrupted() {
                return Ok(None);
            }
            if p.starts_with(&self.trash) || p.starts_with(&self.quarantine_dir) {
                continue; // ours: background deletion of forgotten workspaces, replaced files
            }
            if fl & (MUST_SCAN_SUBDIRS | USER_DROPPED | KERNEL_DROPPED | ROOT_CHANGED) != 0 {
                self.rescan_at = Some(now + self.opts.quiet);
            }
            let parent = p.parent();
            if parent == Some(self.mnt.as_path()) || parent == Some(self.bases_dir.as_path()) || p == self.mnt || p == self.bases_dir {
                roots_changed = true;
            }
            if !self.ours.contains_key(&p) {
                // Activity in the most specific root; the home (inside the checkout's .jj in the
                // `jj` layout) is not the checkout's.
                if let Some((i, _)) = dedup::classify_any(&self.roots, &p) {
                    let r = &self.roots[i];
                    if r.kind != dedup::Kind::Checkout || !p.starts_with(&self.home) {
                        self.root_events.insert(r.path.clone(), now);
                    }
                }
                self.last_event = Some(now);
                self.totals.events += 1;
            }
            if dedup::classify(&self.roots, &p).is_some() {
                self.pending.insert(p, now);
            }
        }
        if roots_changed {
            let new = dedup::roots(&self.home, &self.mnt, self.checkout.as_deref());
            for r in &self.roots {
                if !new.iter().any(|n| n.path == r.path) {
                    // A forgotten workspace, a removed base: drop it at once (one range).
                    dedup::progress_start("removing", false);
                    self.ix.remove_under(&r.path);
                    dedup::progress_end();
                    self.pending.retain(|p, _| !p.starts_with(&r.path));
                    self.retry.retain(|p, _| !p.starts_with(&r.path));
                    self.root_events.remove(&r.path);
                }
            }
            for n in &new {
                if !self.roots.iter().any(|r| r.path == n.path) {
                    self.ix.scan_root(&new, n, self.opts.min_size);
                    let sizes: Vec<u64> = self.ix.under(&n.path).map(|(_, f)| f.size).collect();
                    self.new_sizes.extend(sizes);
                }
            }
            self.roots = new;
            self.cache.forget(self.ix.take_gone());
        }
        if dedup::interrupted() {
            return Ok(None);
        }
        if self.rescan_every.is_some_and(|e| self.last_full.elapsed() >= e) && self.rescan_at.is_none() {
            self.rescan_at = Some(now);
        }
        if self.rescan_at.is_some_and(|t| now >= t) {
            let r = self.full_pass()?;
            return Ok(Some((r, true)));
        }
        let quiet = self.opts.quiet;
        let mut due: Vec<PathBuf> = self.pending.iter().filter(|(_, t)| now.duration_since(**t) >= quiet).map(|(p, _)| p.clone()).collect();
        // Parents before children: a vanished directory comes right before what was in it.
        due.sort();
        due.truncate(MAX_DUE);
        for p in &due {
            self.pending.remove(p);
        }
        if now >= self.retry_at && !self.retry.is_empty() {
            due.extend(self.retry.drain().map(|(p, _)| p));
            self.retry_at = now + quiet.max(Duration::from_secs(5));
        }
        // After a storm of events or a removed workspace.
        for m in [&mut self.pending, &mut self.ours] {
            dedup::trim(m);
        }
        dedup::trim(&mut self.retry);
        if due.is_empty() && self.new_sizes.is_empty() {
            self.sweep(false)?;
            if self.last_save.elapsed() >= Duration::from_secs(60) {
                self.cache.save(false)?;
                self.last_save = Instant::now();
            }
            return Ok(None);
        }
        let mut sizes: HashSet<u64> = std::mem::take(&mut self.new_sizes);
        let mut gone: Option<PathBuf> = None;
        for (k, p) in due.into_iter().enumerate() {
            if k % 1024 == 1023 && dedup::interrupted() {
                return Ok(None);
            }
            if gone.as_ref().is_some_and(|g| p.starts_with(g)) {
                continue; // inside a directory already removed from the index
            }
            let Some((ri, _)) = dedup::classify(&self.roots, &p) else { continue };
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_file() => {
                    if m.len() >= self.opts.min_size.max(1) {
                        self.ix.insert(p, dedup::FileInfo::of(&m));
                        sizes.insert(m.len());
                    } else {
                        self.ix.remove(&p);
                    }
                }
                Ok(m) if m.is_dir() => {
                    // A directory appeared or was renamed in: (re)scan it.
                    let skip: Vec<PathBuf> = self.roots.iter().filter(|r| r.path != p && r.path.starts_with(&p)).map(|r| r.path.clone()).collect();
                    self.ix.scan_skip(&p, self.opts.min_size, &skip);
                    sizes.extend(self.ix.under(&p).map(|(_, f)| f.size));
                }
                Ok(_) => self.ix.remove(&p),
                Err(_) => {
                    // Gone: remove the topmost vanished directory (inside its root) at once.
                    let root = self.roots[ri].path.clone();
                    let mut top = p.clone();
                    while let Some(par) = top.parent() {
                        if par == root || !par.starts_with(&root) || par.symlink_metadata().is_ok() {
                            break;
                        }
                        top = par.to_path_buf();
                    }
                    self.ix.remove_under(&top);
                    gone = Some(top); // later paths under it (sorted) are skipped without a stat
                }
            }
        }
        self.cache.forget(self.ix.take_gone());
        sizes.retain(|s| self.ix.by_size.get(s).is_some_and(|n| *n >= 2));
        if sizes.is_empty() {
            return Ok(None);
        }
        dedup::progress_start("deduplicating", false);
        let r = self.pass(Some(&sizes));
        dedup::progress_end();
        Ok(Some((r?, false)))
    }

    pub fn save(&mut self) -> Result<()> {
        self.cache.save(false)
    }
}

/// `jj aivs dedup --watch`: run until SIGINT/SIGTERM. Prints one line per pass that found
/// something, `idle` when it has caught up, `stopped` at the end.
pub fn watch(home: &Path, mnt: &Path, checkout: Option<&Path>, opts: &Opts) -> Result<()> {
    dedup::install_signal_handlers();
    let mut w = Watcher::new(home, mnt, checkout, opts)?;
    let r = w.full_pass()?;
    let (scanned, _) = w.files_indexed();
    log(&format!(
        "watching {} bases and {} workspaces{} ({} files, quiet period {:.0?}, min size {}); initial pass: {}",
        r.bases,
        r.workspaces,
        if r.checkout { " and the checkout" } else { "" },
        scanned,
        opts.quiet,
        crate::ops::human(opts.min_size),
        summary(&r)
    ));
    let mut was_idle = false;
    while !dedup::STOP.load(Ordering::Relaxed) {
        if let Some((r, full)) = w.step(Duration::from_millis(500))? {
            if full {
                log(&format!("full rescan: {}", summary(&r)));
            } else if r.duplicates > 0 || !r.skipped.is_empty() {
                log(&summary(&r));
            }
        }
        let idle = w.caught_up();
        if idle && !was_idle {
            log(&format!("idle (replaced {} files, reclaimed ~{} so far)", w.totals.replaced, crate::ops::human(w.totals.bytes_reclaimed)));
        }
        was_idle = idle;
    }
    w.save()?;
    log("stopped");
    Ok(())
}

fn retryable(reason: &str) -> bool {
    matches!(reason, "open" | "open_for_writing" | "busy_workspace" | "quiet_period" | "changed" | "stopped")
}
