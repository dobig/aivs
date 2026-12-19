//! Dedup safeguard 2: deferred deletion of replaced files (macOS).
//!
//! `dedup::replace_batch` never unlinks the file it replaces. The clone is made in this directory
//! (`<home>/.aivs-dedup-quarantine/<epoch>-<n>`, same volume as the file) and swapped with `dst`
//! (`renameatx_np(RENAME_SWAP)`), so after the swap the old inode is already here, never in a
//! workspace. It stays until the grace period (`aivs.dedup.grace`, 10 min) has passed, no process
//! we can inspect holds it (open fd or mapping), and its content (BLAKE3) and metadata are still
//! what was replaced. Then it is deleted.
//!
//! If it changed (someone wrote through a file descriptor or mapping opened before the swap): if
//! `dst` is still exactly the clone we put there (same inode and ctime, or, when the ctime isn't
//! known after a crash, same metadata and hash), the two are swapped back, so the path has the
//! writer's data. Otherwise it is a **conflict**: neither file is touched, the quarantined one is
//! kept, logged and listed by `jj aivs status`, `jj workspace list --aivs`, the JSON documents and
//! `jj aivs dedup --recover`, which can restore it (swap it with what is at the path; the other
//! version stays here) or discard it.
//!
//! Journal (`journal.jsonl`, append-only, compacted when mostly obsolete): a header line with the
//! epoch, then one JSON `Entry` per line; the last line of an id wins, `done` removes it. Ordering:
//! the clone is created, then its `swapping` record is written and fsynced, then the swap happens.
//! So after a crash at any point:
//! * a file of the current epoch without a record was never swapped: it is a clone, deleted;
//! * a `swapping` record: the file in quarantine is the clone (not swapped) or the old file
//!   (swapped); either way it becomes a normal entry, with the ctimes unknown (decisions then use
//!   the hash, never the ctime);
//! * a record whose file is the *other* side's inode (crash in the middle of a swap back): the sides
//!   are exchanged;
//! * a record without its file: dropped;
//! * a file of another epoch (the journal was lost): kept, listed as an orphan, never deleted
//!   automatically.
//!
//! Paths are recorded relative to their root (a workspace, a base, the checkout), so moving the
//! repository doesn't break the journal. Entries whose workspace or base was removed are discarded
//! by `jj workspace forget`/`jj aivs base rm` (the user removed that tree), or, if those couldn't
//! take the lock, by the sweep once unchanged.

use crate::dedup::{self, Kind, Root, Stat};
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DIR: &str = ".aivs-dedup-quarantine";
const JOURNAL: &str = "journal.jsonl";
const HEADER: &str = "aivs-dedup-quarantine";
pub const DEFAULT_GRACE: Duration = Duration::from_secs(600);
/// Grace period when the volume is nearly full (below `LOW_FREE_BYTES` or `LOW_FREE_PCT` free).
pub const LOW_DISK_GRACE: Duration = Duration::from_secs(60);
const LOW_FREE_BYTES: u64 = 2 << 30;
const LOW_FREE_PCT: u64 = 5;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

// ---------------------------------------------------------------- metadata

/// What a file looks like, apart from its inode and ctime: what must not change while it waits.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct Meta {
    pub size: u64,
    pub mtime: (i64, i64),
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub flags: u32,
    pub nlink: u64,
    /// BLAKE3 of the extended attributes (names and values) and the ACL.
    pub xattrs: String,
}

#[link(name = "System")]
unsafe extern "C" {
    fn acl_get_fd_np(fd: libc::c_int, ty: libc::c_int) -> *mut libc::c_void;
    fn acl_to_text(acl: *mut libc::c_void, len: *mut libc::ssize_t) -> *mut libc::c_char;
    fn acl_free(p: *mut libc::c_void) -> libc::c_int;
}
const ACL_TYPE_EXTENDED: libc::c_int = 0x100;

fn acl_text(f: &File) -> Vec<u8> {
    // SAFETY: acl_get_fd_np returns an owned acl or NULL; acl_to_text an owned string or NULL.
    unsafe {
        let a = acl_get_fd_np(f.as_raw_fd(), ACL_TYPE_EXTENDED);
        if a.is_null() {
            return vec![];
        }
        let t = acl_to_text(a, std::ptr::null_mut());
        let v = if t.is_null() { vec![] } else { CStr::from_ptr(t).to_bytes().to_vec() };
        if !t.is_null() {
            acl_free(t as *mut _);
        }
        acl_free(a);
        v
    }
}

/// The metadata of an open file, and its stat.
pub fn meta_of(f: &File) -> io::Result<(Meta, Stat)> {
    let st = Stat::of(&f.metadata()?);
    let mut h = blake3::Hasher::new();
    for n in dedup::xattr_names(f)? {
        let v = dedup::get_xattr(f, &n)?;
        h.update(n.as_bytes_with_nul());
        h.update(&(v.len() as u64).to_le_bytes());
        h.update(&v);
    }
    h.update(b"\0acl\0");
    h.update(&acl_text(f));
    let m = Meta { size: st.size, mtime: st.mtime, mode: st.mode, uid: st.uid, gid: st.gid, flags: st.flags, nlink: st.nlink, xattrs: h.finalize().to_hex()[..32].to_string() };
    Ok((m, st))
}

/// Open without following a final symlink and without blocking on a FIFO.
pub fn open_at(dir: Option<&File>, name: &CStr) -> io::Result<File> {
    let fl = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: valid fds and C string.
    let fd = unsafe { libc::openat(dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd()), name.as_ptr(), fl) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd we own.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub fn open_dir(p: &Path) -> io::Result<File> {
    let c = CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: valid C string.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd we own.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub fn stat_at(dir: &File, name: &CStr) -> io::Result<Stat> {
    // SAFETY: plain data, filled by fstatat.
    let mut s: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut s, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Stat {
        dev: s.st_dev as u64,
        ino: s.st_ino,
        size: s.st_size as u64,
        nlink: s.st_nlink as u64,
        mode: s.st_mode as u32,
        uid: s.st_uid,
        gid: s.st_gid,
        flags: s.st_flags,
        atime: (s.st_atime, s.st_atime_nsec),
        mtime: (s.st_mtime, s.st_mtime_nsec),
        ctime: (s.st_ctime, s.st_ctime_nsec),
        btime: (s.st_birthtime, s.st_birthtime_nsec),
    })
}

/// `renameatx_np(RENAME_SWAP)`: exchange two names atomically (same volume).
pub fn swap_at(a_dir: &File, a: &CStr, b_dir: &File, b: &CStr) -> io::Result<()> {
    // SAFETY: valid fds and C strings.
    let r = unsafe { libc::renameatx_np(a_dir.as_raw_fd(), a.as_ptr(), b_dir.as_raw_fd(), b.as_ptr(), libc::RENAME_SWAP) };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// BLAKE3 of an open file's content, read from offset 0 (pread: the fd's offset is not moved).
pub fn hash_fd(f: &File) -> io::Result<String> {
    use std::os::unix::fs::FileExt as _;
    let mut h = blake3::Hasher::new();
    let size = f.metadata()?.len();
    if size >= 64 << 10 {
        // Mapped: no copy (one core: the daemon runs in the background band).
        // SAFETY: a read-only mapping of a regular file; a concurrent write can only make the hash
        // differ, which is what the callers look for.
        if let Ok(m) = unsafe { memmap2::Mmap::map(f) } {
            h.update(&m);
            return Ok(h.finalize().to_hex().to_string());
        }
    }
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    loop {
        let n = match f.read_at(&mut buf, off) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        off += n as u64;
    }
    Ok(h.finalize().to_hex().to_string())
}

pub type Holders<'a> = &'a dyn Fn(&HashSet<(u32, u64)>) -> crate::sys::ProcFiles;

// ---------------------------------------------------------------- journal

/// One file as recorded: what must still hold for it to count as unchanged.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Side {
    pub ino: u64,
    pub meta: Meta,
    /// Known after a swap we observed; None after a crash (then the hash decides).
    pub ctime: Option<(i64, i64)>,
    /// BLAKE3 of the content, if known.
    pub hash: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    pub id: String,
    /// `swapping` (recorded before the swap), `held` (waiting for its grace period), `conflict`
    /// (both versions changed; only `--recover` resolves it), `done`.
    pub state: String,
    pub dev: u64,
    /// `ws:<name>`, `base:<name>` (also `base:<name>.warm`) or `checkout`.
    pub root: String,
    pub rel: PathBuf,
    /// The absolute path when it was recorded (informational).
    pub dst: PathBuf,
    /// The file in quarantine.
    pub q: Side,
    /// The file left at the path.
    pub d: Side,
    /// When the grace period started (ms since the epoch).
    pub since_ms: u64,
    #[serde(default)]
    pub note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub outcome: String,
}

pub fn root_key(r: &Root) -> String {
    match r.kind {
        Kind::Base => format!("base:{}", r.name),
        Kind::Workspace => format!("ws:{}", r.name),
        Kind::Checkout => "checkout".into(),
    }
}

/// Where an entry's path is now.
pub enum Where {
    Path(PathBuf),
    /// Its workspace or base was removed.
    Gone,
    /// Can't tell (e.g. the checkout isn't known to this process).
    Unknown,
}

pub struct Ctx<'a> {
    pub home: &'a Path,
    pub mnt: &'a Path,
    pub roots: &'a [Root],
}

impl Ctx<'_> {
    pub fn resolve(&self, e: &Entry) -> Where {
        let (kind, name) = match e.root.split_once(':') {
            Some(("ws", n)) => (Kind::Workspace, n),
            Some(("base", n)) => (Kind::Base, n),
            _ if e.root == "checkout" => (Kind::Checkout, ""),
            _ => return Where::Unknown,
        };
        if let Some(r) = self.roots.iter().find(|r| r.kind == kind && (kind == Kind::Checkout || r.name == name)) {
            return Where::Path(r.path.join(&e.rel));
        }
        let gone = |parent: &Path, child: &str| {
            parent.is_dir() && matches!(fs::symlink_metadata(parent.join(child)), Err(e) if e.kind() == io::ErrorKind::NotFound)
        };
        match kind {
            Kind::Workspace if gone(self.mnt, name) => Where::Gone,
            Kind::Base => {
                let bases = self.home.join("bases");
                let dir = if name.ends_with(".warm") { name.to_string() } else { format!("{name}.tree") };
                if gone(&bases, &dir) { Where::Gone } else { Where::Unknown }
            }
            _ => Where::Unknown,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    journal: String,
    v: u32,
    epoch: String,
    /// Ids below this were used (kept across compaction: ids are never reused).
    #[serde(default)]
    next: u64,
}

/// What a sweep did.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SweepReport {
    pub deleted: u64,
    pub deleted_bytes: u64,
    /// Changed in quarantine (or held for writing) with the path unchanged: swapped back.
    pub restored: u64,
    pub new_conflicts: u64,
    /// Due, but still open or mapped by some process.
    pub extended: u64,
    /// Clones left by a crash, removed.
    pub stale_clones: u64,
}

pub enum Restore {
    Restored,
    /// Both changed (recorded as a conflict).
    Conflict,
    /// The path no longer has the file we left there.
    DstChanged,
    Failed(io::Error),
}

/// The quarantine of one aivs home. Open it only with `dedup::lock` held.
pub struct Quarantine {
    pub dir: PathBuf,
    pub dirf: File,
    pub dev: u64,
    journal: File,
    epoch: String,
    n: u64,
    lines: usize,
    pub entries: BTreeMap<String, Entry>,
    /// Files of an unknown epoch (journal lost): never deleted automatically.
    pub orphans: Vec<String>,
    /// Entries already logged as extended (log once).
    pub extended_logged: HashSet<String>,
    pub log: Vec<String>,
    /// A record that could not be written since the last `sync` (reported by it).
    write_failed: Option<io::Error>,
}

fn cname(s: &str) -> CString {
    CString::new(s).expect("id without NUL")
}

impl Quarantine {
    /// Open (creating it if needed) and recover: see the module docs.
    pub fn open(home: &Path) -> Result<Quarantine> {
        let dir = home.join(DIR);
        if !home.is_dir() || (!dir.is_dir() && !crate::dedup::daemon_may_write()) {
            anyhow::bail!("no aivs home at {} (or it is being deleted)", home.display());
        }
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("create {}", dir.display())),
        }
        let dirf = open_dir(&dir).with_context(|| format!("open {}", dir.display()))?;
        let dev = dirf.metadata()?.dev_();
        let jp = dir.join(JOURNAL);
        let mut entries = BTreeMap::new();
        let mut epoch = None;
        let mut lines = 0;
        let mut next = 0u64;
        if let Ok(b) = fs::read(&jp) {
            for l in b.split(|&c| c == b'\n') {
                if l.is_empty() {
                    continue;
                }
                if epoch.is_none() {
                    if let Ok(h) = serde_json::from_slice::<Header>(l) {
                        if h.journal == HEADER {
                            epoch = Some(h.epoch);
                            next = h.next;
                        }
                    }
                    continue;
                }
                // A torn last line (crash while appending) is ignored: its swap never happened.
                if let Ok(e) = serde_json::from_slice::<Entry>(l) {
                    lines += 1;
                    if let Some(n) = e.id.rsplit_once('-').and_then(|(_, n)| n.parse::<u64>().ok()) {
                        next = next.max(n + 1);
                    }
                    if e.state == "done" {
                        entries.remove(&e.id);
                    } else {
                        entries.insert(e.id.clone(), e);
                    }
                }
            }
        }
        let fresh = epoch.is_none();
        let epoch = epoch.unwrap_or_else(|| format!("{:x}{:x}", now_ms(), std::process::id() & 0xffff));
        let journal = if fresh {
            if !crate::dedup::daemon_may_write() {
                anyhow::bail!("the aivs home or the repository is being deleted");
            }
            let tmp = dir.join(format!("{JOURNAL}.tmp"));
            let mut f = fs::OpenOptions::new().create(true).truncate(true).write(true).open(&tmp)?;
            f.write_all(serde_json::to_string(&Header { journal: HEADER.into(), v: 1, epoch: epoch.clone(), next: 0 })?.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            fs::rename(&tmp, &jp)?;
            dirf.sync_all()?;
            fs::OpenOptions::new().append(true).open(&jp)?
        } else {
            fs::OpenOptions::new().append(true).open(&jp)?
        };
        let mut q = Quarantine { dir, dirf, dev, journal, epoch, n: 0, lines, entries, orphans: vec![], extended_logged: HashSet::new(), log: vec![], write_failed: None };
        q.n = next;
        q.scan_files();
        Ok(q)
    }

    /// Match the files in the directory with the journal (recovery of clones and orphans).
    fn scan_files(&mut self) {
        let Ok(rd) = fs::read_dir(&self.dir) else { return };
        let pre = format!("{}-", self.epoch);
        let mut stale = vec![];
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name == JOURNAL || name.starts_with(&format!("{JOURNAL}.tmp")) {
                if name != JOURNAL {
                    let _ = fs::remove_file(e.path());
                }
                continue;
            }
            if let Some(n) = name.strip_prefix(&pre).and_then(|n| n.parse::<u64>().ok()) {
                self.n = self.n.max(n + 1);
                if !self.entries.contains_key(&name) {
                    stale.push(name);
                }
            } else {
                self.orphans.push(name);
            }
        }
        for name in stale {
            // Created, but its record never became durable, so it was never swapped: a clone.
            let _ = self.unlink(&name);
            self.log.push(format!("removed a clone left by an interrupted replacement ({name})"));
        }
        self.orphans.sort();
    }

    pub fn path(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    pub fn new_id(&mut self) -> String {
        self.n += 1;
        format!("{}-{}", self.epoch, self.n - 1)
    }

    pub fn stat(&self, id: &str) -> io::Result<Stat> {
        stat_at(&self.dirf, &cname(id))
    }

    pub fn open_file(&self, id: &str) -> io::Result<File> {
        open_at(Some(&self.dirf), &cname(id))
    }

    pub fn unlink(&self, id: &str) -> io::Result<()> {
        // SAFETY: valid fd and C string.
        if unsafe { libc::unlinkat(self.dirf.as_raw_fd(), cname(id).as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Exchange the quarantined file `id` with `name` in `dir`.
    pub fn swap(&self, id: &str, dir: &File, name: &CStr) -> io::Result<()> {
        swap_at(&self.dirf, &cname(id), dir, name)
    }

    /// Append `e` to the journal (durable after `sync`).
    pub fn record(&mut self, e: &Entry) {
        if let Ok(mut s) = serde_json::to_string(e) {
            s.push('\n');
            if let Err(err) = self.journal.write_all(s.as_bytes()) {
                self.log.push(format!("quarantine journal write failed: {err}"));
                self.write_failed.get_or_insert(err);
            }
            self.lines += 1;
        }
        if e.state == "done" {
            self.entries.remove(&e.id);
            self.extended_logged.remove(&e.id);
        } else {
            self.entries.insert(e.id.clone(), e.clone());
        }
    }

    pub fn done(&mut self, e: &Entry, outcome: &str) {
        let mut d = e.clone();
        d.state = "done".into();
        d.outcome = outcome.into();
        self.record(&d);
    }

    /// Make the records so far durable. An error if one of them could not be written (then no
    /// swap may rely on them).
    pub fn sync(&mut self) -> io::Result<()> {
        if let Some(e) = self.write_failed.take() {
            return Err(e);
        }
        self.journal.sync_data()?;
        if self.lines > 1000 && self.lines > 4 * self.entries.len() {
            self.compact()?;
        }
        Ok(())
    }

    /// Rewrite the journal with the live entries only (write, fsync, rename, fsync the directory).
    fn compact(&mut self) -> io::Result<()> {
        if !crate::dedup::daemon_may_write() {
            return Ok(()); // the home is being deleted: nothing to keep
        }
        let tmp = self.dir.join(format!("{JOURNAL}.tmp"));
        let mut f = fs::OpenOptions::new().create(true).truncate(true).write(true).open(&tmp)?;
        let mut b = serde_json::to_vec(&Header { journal: HEADER.into(), v: 1, epoch: self.epoch.clone(), next: self.n }).map_err(io::Error::other)?;
        b.push(b'\n');
        for e in self.entries.values() {
            b.extend(serde_json::to_vec(e).map_err(io::Error::other)?);
            b.push(b'\n');
        }
        f.write_all(&b)?;
        f.sync_all()?;
        fs::rename(&tmp, self.dir.join(JOURNAL))?;
        self.dirf.sync_all()?;
        self.journal = fs::OpenOptions::new().append(true).open(self.dir.join(JOURNAL))?;
        self.lines = self.entries.len();
        Ok(())
    }

    /// Is the file at `path` (opened relative to `dir`) still the one `side` describes?
    /// `deep`: also verify the hash when ctime and metadata already say so.
    fn same(&self, dir: Option<&File>, name: &CStr, side: &Side, deep: bool) -> (bool, Option<Stat>, Option<Meta>, Option<String>) {
        let Ok(f) = open_at(dir, name) else { return (false, None, None, None) };
        let Ok((m, st)) = meta_of(&f) else { return (false, None, None, None) };
        if st.ino != side.ino || st.mode & libc::S_IFMT as u32 != libc::S_IFREG as u32 {
            return (false, Some(st), Some(m), None);
        }
        if m != side.meta {
            return (false, Some(st), Some(m), None);
        }
        if side.ctime == Some(st.ctime) && !deep {
            return (true, Some(st), Some(m), None);
        }
        let Some(want) = &side.hash else { return (false, Some(st), Some(m), None) };
        let h = hash_fd(&f).ok();
        // Unchanged while hashing?
        let still = f.metadata().map(|x| Stat::of(&x).ctime == st.ctime).unwrap_or(false);
        (still && h.as_deref() == Some(want.as_str()), Some(st), Some(m), h)
    }

    /// Put the quarantined file of `e` back at `dst` if `dst` is still the file we left there
    /// (the sides are exchanged: the other file is now the quarantined one, with a new grace
    /// period). `qhash`: the quarantined file's current hash, if known.
    ///
    /// After the swap the file that was at `dst` is reachable only here: if it changed in the
    /// instant before the swap, or a process holds it for writing, both are kept (`Conflict`).
    pub fn restore(&mut self, e: &mut Entry, dst: &Path, qhash: Option<String>, holders: Holders) -> Restore {
        let (Some(parent), Some(name)) = (dst.parent(), dst.file_name()) else { return Restore::DstChanged };
        let Ok(dirf) = open_dir(parent) else { return Restore::DstChanged };
        let name = CString::new(name.as_bytes()).unwrap();
        let (ok, dst0, _, dhash) = self.same(Some(&dirf), &name, &e.d, false);
        if !ok {
            return Restore::DstChanged;
        }
        let key = HashSet::from([(e.dev as u32, e.d.ino)]);
        // A last look right before the swap (any write or metadata change moves the ctime). Who
        // holds the file at `dst` is checked after the swap, when it is reachable only here: a
        // check before would make the swap later, and every millisecond the path has the wrong
        // file is one where a write to the path makes a conflict.
        let c0 = dst0.map(|s| s.ctime);
        if stat_at(&dirf, &name).map(|s| (s.ino, Some(s.ctime))).ok() != Some((e.d.ino, c0)) {
            return Restore::DstChanged;
        }
        dedup::hook::at("before_restore", dst, &self.path(&e.id));
        if let Err(err) = self.swap(&e.id, &dirf, &name) {
            return Restore::Failed(err);
        }
        dedup::hook::at("after_restore_swap", dst, &self.path(&e.id));
        dedup::hook::trace(&mut self.log, || format!("restore swapped {} (quarantine {} <-> {})", dst.display(), e.q.ino, e.d.ino));
        let qs = self.stat(&e.id);
        if qs.as_ref().map(|s| s.ino).ok() != Some(e.d.ino) {
            // Something else was put at the path in the meantime: undo.
            let back = stat_at(&dirf, &name).map(|s| s.ino).ok() == Some(e.q.ino) && self.swap(&e.id, &dirf, &name).is_ok();
            if back && self.stat(&e.id).map(|s| s.ino).ok() == Some(e.q.ino) {
                return Restore::DstChanged;
            }
            e.state = "conflict".into();
            e.note = format!("an unknown file was swapped into quarantine while restoring {}", dst.display());
            if let Ok(f) = self.open_file(&e.id) {
                if let Ok((m, st)) = meta_of(&f) {
                    e.q = Side { ino: st.ino, meta: m, ctime: Some(st.ctime), hash: None };
                }
            }
            self.record(e);
            return Restore::DstChanged;
        }
        let qs = qs.unwrap();
        let now_dst = open_at(Some(&dirf), &name).and_then(|f| meta_of(&f));
        // What we just moved into quarantine must be what we checked (a write in the instant
        // between the last look and the swap, or a writer that opened it just before) — else both
        // changed: keep both.
        let want = e.d.hash.clone().or(dhash.clone());
        let moved = self.open_file(&e.id).and_then(|f| Ok((meta_of(&f)?, hash_fd(&f)?)));
        let intact = matches!(&moved, Ok(((m, _), h)) if *m == e.d.meta && want.as_deref().is_none_or(|w| w == h.as_str()));
        if !intact || holders(&key).open.get(&(e.dev as u32, e.d.ino)).is_some_and(|a| a.write) {
            let old_q = e.q.clone();
            if let Ok(((m, st), h)) = moved {
                e.q = Side { ino: st.ino, meta: m, ctime: Some(st.ctime), hash: Some(h) };
            }
            e.d = match &now_dst {
                Ok((m, st)) => Side { ino: st.ino, meta: m.clone(), ctime: Some(st.ctime), hash: qhash },
                Err(_) => Side { ctime: None, hash: None, ..old_q },
            };
            e.state = "conflict".into();
            e.note = format!("{} was written to while the replaced file, also changed, was being put back; the version at the path is the replaced file's", dst.display());
            self.record(e);
            return Restore::Conflict;
        }
        let old_q = e.q.clone();
        let mut newq = e.d.clone();
        newq.ctime = Some(qs.ctime);
        newq.hash = newq.hash.or(dhash);
        if newq.hash.is_none() {
            newq.hash = self.open_file(&e.id).and_then(|f| hash_fd(&f)).ok();
        }
        e.q = newq;
        e.d = match now_dst {
            Ok((m, st)) => Side { ino: st.ino, meta: m, ctime: Some(st.ctime), hash: qhash },
            Err(_) => Side { ctime: None, hash: None, ..old_q },
        };
        e.state = "held".into();
        e.since_ms = now_ms();
        self.record(e);
        Restore::Restored
    }

    /// Re-check every entry: restore, delete or extend (module docs). `grace`: before the low-disk
    /// adjustment. `holders`: enumerates which of the given inodes processes hold (read, write).
    pub fn sweep(&mut self, ctx: &Ctx, grace: Duration, holders: Holders) -> SweepReport {
        let mut rep = SweepReport::default();
        let grace = effective_grace(&self.dir, grace);
        let now = now_ms();
        let ids: Vec<String> = self.entries.keys().cloned().collect();
        // Who holds the entries that are due (one enumeration per sweep).
        let due: HashSet<(u32, u64)> = self
            .entries
            .values()
            .filter(|e| e.state != "conflict" && now.saturating_sub(e.since_ms) >= grace.as_millis() as u64)
            .map(|e| (e.dev as u32, e.q.ino))
            .collect();
        let held = if due.is_empty() { Default::default() } else { holders(&due) };
        for id in ids {
            let Some(mut e) = self.entries.get(&id).cloned() else { continue };
            dedup::hook::at("sweep", &e.dst, &self.path(&id));
            let qs = match self.stat(&id) {
                Ok(s) => s,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    self.done(&e, "missing");
                    continue;
                }
                Err(_) => continue,
            };
            if e.state == "conflict" {
                continue;
            }
            if qs.ino != e.q.ino {
                if qs.ino == e.d.ino {
                    // Interrupted in the middle of a swap: the sides are the other way round.
                    std::mem::swap(&mut e.q, &mut e.d);
                    e.q.ctime = None;
                    e.d.ctime = None;
                    e.state = "held".into();
                    e.since_ms = now;
                    self.record(&e);
                } else {
                    e.state = "conflict".into();
                    e.note = "an unknown file is in quarantine under this id".into();
                    self.record(&e);
                    rep.new_conflicts += 1;
                    self.log.push(format!("conflict: unknown file {} (for {})", self.path(&id).display(), e.dst.display()));
                    continue;
                }
            }
            if e.state == "swapping" {
                // Recorded before a swap that a crash interrupted.
                e.state = "held".into();
                e.q.ctime = None;
                e.d.ctime = None;
                e.since_ms = now;
                self.record(&e);
                self.log.push(format!("recovered an interrupted replacement of {}", e.dst.display()));
            }
            let is_due = now.saturating_sub(e.since_ms) >= grace.as_millis() as u64;
            let (same, st, _, qhash) = self.same(Some(&self.dirf), &cname(&id), &e.q, is_due);
            // The quarantined file's content now, if known.
            let qhash = if same { e.q.hash.clone() } else { qhash };
            let access = held.open.get(&(e.dev as u32, e.q.ino)).copied();
            let writer = access.is_some_and(|a| a.write);
            if !same || writer {
                match ctx.resolve(&e) {
                    Where::Path(p) => match self.restore(&mut e, &p, qhash.clone(), holders) {
                        Restore::Restored => {
                            rep.restored += 1;
                            self.log.push(format!(
                                "restored {}: {} after it was replaced",
                                p.display(),
                                if same { "a process held the replaced file open for writing" } else { "the replaced file was written to" }
                            ));
                        }
                        Restore::Conflict => {
                            rep.new_conflicts += 1;
                            self.log.push(format!("conflict: {} (`jj aivs dedup --recover`)", e.note));
                        }
                        Restore::DstChanged if !same => {
                            if e.state != "conflict" {
                                e.state = "conflict".into();
                                e.note = format!("both {} and the replaced file in quarantine changed ({})", p.display(), describe_change(&e.q, st.as_ref(), qhash.as_deref()));
                                self.record(&e);
                                rep.new_conflicts += 1;
                                self.log.push(format!("conflict: {} (`jj aivs dedup --recover`)", e.note));
                            }
                        }
                        Restore::DstChanged => {
                            rep.extended += 1;
                        }
                        Restore::Failed(err) => {
                            self.log.push(format!("restoring {} failed: {err}; kept in quarantine", p.display()));
                        }
                    },
                    Where::Gone if !same => {
                        e.state = "conflict".into();
                        e.note = format!("the replaced file changed, and its workspace or base ({}) was removed", e.root);
                        self.record(&e);
                        rep.new_conflicts += 1;
                        self.log.push(format!("conflict: {} ({})", e.note, e.dst.display()));
                    }
                    _ => {}
                }
                continue;
            }
            if !is_due {
                if e.q.ctime.is_none() {
                    // Verified by hash: from now on the ctime is the baseline.
                    if let Some(st) = st {
                        e.q.ctime = Some(st.ctime);
                        self.record(&e);
                    }
                }
                continue;
            }
            if access.is_some() {
                rep.extended += 1;
                if self.extended_logged.insert(id.clone()) {
                    self.log.push(format!("{} still open in some process after the grace period: kept", e.dst.display()));
                }
                continue;
            }
            dedup::hook::at("before_delete", &e.dst, &self.path(&id));
            // Last look (the hook may have waited), then delete.
            if self.stat(&id).map(|s| Some(s.ctime) == e.q.ctime.or(st.map(|s| s.ctime)) && s.ino == e.q.ino).unwrap_or(false) && self.unlink(&id).is_ok() {
                rep.deleted += 1;
                rep.deleted_bytes += e.q.meta.size;
                self.done(&e, "deleted");
            }
        }
        if let Err(err) = self.sync() {
            self.log.push(format!("quarantine journal sync failed: {err}"));
        }
        rep
    }

    /// Delete every entry of root `key` (its tree was removed by the user).
    pub fn discard_root(&mut self, key: &str) -> usize {
        let ids: Vec<String> = self.entries.values().filter(|e| e.root == key).map(|e| e.id.clone()).collect();
        for id in &ids {
            let e = self.entries[id].clone();
            let _ = self.unlink(id);
            self.done(&e, "root_removed");
        }
        let _ = self.sync();
        ids.len()
    }

    /// `--recover --discard ID`: delete the quarantined file (an entry or an orphan).
    pub fn discard(&mut self, id: &str) -> Result<String> {
        if let Some(e) = self.entries.get(id).cloned() {
            match self.unlink(id) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err).with_context(|| format!("remove {}", self.path(id).display())),
            }
            self.done(&e, "discarded");
            self.sync()?;
            return Ok(format!("discarded the quarantined version of {}", e.dst.display()));
        }
        if let Some(i) = self.orphans.iter().position(|o| o == id) {
            self.unlink(id).with_context(|| format!("remove {}", self.path(id).display()))?;
            self.orphans.remove(i);
            return Ok(format!("discarded orphan {}", self.path(id).display()));
        }
        anyhow::bail!("no quarantine entry {id} (`jj aivs dedup --recover` lists them)")
    }

    /// `--recover --restore ID`: put the quarantined version at its path. What was at the path
    /// takes its place in quarantine (nothing is overwritten; `--discard ID` deletes it).
    pub fn restore_cmd(&mut self, id: &str, ctx: &Ctx) -> Result<String> {
        let mut e = self.entries.get(id).cloned().with_context(|| format!("no quarantine entry {id} (`jj aivs dedup --recover` lists them)"))?;
        let Where::Path(dst) = ctx.resolve(&e) else { anyhow::bail!("the workspace or base of {} is gone; `--discard {id}` deletes the quarantined file", e.dst.display()) };
        let parent = dst.parent().context("path")?;
        let dirf = open_dir(parent).with_context(|| format!("open {}", parent.display()))?;
        let name = CString::new(dst.file_name().context("path")?.as_bytes())?;
        let qf = self.open_file(id).with_context(|| format!("open {}", self.path(id).display()))?;
        let (qm, qst) = meta_of(&qf)?;
        let qhash = hash_fd(&qf).ok();
        match stat_at(&dirf, &name) {
            Ok(s) if s.mode & libc::S_IFMT as u32 == libc::S_IFREG as u32 => {
                self.swap(id, &dirf, &name).with_context(|| format!("swap {} and {}", self.path(id).display(), dst.display()))?;
                let f = self.open_file(id)?;
                let (m, st) = meta_of(&f)?;
                let h = hash_fd(&f).ok();
                e.q = Side { ino: st.ino, meta: m, ctime: Some(st.ctime), hash: h };
                e.d = Side { ino: qst.ino, meta: qm, ctime: None, hash: qhash };
                e.state = "conflict".into();
                e.note = format!("restored by --recover; the version that was at {} is kept here (`--discard {id}`)", dst.display());
                self.record(&e);
                self.sync()?;
                Ok(format!("restored {} from quarantine; the version that was there is kept in quarantine as {id}", dst.display()))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // Nothing at the path: move it there (never over something that appears meanwhile).
                // SAFETY: valid fds and C strings.
                let r = unsafe { libc::renameatx_np(self.dirf.as_raw_fd(), cname(id).as_ptr(), dirf.as_raw_fd(), name.as_ptr(), libc::RENAME_EXCL) };
                if r != 0 {
                    return Err(io::Error::last_os_error()).with_context(|| format!("move to {}", dst.display()));
                }
                self.done(&e, "restored_by_user");
                self.sync()?;
                Ok(format!("restored {} from quarantine", dst.display()))
            }
            Ok(_) => anyhow::bail!("{} is not a regular file now; not touched", dst.display()),
            Err(err) => Err(err).with_context(|| format!("stat {}", dst.display())),
        }
    }

    pub fn summary(&self) -> Summary {
        summarize(self.entries.values(), self.orphans.clone(), &self.dir)
    }
}

trait DevExt {
    fn dev_(&self) -> u64;
}
impl DevExt for fs::Metadata {
    fn dev_(&self) -> u64 {
        std::os::unix::fs::MetadataExt::dev(self)
    }
}

/// What changed in a quarantined file, for conflict notes.
fn describe_change(want: &Side, st: Option<&Stat>, hash: Option<&str>) -> String {
    let Some(st) = st else { return "gone or not a regular file".into() };
    let mut v = vec![];
    if st.ino != want.ino {
        v.push("another inode".to_string());
    }
    if st.size != want.meta.size {
        v.push(format!("size {} -> {}", want.meta.size, st.size));
    }
    if st.mtime != want.meta.mtime {
        v.push("mtime".into());
    }
    if st.mode != want.meta.mode {
        v.push(format!("mode {:o} -> {:o}", want.meta.mode & 0o7777, st.mode & 0o7777));
    }
    if st.nlink != want.meta.nlink {
        v.push(format!("links {} -> {}", want.meta.nlink, st.nlink));
    }
    if hash.is_some() && hash != want.hash.as_deref() {
        v.push("content".into());
    }
    if v.is_empty() {
        v.push("metadata (xattrs, ACL or flags)".into());
    }
    v.join(", ")
}

/// The grace period, shortened to `LOW_DISK_GRACE` when the volume is nearly full.
pub fn effective_grace(dir: &Path, grace: Duration) -> Duration {
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else { return grace };
    // SAFETY: plain data, filled by statfs.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return grace;
    }
    let free = s.f_bavail * s.f_bsize as u64;
    let total = s.f_blocks * s.f_bsize as u64;
    if free < LOW_FREE_BYTES || free.saturating_mul(100) < total.saturating_mul(LOW_FREE_PCT) {
        grace.min(LOW_DISK_GRACE)
    } else {
        grace
    }
}

// ---------------------------------------------------------------- status

#[derive(Serialize, Debug, Clone)]
pub struct EntryInfo {
    pub id: String,
    pub path: PathBuf,
    pub quarantined: PathBuf,
    pub state: String,
    pub size: u64,
    pub since_ms: u64,
    pub note: String,
}

/// For `jj aivs status`, `jj workspace list --aivs`, JSON and maint.json.
#[derive(Serialize, Debug, Clone, Default)]
pub struct Summary {
    /// Files waiting in quarantine (their bytes are still on disk).
    pub files: usize,
    pub bytes: u64,
    pub conflicts: usize,
    /// Conflicts and orphans, with their paths (`jj aivs dedup --recover`).
    pub attention: Vec<EntryInfo>,
    pub orphans: Vec<PathBuf>,
}

fn summarize<'a>(es: impl Iterator<Item = &'a Entry>, orphans: Vec<String>, dir: &Path) -> Summary {
    let mut s = Summary::default();
    for e in es {
        s.files += 1;
        s.bytes += e.q.meta.size;
        if e.state == "conflict" {
            s.conflicts += 1;
            s.attention.push(EntryInfo { id: e.id.clone(), path: e.dst.clone(), quarantined: dir.join(&e.id), state: e.state.clone(), size: e.q.meta.size, since_ms: e.since_ms, note: e.note.clone() });
        }
    }
    s.orphans = orphans.iter().map(|o| dir.join(o)).collect();
    s
}

/// Read-only (no lock, nothing recovered): what the journal says now.
pub fn read_summary(home: &Path) -> Option<Summary> {
    let dir = home.join(DIR);
    let b = fs::read(dir.join(JOURNAL)).ok()?;
    let mut epoch = None;
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    for l in b.split(|&c| c == b'\n').filter(|l| !l.is_empty()) {
        if epoch.is_none() {
            epoch = serde_json::from_slice::<Header>(l).ok().map(|h| h.epoch);
            continue;
        }
        if let Ok(e) = serde_json::from_slice::<Entry>(l) {
            if e.state == "done" {
                entries.remove(&e.id);
            } else {
                entries.insert(e.id.clone(), e);
            }
        }
    }
    let pre = format!("{}-", epoch.unwrap_or_default());
    let orphans: Vec<String> = fs::read_dir(&dir)
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != JOURNAL && !n.starts_with(JOURNAL) && !n.starts_with(&pre)).collect())
        .unwrap_or_default();
    // Entries whose file is already gone are not counted.
    let live: Vec<&Entry> = entries.values().filter(|e| fs::symlink_metadata(dir.join(&e.id)).is_ok()).collect();
    Some(summarize(live.into_iter(), orphans, &dir))
}

/// One line for `jj aivs status`; None when the quarantine is empty.
pub fn describe(home: &Path) -> Option<String> {
    let s = read_summary(home)?;
    if s.files == 0 && s.orphans.is_empty() {
        return None;
    }
    let mut v = vec![format!("{} replaced files ({}) wait for their grace period", s.files - s.conflicts, crate::ops::human(s.bytes))];
    if s.conflicts > 0 {
        v.push(format!("{} CONFLICTS (a replaced file and its path both changed): `jj aivs dedup --recover`", s.conflicts));
        for a in &s.attention {
            v.push(format!("  {} -> {} [{}]", a.path.display(), a.quarantined.display(), a.id));
        }
    }
    if !s.orphans.is_empty() {
        v.push(format!("{} unknown files in {} (`jj aivs dedup --recover`)", s.orphans.len(), home.join(DIR).display()));
    }
    Some(v.join("; "))
}

/// `jj workspace forget` / `jj aivs base rm`: drop the entries of a removed root, if the dedup lock
/// is free (otherwise the sweep handles them).
pub fn discard_root(home: &Path, key: &str) {
    if !home.join(DIR).join(JOURNAL).is_file() {
        return;
    }
    let Some(_l) = dedup::try_lock(home) else { return };
    if let Ok(mut q) = Quarantine::open(home) {
        q.discard_root(key);
    }
}
