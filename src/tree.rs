//! Content-addressed directory trees (Merkle DAG, like git trees) in a compact binary format.
//!
//! A tree object lists the entries of one directory, sorted by name. Directory entries carry the
//! hash of their child tree, file entries the hash of their content blob, so two identical
//! subtrees (e.g. identical `node_modules`) are one object, stored once. Tree objects live in the
//! same object store as blobs (packed, since they are small).
//!
//! Directory mtimes are deliberately *not* part of a tree: they differ between otherwise identical
//! installs and would defeat subtree sharing. File mtimes are kept (cargo fingerprints need them).

use crate::store::Hash;
use std::io;

pub const KIND_DIR: u8 = 0;
pub const KIND_FILE: u8 = 1;
pub const KIND_SYMLINK: u8 = 2;

const MAGIC: &[u8; 8] = b"aivsTRE1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Committed file content (blob) or, for directories, the child tree.
    Hash(Hash),
    /// Uncommitted upper file (name inside store/tmp): only appears in workspace trees saved
    /// while a write was still being hashed; replaced by a blob on the next save.
    Upper(String),
    Symlink(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: u8,
    pub perm: u16,
    pub mtime_s: i64,
    pub mtime_ns: u32,
    pub size: u64,
    pub target: Target,
    /// Hard-link group id within the saved workspace (0 = not hard-linked).
    pub link: u64,
}

impl Entry {
    pub fn hash(&self) -> Option<&Hash> {
        match &self.target {
            Target::Hash(h) => Some(h),
            _ => None,
        }
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

struct Rd<'a> {
    b: &'a [u8],
    p: usize,
}

fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "corrupt tree object")
}

impl<'a> Rd<'a> {
    fn varint(&mut self) -> io::Result<u64> {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let byte = *self.b.get(self.p).ok_or_else(bad)?;
            self.p += 1;
            v |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                return Err(bad());
            }
        }
    }
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let s = self.b.get(self.p..self.p + n).ok_or_else(bad)?;
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn string(&mut self) -> io::Result<String> {
        let n = self.varint()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| bad())
    }
    fn hash(&mut self) -> io::Result<Hash> {
        Ok(self.take(32)?.try_into().unwrap())
    }
}

/// Serialize entries (must be sorted by name, unique) into a tree object.
pub fn encode(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + entries.len() * 64);
    out.extend_from_slice(MAGIC);
    put_varint(&mut out, entries.len() as u64);
    for e in entries {
        put_bytes(&mut out, e.name.as_bytes());
        // kind in the low 2 bits; bit 2 = upper (uncommitted file)
        let upper = matches!(e.target, Target::Upper(_));
        out.push(e.kind | if upper { 4 } else { 0 });
        put_varint(&mut out, e.perm as u64);
        if e.kind != KIND_DIR {
            put_varint(&mut out, ((e.mtime_s << 1) ^ (e.mtime_s >> 63)) as u64);
            put_varint(&mut out, e.mtime_ns as u64);
        }
        if e.kind == KIND_FILE {
            put_varint(&mut out, e.size);
        }
        match &e.target {
            Target::Hash(h) => out.extend_from_slice(h),
            Target::Upper(s) | Target::Symlink(s) => put_bytes(&mut out, s.as_bytes()),
        }
        put_varint(&mut out, e.link);
    }
    out
}

pub fn decode(b: &[u8]) -> io::Result<Vec<Entry>> {
    if b.len() < 8 || &b[..8] != MAGIC {
        return Err(bad());
    }
    let mut r = Rd { b, p: 8 };
    let n = r.varint()? as usize;
    let mut out = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let name = r.string()?;
        let k = r.u8()?;
        let kind = k & 3;
        let upper = k & 4 != 0;
        if kind > KIND_SYMLINK {
            return Err(bad());
        }
        let perm = r.varint()? as u16;
        let (mut mtime_s, mut mtime_ns) = (0i64, 0u32);
        if kind != KIND_DIR {
            let z = r.varint()?;
            mtime_s = ((z >> 1) as i64) ^ -((z & 1) as i64);
            mtime_ns = r.varint()? as u32;
        }
        let size = if kind == KIND_FILE { r.varint()? } else { 0 };
        let target = match (kind, upper) {
            (KIND_SYMLINK, _) => Target::Symlink(r.string()?),
            (KIND_FILE, true) => Target::Upper(r.string()?),
            _ => Target::Hash(r.hash()?),
        };
        let link = r.varint()?;
        out.push(Entry { name, kind, perm, mtime_s, mtime_ns, size, target, link });
    }
    if r.p != b.len() {
        return Err(bad());
    }
    Ok(out)
}

/// Quick check used by verify/gc: is this object a tree?
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_tree(b: &[u8]) -> bool {
    b.len() >= 8 && &b[..8] == MAGIC
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let es = vec![
            Entry { name: "a".into(), kind: KIND_DIR, perm: 0o755, mtime_s: 0, mtime_ns: 0, size: 0, target: Target::Hash([7; 32]), link: 0 },
            Entry { name: "b".into(), kind: KIND_FILE, perm: 0o644, mtime_s: -5, mtime_ns: 999, size: 12345, target: Target::Hash([1; 32]), link: 42 },
            Entry { name: "c".into(), kind: KIND_FILE, perm: 0o600, mtime_s: 1_700_000_000, mtime_ns: 1, size: 3, target: Target::Upper("w1-x".into()), link: 0 },
            Entry { name: "d".into(), kind: KIND_SYMLINK, perm: 0o777, mtime_s: 9, mtime_ns: 0, size: 0, target: Target::Symlink("../x".into()), link: 0 },
        ];
        let b = encode(&es);
        assert!(is_tree(&b));
        assert_eq!(decode(&b).unwrap(), es);
        assert!(decode(&b[..b.len() - 1]).is_err());
    }
}
