//! `jj aivs dedup --watch`: near-real-time dedup for the reflink backend (macOS).
//!
//! An FSEvents stream (CoreServices, file-level events) on the aivs home and the workspace
//! directory feeds a per-path debounce: a path is processed once no event touched it for the
//! quiet period. Processing updates an in-memory index of candidate files by size and runs the
//! normal dedup pass (`dedup::Pass`) on the size groups of the changed files only, so an idle
//! watcher costs nothing and a change costs about one size group. Files skipped because they were
//! open, in a busy workspace or not yet quiet are retried after another quiet period. When
//! FSEvents reports dropped events (or must-scan-subdirs), the index is rebuilt with a full scan.

use crate::dedup::{self, HashCache, Index, Opts, Pass, Root};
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

fn log(msg: &str) {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    println!("[{t}] {msg}");
}

fn summary(r: &dedup::Report) -> String {
    let mut s = format!(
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

/// Run until SIGINT/SIGTERM. Prints one line per pass that found something.
pub fn watch(home: &Path, mnt: &Path, opts: &Opts) -> Result<()> {
    dedup::install_signal_handlers();
    let home = std::fs::canonicalize(home)?;
    let mnt = std::fs::canonicalize(mnt).unwrap_or_else(|_| mnt.to_path_buf());
    let bases_dir = home.join("bases");
    let (tx, rx) = crossbeam_channel::unbounded::<Batch>();
    let mut watched: Vec<&Path> = vec![&home];
    if !mnt.starts_with(&home) {
        watched.push(&mnt);
    }
    // Start the stream before the first scan, so nothing written during the scan is missed.
    let _stream = Stream::start(&watched, 0.5, tx)?;
    let mut cache = HashCache::load(&home);
    let mut roots: Vec<Root> = dedup::roots(&home, &mnt);
    let mut ix = Index::scan_roots(&roots, opts.min_size);
    let full = |ix: &Index, roots: &[Root], cache: &mut HashCache| -> Result<dedup::Report> {
        let _l = dedup::lock(&home)?;
        dedup::remove_stale_tmp(&ix.stale_tmp);
        let mut p = Pass::new(opts, roots, cache);
        p.run(ix, None);
        Ok(std::mem::take(&mut p.report))
    };
    let r = full(&ix, &roots, &mut cache)?;
    cache.save(true)?;
    log(&format!(
        "watching {} bases and {} workspaces ({} files, quiet period {:.0?}, min size {}); initial pass: {}",
        r.bases,
        r.workspaces,
        ix.files_scanned,
        opts.quiet,
        crate::ops::human(opts.min_size),
        summary(&r)
    ));
    let mut pending: HashMap<PathBuf, Instant> = HashMap::new();
    let mut retry: HashSet<PathBuf> = r.skipped_files.iter().filter(|s| retryable(&s.reason)).map(|s| s.path.clone()).collect();
    let mut retry_at = Instant::now() + opts.quiet;
    let mut rescan_at: Option<Instant> = None;
    let mut roots_changed = false;
    let mut last_save = Instant::now();
    while !dedup::STOP.load(Ordering::Relaxed) {
        let first = rx.recv_timeout(Duration::from_millis(500));
        let now = Instant::now();
        let mut batches = vec![];
        match first {
            Ok(b) => batches.push(b),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => bail!("FSEvents stream ended"),
        }
        batches.extend(rx.try_iter());
        for (p, fl) in batches.into_iter().flatten() {
            if fl & (MUST_SCAN_SUBDIRS | USER_DROPPED | KERNEL_DROPPED | ROOT_CHANGED) != 0 {
                rescan_at = Some(now + opts.quiet);
            }
            let parent = p.parent();
            if parent == Some(mnt.as_path()) || parent == Some(bases_dir.as_path()) || p == mnt || p == bases_dir {
                roots_changed = true;
            }
            pending.insert(p, now);
        }
        if roots_changed {
            roots_changed = false;
            let new = dedup::roots(&home, &mnt);
            for r in &roots {
                if !new.iter().any(|n| n.path == r.path) {
                    ix.remove_under(&r.path);
                }
            }
            for n in &new {
                if !roots.iter().any(|r| r.path == n.path) {
                    ix.scan(&n.path, opts.min_size);
                }
            }
            roots = new;
        }
        if rescan_at.is_some_and(|t| now >= t) {
            rescan_at = None;
            roots = dedup::roots(&home, &mnt);
            ix = Index::scan_roots(&roots, opts.min_size);
            pending.clear();
            let r = full(&ix, &roots, &mut cache)?;
            log(&format!("full rescan (FSEvents dropped events): {}", summary(&r)));
            retry = r.skipped_files.iter().filter(|s| retryable(&s.reason)).map(|s| s.path.clone()).collect();
            continue;
        }
        let mut due: Vec<PathBuf> = pending.iter().filter(|(_, t)| now.duration_since(**t) >= opts.quiet).map(|(p, _)| p.clone()).collect();
        for p in &due {
            pending.remove(p);
        }
        if now >= retry_at {
            due.extend(retry.drain());
            retry_at = now + opts.quiet.max(Duration::from_secs(5));
        }
        if due.is_empty() {
            if cache_dirty_save_due(&last_save) {
                cache.save(false)?;
                last_save = Instant::now();
            }
            continue;
        }
        let mut sizes = HashSet::new();
        for p in due {
            if dedup::classify(&roots, &p).is_none() {
                continue;
            }
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_file() => {
                    if m.len() >= opts.min_size.max(1) {
                        ix.insert(p, m.len());
                        sizes.insert(m.len());
                    } else {
                        ix.remove(&p);
                    }
                }
                Ok(m) if m.is_dir() => {
                    // A directory appeared or was renamed in: (re)scan it.
                    ix.scan(&p, opts.min_size);
                    sizes.extend(ix.files.iter().filter(|(f, _)| f.starts_with(&p)).map(|(_, s)| *s));
                }
                Ok(_) => ix.remove(&p),
                Err(_) => ix.remove_under(&p),
            }
        }
        sizes.retain(|s| ix.by_size.get(s).is_some_and(|v| v.len() >= 2));
        if sizes.is_empty() {
            continue;
        }
        let r = {
            let _l = dedup::lock(&home)?;
            let mut pass = Pass::new(opts, &roots, &mut cache);
            pass.run(&ix, Some(&sizes));
            std::mem::take(&mut pass.report)
        };
        retry.extend(r.skipped_files.iter().filter(|s| retryable(&s.reason)).map(|s| s.path.clone()));
        if r.duplicates > 0 || !r.skipped.is_empty() {
            log(&summary(&r));
        }
    }
    cache.save(false)?;
    log("stopped");
    Ok(())
}

fn cache_dirty_save_due(last: &Instant) -> bool {
    last.elapsed() >= Duration::from_secs(60)
}

fn retryable(reason: &str) -> bool {
    matches!(reason, "open" | "busy_workspace" | "quiet_period" | "changed")
}
