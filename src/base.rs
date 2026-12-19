//! Immutable base: a snapshot of a directory tree (e.g. a checkout, possibly with its built
//! `target/` or `node_modules`) stored as a Merkle tree of tree objects in the CAS.
//!
//! On disk a base is a tiny header (`bases/<name>.base`: root tree hash + jj commit). In memory it
//! is expanded once into a flat, pre-order node array shared (Arc) by all workspaces, so creating
//! a workspace never copies per-path entries and lookups never deserialize anything.

use crate::store::{hex, unhex, Hash, Store};
use crate::tree::{self, Entry, Target};
pub use crate::tree::{KIND_DIR, KIND_FILE, KIND_SYMLINK};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct BaseNode {
    pub name: String,
    pub kind: u8,
    pub perm: u16,
    pub mtime_s: i64,
    pub mtime_ns: u32,
    pub size: u64,
    /// Blob hash for files, tree hash for directories.
    pub hash: Option<Hash>,
    pub target: Option<String>,
    /// Child node indices, sorted by name.
    pub children: Vec<u32>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BaseHeader {
    pub name: String,
    pub root: String,
    #[serde(default)]
    pub source_dir: String,
    /// jj commit id of the base checkout's working-copy commit (new workspaces start on it).
    pub jj_rev: Option<String>,
    /// Time the base was created; used as the mtime of its directories.
    #[serde(default)]
    pub created: i64,
    /// Created implicitly (`jj workspace add --from`): removed with the last workspace using it.
    #[serde(default)]
    pub auto: bool,
    /// Imported from the user's own checkout (`jj aivs init`, `jj aivs import` of a directory outside
    /// the workspaces), or vouched for with `jj aivs warm --trust`; never a snapshot of an agent
    /// workspace. Only trusted bases' warm builds are reused by other workspaces (cargowrap.rs).
    #[serde(default)]
    pub trusted: bool,
}

pub struct Base {
    pub header: BaseHeader,
    pub nodes: Vec<BaseNode>,
    /// Sum of regular-file sizes in the subtree rooted at each node.
    #[cfg_attr(not(test), allow(dead_code))]
    pub subtree_size: Vec<u64>,
    /// Parent index of each node (root's parent is itself).
    pub parent: Vec<u32>,
}

/// Copy of the source checkout's jj `tree_state` (sparse patterns + stat cache) taken at import:
/// the template for new workspaces, independent of what later happens to the checkout.
/// Base imported from a working-copy commit with changes (`@` dirty at `jj aivs init`): the
/// commit new workspaces fork from by default, `@-` (one line, a commit id). The base's files and
/// tree_state are `@`'s; the first checkout of a new workspace writes `@-`'s versions of the
/// changed files, so the main checkout's uncommitted changes never flow into workspaces.
pub fn fork_path(home: &Path, name: &str) -> PathBuf {
    home.join("bases").join(format!("{name}.fork"))
}

pub fn read_fork(home: &Path, name: &str) -> Option<String> {
    fs::read_to_string(fork_path(home, name)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Reflink: the hard-link groups of the tree a base was imported from (JSON, relative paths;
/// reflink.rs `hardlink_groups`), recreated in each new workspace.
pub fn links_path(home: &Path, name: &str) -> PathBuf {
    home.join("bases").join(format!("{name}.links.json"))
}

pub fn tree_state_path(home: &Path, name: &str) -> PathBuf {
    home.join("bases").join(format!("{name}.jj-tree-state"))
}

pub fn base_path(home: &Path, name: &str) -> PathBuf {
    home.join("bases").join(format!("{name}.base"))
}

impl Base {
    pub fn name(&self) -> &str {
        &self.header.name
    }

    pub fn node(&self, i: u32) -> &BaseNode {
        &self.nodes[i as usize]
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn root_tree(&self) -> Hash {
        self.nodes[0].hash.unwrap()
    }

    pub fn find_child(&self, dir: u32, name: &str) -> Option<u32> {
        let ch = &self.nodes[dir as usize].children;
        ch.binary_search_by(|&c| self.nodes[c as usize].name.as_str().cmp(name)).ok().map(|i| ch[i])
    }

    /// Expand the Merkle tree under `header.root` into a flat node array.
    pub fn expand(store: &Store, header: BaseHeader) -> io::Result<Base> {
        let root = unhex(&header.root).ok_or_else(|| io::Error::other("bad root hash"))?;
        let mut nodes = vec![BaseNode {
            name: String::new(),
            kind: KIND_DIR,
            perm: 0o755,
            mtime_s: header.created,
            mtime_ns: 0,
            size: 0,
            hash: Some(root),
            target: None,
            children: vec![],
        }];
        let mut stack = vec![0usize];
        while let Some(i) = stack.pop() {
            let th = nodes[i].hash.unwrap();
            let entries = tree::decode(&store.read(&th)?)?;
            let mut kids = Vec::with_capacity(entries.len());
            for e in entries {
                let ci = nodes.len();
                let (hash, target) = match e.target {
                    Target::Hash(h) => (Some(h), None),
                    Target::Symlink(s) => (None, Some(s)),
                    Target::Upper(_) => return Err(io::Error::other("base tree references an uncommitted file")),
                };
                let is_dir = e.kind == KIND_DIR;
                nodes.push(BaseNode {
                    name: e.name,
                    kind: e.kind,
                    perm: e.perm,
                    mtime_s: if is_dir { header.created } else { e.mtime_s },
                    mtime_ns: e.mtime_ns,
                    size: e.size,
                    hash,
                    target,
                    children: vec![],
                });
                if is_dir {
                    stack.push(ci);
                }
                kids.push(ci as u32);
            }
            nodes[i].children = kids;
        }
        let mut subtree_size = vec![0u64; nodes.len()];
        // Children always have larger indices than parents, so a reverse pass works.
        for i in (0..nodes.len()).rev() {
            let n = &nodes[i];
            subtree_size[i] = match n.kind {
                KIND_FILE => n.size,
                KIND_DIR => n.children.iter().map(|&c| subtree_size[c as usize]).sum(),
                _ => 0,
            };
        }
        let mut parent = vec![0u32; nodes.len()];
        for (i, n) in nodes.iter().enumerate() {
            for &c in &n.children {
                parent[c as usize] = i as u32;
            }
        }
        Ok(Base { header, nodes, subtree_size, parent })
    }

    pub fn load(store: &Store, home: &Path, name: &str) -> io::Result<Base> {
        let h = read_header(home, name)?;
        Base::expand(store, h)
    }

    /// Every object hash (blobs and trees) referenced by this base.
    pub fn all_hashes(&self) -> impl Iterator<Item = &Hash> {
        self.nodes.iter().filter_map(|n| n.hash.as_ref())
    }

    /// Tree entry for base node `i` (as it appears inside its parent's tree).
    pub fn entry(&self, i: u32) -> Entry {
        let n = self.node(i);
        Entry {
            name: n.name.clone(),
            kind: n.kind,
            perm: n.perm,
            mtime_s: if n.kind == KIND_DIR { 0 } else { n.mtime_s },
            mtime_ns: if n.kind == KIND_DIR { 0 } else { n.mtime_ns },
            size: if n.kind == KIND_FILE { n.size } else { 0 },
            target: match n.kind {
                KIND_SYMLINK => Target::Symlink(n.target.clone().unwrap_or_default()),
                _ => Target::Hash(n.hash.unwrap()),
            },
            link: 0,
        }
    }
}

pub fn read_header(home: &Path, name: &str) -> io::Result<BaseHeader> {
    serde_json::from_slice(&fs::read(base_path(home, name))?).map_err(io::Error::other)
}

pub fn write_header(home: &Path, h: &BaseHeader) -> io::Result<()> {
    fs::create_dir_all(home.join("bases"))?;
    let p = base_path(home, &h.name);
    let tmp = p.with_extension("base.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(h).map_err(io::Error::other)?)?;
    fs::rename(tmp, p)
}

pub fn list_bases(home: &Path) -> io::Result<Vec<String>> {
    let mut v = vec![];
    if let Ok(rd) = fs::read_dir(home.join("bases")) {
        for e in rd {
            let p = e?.path();
            if p.extension().and_then(|x| x.to_str()) == Some("base") {
                v.push(p.file_stem().unwrap().to_string_lossy().to_string());
            }
        }
    }
    v.sort();
    Ok(v)
}

/// All objects reachable from a tree (the tree itself, sub-trees, blobs).
pub fn reachable(store: &Store, root: &Hash, out: &mut HashSet<Hash>) -> io::Result<()> {
    let mut stack = vec![*root];
    while let Some(t) = stack.pop() {
        if !out.insert(t) {
            continue;
        }
        for e in tree::decode(&store.read(&t)?)? {
            if let Target::Hash(h) = e.target {
                if e.kind == KIND_DIR {
                    stack.push(h);
                } else {
                    out.insert(h);
                }
            }
        }
    }
    Ok(())
}

pub struct ImportStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub new_objects: u64,
    pub new_bytes: u64,
    pub trees: u64,
}

/// Walk `src` and build a base, inserting all regular files into the store and writing one tree
/// object per directory. `exclude_root` names are skipped at the top level (e.g. ".jj").
/// With `consume`, imported files, symlinks and emptied directories are removed from `src`, so the
/// store holds the only copy (nothing native is left except the excluded entries).
pub fn import(
    store: &Store,
    src: &Path,
    exclude_root: &[&str],
    consume: bool,
) -> io::Result<(Hash, ImportStats)> {
    struct N {
        name: String,
        kind: u8,
        perm: u16,
        mtime_s: i64,
        mtime_ns: u32,
        size: u64,
        hash: Option<Hash>,
        target: Option<String>,
        children: Vec<usize>,
        path: PathBuf,
    }
    fn meta_node(name: String, path: PathBuf, md: &fs::Metadata) -> N {
        let kind = if md.file_type().is_dir() {
            KIND_DIR
        } else if md.file_type().is_symlink() {
            KIND_SYMLINK
        } else {
            KIND_FILE
        };
        N {
            name,
            kind,
            perm: (md.permissions().mode() & 0o7777) as u16,
            mtime_s: md.mtime(),
            mtime_ns: md.mtime_nsec() as u32,
            size: if kind == KIND_FILE { md.len() } else { 0 },
            hash: None,
            target: None,
            children: vec![],
            path,
        }
    }
    // Pass 1: build the node tree (pre-order) without hashing.
    let mut nodes: Vec<N> = vec![meta_node(String::new(), src.to_path_buf(), &fs::symlink_metadata(src)?)];
    let mut files: Vec<usize> = Vec::new();
    let mut stack: Vec<usize> = vec![0];
    let mut stats = ImportStats { files: 0, dirs: 1, bytes: 0, new_objects: 0, new_bytes: 0, trees: 0 };
    while let Some(idx) = stack.pop() {
        let mut ents: Vec<(String, PathBuf, fs::Metadata)> = Vec::new();
        for e in fs::read_dir(&nodes[idx].path)? {
            let e = e?;
            let n = e.file_name().to_string_lossy().to_string();
            if idx == 0 && exclude_root.contains(&n.as_str()) {
                continue;
            }
            let md = fs::symlink_metadata(e.path())?;
            ents.push((n, e.path(), md));
        }
        ents.sort_by(|a, b| a.0.cmp(&b.0));
        let mut kids = Vec::with_capacity(ents.len());
        for (n, p, md) in ents {
            let ci = nodes.len();
            let mut node = meta_node(n, p, &md);
            match node.kind {
                KIND_DIR => {
                    stats.dirs += 1;
                    stack.push(ci);
                }
                KIND_SYMLINK => node.target = Some(fs::read_link(&node.path)?.to_string_lossy().to_string()),
                _ => {
                    stats.files += 1;
                    stats.bytes += md.len();
                    files.push(ci);
                }
            }
            nodes.push(node);
            kids.push(ci);
        }
        nodes[idx].children = kids;
    }
    // Pass 2: hash + insert files in parallel.
    let nthreads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut chunks: Vec<Vec<(usize, PathBuf)>> = (0..nthreads).map(|_| Vec::new()).collect();
    for (k, &i) in files.iter().enumerate() {
        chunks[k % nthreads].push((i, nodes[i].path.clone()));
    }
    let results: Vec<io::Result<Vec<(usize, Hash, u64, bool)>>> = std::thread::scope(|s| {
        let hs: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                s.spawn(move || {
                    let mut out = Vec::new();
                    for (i, p) in chunk {
                        let (h, len, created) = store.insert_file(&p, consume)?;
                        out.push((i, h, len, created));
                    }
                    Ok(out)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for r in results {
        for (i, h, len, created) in r? {
            nodes[i].hash = Some(h);
            nodes[i].size = len;
            if created {
                stats.new_objects += 1;
                stats.new_bytes += len;
            }
        }
    }
    // Pass 3: tree objects bottom-up (children have larger indices than parents).
    for i in (0..nodes.len()).rev() {
        if nodes[i].kind != KIND_DIR {
            continue;
        }
        let entries: Vec<Entry> = nodes[i]
            .children
            .iter()
            .map(|&c| {
                let n = &nodes[c];
                Entry {
                    name: n.name.clone(),
                    kind: n.kind,
                    perm: n.perm,
                    mtime_s: if n.kind == KIND_DIR { 0 } else { n.mtime_s },
                    mtime_ns: if n.kind == KIND_DIR { 0 } else { n.mtime_ns },
                    size: n.size,
                    target: match n.kind {
                        KIND_SYMLINK => Target::Symlink(n.target.clone().unwrap_or_default()),
                        _ => Target::Hash(n.hash.unwrap()),
                    },
                    link: 0,
                }
            })
            .collect();
        let (h, created) = store.put(&tree::encode(&entries))?;
        if created {
            stats.trees += 1;
        }
        nodes[i].hash = Some(h);
        if consume {
            for &c in &nodes[i].children {
                match nodes[c].kind {
                    KIND_DIR => fs::remove_dir(&nodes[c].path)?,
                    KIND_SYMLINK => fs::remove_file(&nodes[c].path)?,
                    _ => {}
                }
            }
        }
    }
    Ok((nodes[0].hash.unwrap(), stats))
}

#[allow(dead_code)]
pub fn root_hex(h: &Hash) -> String {
    hex(h)
}

/// Why directory `dir` can't be the user's own checkout (so a base imported from it must not be
/// trusted), or None. It is one when `dir` or any directory above it is one of `aivs_dirs` (this
/// repository's workspace directory and aivs home), an aivs workspace (`.jj/working_copy/type`
/// = `aivs`, of any repository), a directory of reflink workspaces (it holds aivs' cargo wrapper,
/// `.cargo/aivs-rustc`) or an aivs home (`bases/*.base`, `.aivs-home`, or `.jj/aivs`). Directories are
/// compared by (st_dev, st_ino), not by path: an alias such as the firmlink
/// `/System/Volumes/Data/...`, a symlink, a bind mount or another letter case names the same
/// directory.
pub fn aivs_owned(dir: &Path, aivs_dirs: &[&Path]) -> Option<String> {
    let id = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let ids: Vec<((u64, u64), &Path)> = aivs_dirs.iter().filter_map(|d| Some((id(d)?, *d))).collect();
    let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    for a in dir.ancestors() {
        let Some(aid) = id(a) else { continue };
        if let Some((_, d)) = ids.iter().find(|(i, _)| *i == aid) {
            return Some(format!("{} is {} (aivs)", a.display(), d.display()));
        }
        if fs::read_to_string(a.join(".jj/working_copy/type")).is_ok_and(|t| t.trim() == "aivs") {
            return Some(format!("{} is an aivs workspace", a.display()));
        }
        if a.join(".cargo/aivs-rustc").is_file() {
            return Some(format!("{} holds aivs reflink workspaces", a.display()));
        }
        let has_base = || fs::read_dir(a.join("bases")).is_ok_and(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().ends_with(".base")));
        let home_like = has_base()
            || a.join(crate::jjext::HOME_MARK).is_file()
            || (a.file_name().is_some_and(|n| n == "aivs") && a.parent().and_then(Path::file_name).is_some_and(|n| n == ".jj"));
        if home_like {
            return Some(format!("{} is an aivs home", a.display()));
        }
    }
    None
}

#[cfg(test)]
mod owned_tests {
    use super::*;

    #[test]
    fn aivs_owned_by_identity_not_path() {
        let d = crate::sys::test_dir("owned");
        let _ = fs::remove_dir_all(&d);
        let (home, ws, mine) = (d.join("r/.jj/aivs"), d.join("w"), d.join("mine"));
        fs::create_dir_all(ws.join("a1/src")).unwrap();
        fs::create_dir_all(&mine).unwrap();
        fs::create_dir_all(&home).unwrap();
        assert!(aivs_owned(&mine, &[&home, &ws]).is_none());
        assert!(aivs_owned(&ws.join("a1/src"), &[&home, &ws]).is_some());
        assert!(aivs_owned(&home.join("bases"), &[&ws]).is_some(), "home found by its name");
        // Through a symlink alias.
        std::os::unix::fs::symlink(&ws, d.join("alias")).unwrap();
        assert!(aivs_owned(&d.join("alias/a1"), &[&home, &ws]).is_some());
        // Another repository's aivs workspace (no shared path with ours).
        fs::create_dir_all(mine.join("x/.jj/working_copy")).unwrap();
        fs::write(mine.join("x/.jj/working_copy/type"), "aivs").unwrap();
        assert!(aivs_owned(&mine.join("x"), &[&home, &ws]).is_some());
        // The firmlink spelling of a path on the data volume (macOS).
        let fl = PathBuf::from(format!("/System/Volumes/Data{}", fs::canonicalize(&ws).unwrap().display()));
        if fl.is_dir() {
            assert!(aivs_owned(&fl.join("a1"), &[&home, &ws]).is_some());
        }
        fs::remove_dir_all(&d).unwrap();
    }
}
