//! Content-addressed object store (blobs and tree objects share one namespace: BLAKE3 of content).
//!
//! Layout under `<home>/store`:
//!   objects/<2 hex>/<62 hex>   large objects (>= PACK_THRESHOLD), one immutable file each (mode 0444)
//!   packs/<name>.dat           small objects and trees, appended back to back (no 4 KiB rounding)
//!   packs/<name>.idx           48-byte records (hash, offset, len, unix time) for the .dat
//!   tmp/                       per-workspace upper files (mutable, not yet committed)
//!
//! Invariant: an object is stored at most once (a hash is either loose or in exactly one pack
//! record that the index points at). Loose insertion is `link(tmp, objects/..)`, which fails with
//! EEXIST when the content is already there. Packed insertion checks the in-memory index under the
//! writer lock. Every process that writes gets its own pack files, so a daemon and an offline
//! `aivs import` never append to the same file. Packs are reclaimed by compaction (live records are
//! copied into a fresh pack, then the old pack is deleted; open readers keep their fd).

use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub type Hash = [u8; 32];

pub fn hex(h: &Hash) -> String {
    let mut s = String::with_capacity(64);
    for b in h {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn unhex(s: &str) -> Option<Hash> {
    if s.len() != 64 {
        return None;
    }
    let mut h = [0u8; 32];
    for i in 0..32 {
        h[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(h)
}

pub fn hash_bytes(b: &[u8]) -> Hash {
    *blake3::hash(b).as_bytes()
}

/// Objects smaller than this go into packs; larger ones are loose files.
pub const PACK_THRESHOLD: u64 = 64 * 1024;
/// Start a new pack once the active one reaches this size.
const PACK_ROLL: u64 = 64 << 20;
const IDX_REC: usize = 48;
/// Files at or above this size are hashed in parallel (rayon, multithreaded BLAKE3).
const PARALLEL_HASH_MIN: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loc {
    pub pack: u32,
    pub off: u64,
    pub len: u32,
}

pub struct PackFile {
    pub id: u32,
    pub name: String,
    pub dat: File,
    /// How many bytes of the .idx have been loaded (packs written by other processes can grow).
    idx_loaded: AtomicU64,
    own: bool,
}

#[derive(Default)]
struct Inner {
    index: HashMap<Hash, Loc>,
    packs: HashMap<u32, Arc<PackFile>>,
    by_name: HashMap<String, u32>,
    next_id: u32,
    /// Index records whose hash was already indexed elsewhere (should stay 0).
    dup_records: u64,
}

struct Active {
    pack: Arc<PackFile>,
    idx: File,
    end: u64,
}

#[derive(Default)]
struct Writer {
    active: Option<Active>,
}

pub struct Store {
    pub root: PathBuf,
    tmp_counter: AtomicU64,
    inner: RwLock<Inner>,
    writer: Mutex<Writer>,
    /// gc epoch: while a gc runs, every object stored or re-referenced (dedup hit) is recorded
    /// here and survives that gc's sweep, whatever the mark phase saw (see `touch`, `sweep`).
    gc_active: std::sync::atomic::AtomicBool,
    gc_new: Mutex<HashSet<Hash>>,
}

/// An opened object: either its own file or a slice of a pack file.
pub enum Obj {
    Loose(File),
    Packed { pack: Arc<PackFile>, off: u64, len: u64 },
}

impl Obj {
    pub fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        match self {
            Obj::Loose(f) => f.read_at(buf, off),
            Obj::Packed { pack, off: base, len } => {
                if off >= *len {
                    return Ok(0);
                }
                let n = (buf.len() as u64).min(len - off) as usize;
                pack.dat.read_at(&mut buf[..n], base + off)
            }
        }
    }

    pub fn read_all(&self) -> io::Result<Vec<u8>> {
        match self {
            Obj::Loose(f) => {
                let mut v = Vec::new();
                (&*f).read_to_end(&mut v)?;
                Ok(v)
            }
            Obj::Packed { pack, off, len } => {
                let mut v = vec![0u8; *len as usize];
                pack.dat.read_exact_at(&mut v, *off)?;
                Ok(v)
            }
        }
    }
}

pub enum Place {
    Loose(PathBuf),
    Packed(#[allow(dead_code)] Loc),
}

pub struct ObjInfo {
    pub hash: Hash,
    pub len: u64,
    /// Bytes this object occupies on disk (blocks for loose files, record length for packed).
    pub alloc: u64,
    pub place: Place,
    /// (st_dev, st_ino) of a loose object file ((0, 0) for packed objects).
    pub file_id: (u64, u64),
}

pub struct PackStat {
    pub name: String,
    pub size: u64,
    pub alloc: u64,
}

fn now_secs() -> u32 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0)
}

impl Store {
    pub fn open(root: &Path) -> io::Result<Store> {
        fs::create_dir_all(root.join("objects"))?;
        fs::create_dir_all(root.join("packs"))?;
        fs::create_dir_all(root.join("tmp"))?;
        let st = Store {
            root: root.to_path_buf(),
            tmp_counter: AtomicU64::new(0),
            inner: RwLock::new(Inner::default()),
            writer: Mutex::new(Writer::default()),
            gc_active: std::sync::atomic::AtomicBool::new(false),
            gc_new: Mutex::new(HashSet::new()),
        };
        st.refresh()?;
        Ok(st)
    }

    pub fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    pub fn packs_dir(&self) -> PathBuf {
        self.root.join("packs")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn loose_path(&self, h: &Hash) -> PathBuf {
        let x = hex(h);
        self.root.join("objects").join(&x[..2]).join(&x[2..])
    }

    /// Record that `h` is (re)referenced now. Must be called *before* checking whether the object
    /// exists (`has*`) on every path that creates a reference to an object: if a gc epoch is open,
    /// the sweep then either sees the hash here and keeps the object, or has already deleted it,
    /// in which case the existence check that follows fails and the caller stores it again.
    pub fn touch(&self, h: &Hash) {
        if self.gc_active.load(Ordering::SeqCst) {
            self.gc_new.lock().insert(*h);
        }
    }

    /// Open a gc epoch: from now until `end_gc_epoch`, `touch`ed objects are never swept.
    /// The caller must make sure no reference-creating operation is half done (the daemon holds
    /// its gc lock exclusively around this call).
    pub fn begin_gc_epoch(&self) {
        self.gc_new.lock().clear();
        self.gc_active.store(true, Ordering::SeqCst);
    }

    /// Close the gc epoch; returns how many objects were touched during it.
    pub fn end_gc_epoch(&self) -> usize {
        let mut g = self.gc_new.lock();
        self.gc_active.store(false, Ordering::SeqCst);
        let n = g.len();
        g.clear();
        n
    }

    /// Load pack indexes that appeared (or grew) since the last call, e.g. written by `aivs import`.
    pub fn refresh(&self) -> io::Result<()> {
        let mut names: Vec<String> = vec![];
        for e in fs::read_dir(self.packs_dir())? {
            let n = e?.file_name().to_string_lossy().to_string();
            if let Some(stem) = n.strip_suffix(".idx") {
                names.push(stem.to_string());
            }
        }
        names.sort();
        let mut inner = self.inner.write();
        for name in names {
            let pack = match inner.by_name.get(&name) {
                Some(id) => inner.packs[id].clone(),
                None => {
                    let dat = match File::open(self.packs_dir().join(format!("{name}.dat"))) {
                        Ok(f) => f,
                        Err(_) => continue,
                    };
                    let id = inner.next_id;
                    inner.next_id += 1;
                    let p = Arc::new(PackFile { id, name: name.clone(), dat, idx_loaded: AtomicU64::new(0), own: false });
                    inner.packs.insert(id, p.clone());
                    inner.by_name.insert(name.clone(), id);
                    p
                }
            };
            if pack.own {
                continue;
            }
            let idx = fs::read(self.packs_dir().join(format!("{name}.idx")))?;
            let dat_len = pack.dat.metadata()?.len();
            let from = pack.idx_loaded.load(Ordering::Relaxed) as usize;
            let mut p = from;
            while p + IDX_REC <= idx.len() {
                let r = &idx[p..p + IDX_REC];
                let h: Hash = r[..32].try_into().unwrap();
                let off = u64::from_le_bytes(r[32..40].try_into().unwrap());
                let len = u32::from_le_bytes(r[40..44].try_into().unwrap());
                if off + len as u64 > dat_len {
                    break; // record written before its data was flushed (crash or in progress)
                }
                p += IDX_REC;
                match inner.index.get(&h) {
                    Some(l) if l.pack != pack.id || l.off != off => inner.dup_records += 1,
                    Some(_) => {}
                    None => {
                        inner.index.insert(h, Loc { pack: pack.id, off, len });
                    }
                }
            }
            pack.idx_loaded.store(p as u64, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn dup_records(&self) -> u64 {
        self.inner.read().dup_records
    }

    pub fn has(&self, h: &Hash) -> bool {
        self.inner.read().index.contains_key(h) || self.loose_path(h).exists()
    }

    /// Like `has`, but objects below the pack threshold are only ever packed, so no stat().
    pub fn has_sized(&self, h: &Hash, len: u64) -> bool {
        if len < PACK_THRESHOLD {
            self.inner.read().index.contains_key(h)
        } else {
            self.has(h)
        }
    }

    pub fn is_packed(&self, h: &Hash) -> bool {
        self.inner.read().index.contains_key(h)
    }

    pub fn open_obj(&self, h: &Hash) -> io::Result<Obj> {
        {
            let inner = self.inner.read();
            if let Some(l) = inner.index.get(h) {
                let pack = inner.packs[&l.pack].clone();
                return Ok(Obj::Packed { pack, off: l.off, len: l.len as u64 });
            }
        }
        Ok(Obj::Loose(File::open(self.loose_path(h))?))
    }

    pub fn read(&self, h: &Hash) -> io::Result<Vec<u8>> {
        self.open_obj(h)?.read_all()
    }

    /// Size of a stored object, if present.
    #[allow(dead_code)]
    pub fn obj_len(&self, h: &Hash) -> Option<u64> {
        if let Some(l) = self.inner.read().index.get(h) {
            return Some(l.len as u64);
        }
        fs::metadata(self.loose_path(h)).ok().map(|m| m.len())
    }

    /// A fresh, unique temp path inside the store (same filesystem as objects/).
    pub fn new_tmp_path(&self, tag: &str) -> PathBuf {
        let n = self.tmp_counter.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        self.tmp_dir().join(format!("{tag}-{pid}-{nanos:x}-{n}"))
    }

    pub fn hash_file(path: &Path) -> io::Result<(Hash, u64)> {
        let (h, len, _) = Self::hash_file_keep(path)?;
        Ok((h, len))
    }

    /// Hash a file; small files (packable) are returned in memory too, so they are read once.
    pub fn hash_file_keep(path: &Path) -> io::Result<(Hash, u64, Option<Vec<u8>>)> {
        let len = fs::metadata(path)?.len();
        if len >= PARALLEL_HASH_MIN {
            // read(), not mmap: the daemon hashes upper files that a writer may truncate at any
            // moment (reopen with O_TRUNC); a mapping would then fault with SIGBUS and kill the
            // daemon. A short read just yields a hash the commit rejects (length check).
            let mut f = File::open(path)?;
            let mut hasher = blake3::Hasher::new();
            let mut buf = vec![0u8; 8 << 20];
            let mut total = 0u64;
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update_rayon(&buf[..n]);
                total += n as u64;
            }
            return Ok((*hasher.finalize().as_bytes(), total, None));
        }
        let mut buf = Vec::with_capacity(len as usize);
        File::open(path)?.read_to_end(&mut buf)?;
        let h = hash_bytes(&buf);
        let len = buf.len() as u64;
        Ok((h, len, if len < PACK_THRESHOLD { Some(buf) } else { None }))
    }

    /// Append a small object to this process's active pack unless present. Returns true if added.
    fn put_packed(&self, h: &Hash, data: &[u8]) -> io::Result<bool> {
        let mut w = self.writer.lock();
        if self.has_sized(h, data.len() as u64) {
            return Ok(false);
        }
        let need_new = match &w.active {
            None => true,
            Some(a) => a.end + data.len() as u64 > PACK_ROLL && a.end > 0,
        };
        if need_new {
            w.active = Some(self.new_pack()?);
        }
        let a = w.active.as_mut().unwrap();
        let off = a.end;
        a.pack.dat.write_all_at(data, off)?;
        let mut rec = [0u8; IDX_REC];
        rec[..32].copy_from_slice(h);
        rec[32..40].copy_from_slice(&off.to_le_bytes());
        rec[40..44].copy_from_slice(&(data.len() as u32).to_le_bytes());
        rec[44..48].copy_from_slice(&now_secs().to_le_bytes());
        a.idx.write_all(&rec)?;
        a.end += data.len() as u64;
        self.inner.write().index.insert(*h, Loc { pack: a.pack.id, off, len: data.len() as u32 });
        Ok(true)
    }

    fn new_pack(&self) -> io::Result<Active> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("pack-{nanos:x}-{}", std::process::id());
        let dat_path = self.packs_dir().join(format!("{name}.dat"));
        let dat = OpenOptions::new().read(true).write(true).create_new(true).open(&dat_path)?;
        let idx = OpenOptions::new().append(true).create_new(true).open(self.packs_dir().join(format!("{name}.idx")))?;
        let mut inner = self.inner.write();
        let id = inner.next_id;
        inner.next_id += 1;
        let pack = Arc::new(PackFile { id, name: name.clone(), dat, idx_loaded: AtomicU64::new(0), own: true });
        inner.packs.insert(id, pack.clone());
        inner.by_name.insert(name, id);
        Ok(Active { pack, idx, end: 0 })
    }

    /// Store a byte string (tree objects, small files). Returns (hash, newly stored).
    pub fn put(&self, data: &[u8]) -> io::Result<(Hash, bool)> {
        let h = hash_bytes(data);
        self.touch(&h);
        if self.has_sized(&h, data.len() as u64) {
            return Ok((h, false));
        }
        if (data.len() as u64) < PACK_THRESHOLD {
            return Ok((h, self.put_packed(&h, data)?));
        }
        let tmp = self.new_tmp_path("put");
        fs::write(&tmp, data)?;
        Ok((h, self.adopt_loose(&tmp, &h)?))
    }

    fn adopt_loose(&self, tmp: &Path, h: &Hash) -> io::Result<bool> {
        let dst = self.loose_path(h);
        if dst.exists() {
            let _ = fs::remove_file(tmp);
            return Ok(false);
        }
        fs::create_dir_all(dst.parent().unwrap())?;
        // Make it read-only before publishing; objects are immutable.
        let mut perm = fs::metadata(tmp)?.permissions();
        perm.set_mode(0o444);
        fs::set_permissions(tmp, perm)?;
        let created = match fs::hard_link(tmp, &dst) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(e),
        };
        let _ = fs::remove_file(tmp);
        Ok(created)
    }

    /// Move a finished temp file into the store under `h` (which must be its content hash).
    /// `data` is the content if the caller already has it in memory (small files).
    /// Returns true if a new object was created, false if the content was already present
    /// (the temp file is removed either way).
    pub fn adopt(&self, tmp: &Path, h: &Hash, len: u64, data: Option<&[u8]>) -> io::Result<bool> {
        self.touch(h);
        if len < PACK_THRESHOLD {
            if self.has_sized(h, len) {
                let _ = fs::remove_file(tmp);
                return Ok(false);
            }
            let owned;
            let bytes = match data {
                Some(d) => d,
                None => {
                    owned = fs::read(tmp)?;
                    &owned[..]
                }
            };
            if bytes.len() as u64 != len || hash_bytes(bytes) != *h {
                return Err(io::Error::other("content changed while committing"));
            }
            let created = self.put_packed(h, bytes)?;
            let _ = fs::remove_file(tmp);
            return Ok(created);
        }
        if self.is_packed(h) {
            let _ = fs::remove_file(tmp);
            return Ok(false);
        }
        self.adopt_loose(tmp, h)
    }

    /// Import an external file: hash it and store it if absent. With `consume`, the source file
    /// is moved into the store (rename, no copy) or deleted on a dedup hit, so no native copy is
    /// left behind. Returns (hash, len, newly stored).
    pub fn insert_file(&self, src: &Path, consume: bool) -> io::Result<(Hash, u64, bool)> {
        let (h, len, data) = Self::hash_file_keep(src)?;
        self.touch(&h);
        if self.has_sized(&h, len) {
            if consume {
                fs::remove_file(src)?;
            }
            return Ok((h, len, false));
        }
        if let Some(d) = data {
            let created = self.put_packed(&h, &d)?;
            if consume {
                fs::remove_file(src)?;
            }
            return Ok((h, len, created));
        }
        let tmp = self.new_tmp_path("import");
        if consume {
            if fs::rename(src, &tmp).is_err() {
                fs::copy(src, &tmp)?;
                fs::remove_file(src)?;
            }
        } else {
            fs::copy(src, &tmp)?;
        }
        let created = self.adopt_loose(&tmp, &h)?;
        Ok((h, len, created))
    }

    /// Every stored object (loose and packed).
    pub fn list_objects(&self) -> io::Result<Vec<ObjInfo>> {
        let mut out = Vec::new();
        for d in fs::read_dir(self.objects_dir())? {
            let d = d?;
            let prefix = d.file_name().to_string_lossy().to_string();
            for f in fs::read_dir(d.path())? {
                let f = f?;
                let name = format!("{prefix}{}", f.file_name().to_string_lossy());
                let md = f.metadata()?;
                let h = unhex(&name).unwrap_or([0u8; 32]); // malformed name: verify flags it
                out.push(ObjInfo { hash: h, len: md.len(), alloc: md.blocks() * 512, place: Place::Loose(f.path()), file_id: (md.dev(), md.ino()) });
            }
        }
        for (h, l) in self.inner.read().index.iter() {
            out.push(ObjInfo { hash: *h, len: l.len as u64, alloc: l.len as u64, place: Place::Packed(*l), file_id: (0, 0) });
        }
        Ok(out)
    }

    pub fn pack_stats(&self) -> Vec<PackStat> {
        let inner = self.inner.read();
        let mut v: Vec<PackStat> = inner
            .packs
            .values()
            .map(|p| {
                let md = p.dat.metadata().ok();
                PackStat { name: p.name.clone(), size: md.as_ref().map(|m| m.len()).unwrap_or(0), alloc: md.map(|m| m.blocks() * 512).unwrap_or(0) }
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Delete every object whose hash is not in `live`: loose files are removed, packs whose dead
    /// fraction is at least `min_dead_ratio` (or that hold >= 32 MB of dead bytes) are compacted.
    /// Loose object files whose (dev, ino) is in `pinned_files` are kept even if unreferenced:
    /// an open handle still reads that inode (an upper file that was renamed into the store).
    /// Objects `touch`ed during the current gc epoch are kept too (decided per object under the
    /// epoch lock, so a concurrent dedup hit either keeps the object or re-stores it).
    /// No lock is held for longer than one object: writers (`put`, `adopt`) are never blocked
    /// by a compaction, which copies live records into a pack of its own.
    /// Returns (objects removed, bytes freed on disk).
    pub fn sweep(&self, live: &HashSet<Hash>, min_dead_ratio: f64, pinned_files: &HashSet<(u64, u64)>) -> io::Result<(u64, u64)> {
        let mut n = 0u64;
        let mut bytes = 0u64;
        for o in self.list_objects()? {
            if let Place::Loose(p) = &o.place {
                if !live.contains(&o.hash) && !pinned_files.contains(&o.file_id) {
                    let g = self.gc_new.lock();
                    if g.contains(&o.hash) {
                        continue;
                    }
                    match fs::remove_file(p) {
                        Ok(()) => {
                            n += 1;
                            bytes += o.alloc;
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                    }
                    drop(g);
                }
            }
        }
        // Packs: live bytes per pack from the index; everything else in the file is dead.
        let cands: Vec<u32> = {
            let mut w = self.writer.lock();
            let inner = self.inner.read();
            let new = self.gc_new.lock();
            let mut live_b: HashMap<u32, u64> = HashMap::new();
            for (h, l) in &inner.index {
                if live.contains(h) || new.contains(h) {
                    *live_b.entry(l.pack).or_default() += l.len as u64;
                }
            }
            drop(new);
            let mut c = vec![];
            for p in inner.packs.values() {
                if !p.own && !self.packs_dir().join(format!("{}.idx", p.name)).exists() {
                    continue;
                }
                let size = match &w.active {
                    Some(a) if a.pack.id == p.id => a.end,
                    _ => p.dat.metadata().map(|m| m.len()).unwrap_or(0),
                };
                let dead = size.saturating_sub(live_b.get(&p.id).copied().unwrap_or(0));
                if dead > 0 && (dead as f64 >= min_dead_ratio * size as f64 || dead >= 32 << 20) {
                    c.push(p.id);
                }
            }
            drop(inner);
            // Never append into a pack that is being compacted: writers start a new one.
            if let Some(a) = &w.active {
                if c.contains(&a.pack.id) {
                    w.active = None;
                }
            }
            c
        };
        if cands.is_empty() {
            return Ok((n, bytes));
        }
        // The compaction's own output pack (never shared with writers).
        let mut out: Option<Active> = None;
        for id in cands {
            // Records of this pack, read after writers stopped appending to it.
            let (pack, entries): (Arc<PackFile>, Vec<(Hash, Loc)>) = {
                let inner = self.inner.read();
                let Some(p) = inner.packs.get(&id).cloned() else { continue };
                (p, inner.index.iter().filter(|(_, l)| l.pack == id).map(|(h, l)| (*h, *l)).collect())
            };
            let mut moved_bytes = 0u64;
            for (h, l) in entries {
                let keep = live.contains(&h) || {
                    // Dead at the mark: drop it unless touched since, atomically with the touch check.
                    let g = self.gc_new.lock();
                    if g.contains(&h) {
                        true
                    } else {
                        let mut inner = self.inner.write();
                        if inner.index.get(&h) == Some(&l) {
                            inner.index.remove(&h);
                            n += 1;
                        }
                        false
                    }
                };
                if !keep {
                    continue;
                }
                let mut buf = vec![0u8; l.len as usize];
                pack.dat.read_exact_at(&mut buf, l.off)?;
                if out.as_ref().map(|a| a.end + buf.len() as u64 > PACK_ROLL && a.end > 0).unwrap_or(true) {
                    out = Some(self.new_pack()?);
                }
                let a = out.as_mut().unwrap();
                let off = a.end;
                a.pack.dat.write_all_at(&buf, off)?;
                let mut rec = [0u8; IDX_REC];
                rec[..32].copy_from_slice(&h);
                rec[32..40].copy_from_slice(&off.to_le_bytes());
                rec[40..44].copy_from_slice(&l.len.to_le_bytes());
                rec[44..48].copy_from_slice(&now_secs().to_le_bytes());
                a.idx.write_all(&rec)?;
                a.end += buf.len() as u64;
                moved_bytes += buf.len() as u64;
                let mut inner = self.inner.write();
                if inner.index.get(&h) == Some(&l) {
                    inner.index.insert(h, Loc { pack: a.pack.id, off, len: l.len });
                }
            }
            let size = pack.dat.metadata().map(|m| m.len()).unwrap_or(0);
            let alloc = pack.dat.metadata().map(|m| m.blocks() * 512).unwrap_or(size);
            {
                let mut inner = self.inner.write();
                inner.packs.remove(&id);
                inner.by_name.remove(&pack.name);
            }
            let _ = fs::remove_file(self.packs_dir().join(format!("{}.idx", pack.name)));
            let _ = fs::remove_file(self.packs_dir().join(format!("{}.dat", pack.name)));
            bytes += alloc.saturating_sub(moved_bytes);
        }
        if let Some(a) = &mut out {
            let _ = a.idx.flush();
        }
        Ok((n, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aivs-store-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn identical_content_is_stored_once() {
        let d = tmpdir("once");
        let st = Store::open(&d).unwrap();
        for (sz, packed) in [(10usize, true), (200_000, false)] {
            let a = st.new_tmp_path("a");
            let b = st.new_tmp_path("b");
            let data = vec![b'x'; sz];
            fs::write(&a, &data).unwrap();
            fs::write(&b, &data).unwrap();
            let (ha, la, da) = Store::hash_file_keep(&a).unwrap();
            let (hb, lb, _) = Store::hash_file_keep(&b).unwrap();
            assert_eq!(ha, hb);
            assert!(st.adopt(&a, &ha, la, da.as_deref()).unwrap(), "first insert creates the object");
            assert!(!st.adopt(&b, &hb, lb, None).unwrap(), "second insert is a dedup hit");
            assert!(!b.exists() && !a.exists(), "temp files are consumed");
            assert_eq!(st.is_packed(&ha), packed);
            assert_eq!(st.read(&ha).unwrap(), data);
        }
        assert_eq!(st.list_objects().unwrap().len(), 2);
        // A second process view sees the packed object via the index file.
        let st2 = Store::open(&d).unwrap();
        assert_eq!(st2.list_objects().unwrap().len(), 2);
        assert_eq!(st2.dup_records(), 0);
        // Unreferenced objects are swept (loose deleted, pack compacted away).
        let (n, _) = st.sweep(&HashSet::new(), 0.0, &HashSet::new()).unwrap();
        assert_eq!(n, 2);
        assert_eq!(st.list_objects().unwrap().len(), 0);
        assert!(st.pack_stats().is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn objects_touched_during_a_gc_epoch_survive_its_sweep() {
        let d = tmpdir("epoch");
        let st = Store::open(&d).unwrap();
        let small = b"small object".to_vec();
        let big = vec![7u8; 100_000];
        let (hs, _) = st.put(&small).unwrap();
        let (hb, _) = st.put(&big).unwrap();
        // Unreferenced at the mark, but re-stored (dedup hit) after the epoch began: kept.
        st.begin_gc_epoch();
        assert!(!st.put(&small).unwrap().1, "dedup hit");
        assert!(!st.put(&big).unwrap().1, "dedup hit");
        let (n, _) = st.sweep(&HashSet::new(), 0.0, &HashSet::new()).unwrap();
        assert_eq!(st.end_gc_epoch(), 2);
        assert_eq!(n, 0);
        assert_eq!(st.read(&hs).unwrap(), small);
        assert_eq!(st.read(&hb).unwrap(), big);
        // Next epoch, not touched: swept.
        st.begin_gc_epoch();
        let (n, _) = st.sweep(&HashSet::new(), 0.0, &HashSet::new()).unwrap();
        st.end_gc_epoch();
        assert_eq!(n, 2);
        assert!(!st.has(&hs) && !st.has(&hb));
        // A put after the sweep deleted it stores it again.
        assert!(st.put(&small).unwrap().1);
        assert_eq!(st.read(&hs).unwrap(), small);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn compaction_keeps_live_objects_readable() {
        let d = tmpdir("compact");
        let st = Store::open(&d).unwrap();
        let mut keep = HashSet::new();
        let mut all = vec![];
        for i in 0..200u32 {
            let data = format!("object number {i}").repeat(10);
            let (h, created) = st.put(data.as_bytes()).unwrap();
            assert!(created);
            if i % 3 == 0 {
                keep.insert(h);
            }
            all.push((h, data));
        }
        // An object opened before compaction stays readable afterwards (fd kept).
        let early = st.open_obj(&all[0].0).unwrap();
        let (n, _) = st.sweep(&keep, 0.1, &HashSet::new()).unwrap();
        assert_eq!(n as usize, 200 - keep.len());
        for (h, data) in &all {
            if keep.contains(h) {
                assert_eq!(st.read(h).unwrap(), data.as_bytes());
            } else {
                assert!(!st.has(h));
            }
        }
        assert_eq!(early.read_all().unwrap(), all[0].1.as_bytes());
        let st2 = Store::open(&d).unwrap();
        assert_eq!(st2.list_objects().unwrap().len(), keep.len());
        assert_eq!(st2.dup_records(), 0);
        // Packed reads honour offsets and lengths.
        let o = st2.open_obj(&all[3].0).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(o.read_at(&mut buf, 7).unwrap(), 4);
        assert_eq!(&buf, &all[3].1.as_bytes()[7..11]);
        fs::remove_dir_all(&d).unwrap();
    }
}
