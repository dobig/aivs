//! Content-addressed blob store.
//!
//! Layout under `<home>/store`:
//!   objects/<2 hex>/<62 hex>   immutable blobs, named by BLAKE3 of their content (mode 0444)
//!   tmp/                       per-workspace upper files (mutable, not yet committed)
//!
//! Invariant: a blob's file name *is* the hash of its content, so two blobs with the same
//! content cannot coexist. Insertion is `link(tmp, objects/..)`, which fails with EEXIST if
//! the content is already stored; in that case the temp file is simply dropped.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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

pub struct Store {
    pub root: PathBuf,
    tmp_counter: AtomicU64,
}

/// Files at or above this size are hashed with mmap + rayon (multithreaded BLAKE3).
const PARALLEL_HASH_MIN: u64 = 1 << 20;

impl Store {
    pub fn open(root: &Path) -> io::Result<Store> {
        fs::create_dir_all(root.join("objects"))?;
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Store { root: root.to_path_buf(), tmp_counter: AtomicU64::new(0) })
    }

    pub fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn blob_path(&self, h: &Hash) -> PathBuf {
        let x = hex(h);
        self.root.join("objects").join(&x[..2]).join(&x[2..])
    }

    pub fn has(&self, h: &Hash) -> bool {
        self.blob_path(h).exists()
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
        let len = fs::metadata(path)?.len();
        let mut hasher = blake3::Hasher::new();
        if len >= PARALLEL_HASH_MIN {
            hasher.update_mmap_rayon(path)?;
        } else {
            let mut f = fs::File::open(path)?;
            let mut buf = Vec::with_capacity(len as usize);
            f.read_to_end(&mut buf)?;
            hasher.update(&buf);
        }
        Ok((*hasher.finalize().as_bytes(), len))
    }

    /// Move a finished temp file into the store under `h` (which must be its content hash).
    /// Returns true if a new blob was created, false if the content was already present
    /// (the temp file is removed either way).
    pub fn adopt(&self, tmp: &Path, h: &Hash) -> io::Result<bool> {
        let dst = self.blob_path(h);
        if dst.exists() {
            let _ = fs::remove_file(tmp);
            return Ok(false);
        }
        fs::create_dir_all(dst.parent().unwrap())?;
        // Make it read-only before publishing; blobs are immutable.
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

    /// Import an external file: hash it, copy into the store if absent.
    pub fn insert_copy(&self, src: &Path) -> io::Result<(Hash, u64, bool)> {
        let (h, len) = Self::hash_file(src)?;
        if self.has(&h) {
            return Ok((h, len, false));
        }
        let tmp = self.new_tmp_path("import");
        fs::copy(src, &tmp)?;
        let created = self.adopt(&tmp, &h)?;
        Ok((h, len, created))
    }

    /// Enumerate all blobs: (hash-from-name, path, size, allocated bytes).
    pub fn list_blobs(&self) -> io::Result<Vec<(Hash, PathBuf, u64, u64)>> {
        let mut out = Vec::new();
        for d in fs::read_dir(self.objects_dir())? {
            let d = d?;
            let prefix = d.file_name().to_string_lossy().to_string();
            for f in fs::read_dir(d.path())? {
                let f = f?;
                let name = format!("{prefix}{}", f.file_name().to_string_lossy());
                let md = f.metadata()?;
                if let Some(h) = unhex(&name) {
                    out.push((h, f.path(), md.len(), md.blocks() * 512));
                } else {
                    // Malformed name: report with zero hash so verify flags it.
                    out.push(([0u8; 32], f.path(), md.len(), md.blocks() * 512));
                }
            }
        }
        Ok(out)
    }

    /// Delete every blob whose hash is not in `live`. Returns (blobs deleted, bytes freed).
    pub fn sweep(&self, live: &std::collections::HashSet<Hash>) -> io::Result<(u64, u64)> {
        let mut n = 0;
        let mut bytes = 0;
        for (h, p, _len, alloc) in self.list_blobs()? {
            if !live.contains(&h) {
                fs::remove_file(&p)?;
                n += 1;
                bytes += alloc;
            }
        }
        Ok((n, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_content_is_stored_once() {
        let d = std::env::temp_dir().join(format!("aivs-store-test-{}", std::process::id()));
        let st = Store::open(&d).unwrap();
        let a = st.new_tmp_path("a");
        let b = st.new_tmp_path("b");
        fs::write(&a, b"same bytes").unwrap();
        fs::write(&b, b"same bytes").unwrap();
        let (ha, _) = Store::hash_file(&a).unwrap();
        let (hb, _) = Store::hash_file(&b).unwrap();
        assert_eq!(ha, hb);
        assert!(st.adopt(&a, &ha).unwrap(), "first insert creates the blob");
        assert!(!st.adopt(&b, &hb).unwrap(), "second insert is a dedup hit");
        assert!(!b.exists() && !a.exists(), "temp files are consumed");
        let blobs = st.list_blobs().unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(fs::read(st.blob_path(&ha)).unwrap(), b"same bytes");
        // Unreferenced blobs are swept.
        let (n, _) = st.sweep(&std::collections::HashSet::new()).unwrap();
        assert_eq!(n, 1);
        fs::remove_dir_all(&d).unwrap();
    }
}
