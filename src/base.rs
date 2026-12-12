//! Immutable base manifest: a snapshot of a directory tree (e.g. a built checkout with its
//! `target/`), with every regular file stored once in the CAS. Shared (Arc) by all workspaces,
//! so creating a workspace never copies per-path entries.

use crate::store::{hex, unhex, Hash, Store};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const KIND_DIR: u8 = 0;
pub const KIND_FILE: u8 = 1;
pub const KIND_SYMLINK: u8 = 2;

#[derive(Clone, Serialize, Deserialize)]
pub struct BaseNode {
    pub name: String,
    pub kind: u8,
    pub perm: u16,
    pub mtime_s: i64,
    pub mtime_ns: u32,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Child node indices, sorted by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct BaseDisk {
    pub name: String,
    pub source_dir: String,
    /// jj commit id of the base checkout's working-copy commit (new workspaces start on it).
    pub jj_rev: Option<String>,
    pub nodes: Vec<BaseNode>,
}

pub struct Base {
    pub disk: BaseDisk,
    pub hashes: Vec<Option<Hash>>,
    /// Sum of regular-file sizes in the subtree rooted at each node.
    pub subtree_size: Vec<u64>,
    /// Parent index of each node (root's parent is itself).
    pub parent: Vec<u32>,
}

impl Base {
    pub fn node(&self, i: u32) -> &BaseNode {
        &self.disk.nodes[i as usize]
    }

    pub fn len(&self) -> usize {
        self.disk.nodes.len()
    }

    pub fn find_child(&self, dir: u32, name: &str) -> Option<u32> {
        let ch = &self.disk.nodes[dir as usize].children;
        ch.binary_search_by(|&c| self.disk.nodes[c as usize].name.as_str().cmp(name))
            .ok()
            .map(|i| ch[i])
    }

    pub fn from_disk(disk: BaseDisk) -> Base {
        let hashes: Vec<Option<Hash>> =
            disk.nodes.iter().map(|n| n.hash.as_deref().and_then(unhex)).collect();
        let mut subtree_size = vec![0u64; disk.nodes.len()];
        // Children always have larger indices than parents (BFS/DFS pre-order), so a reverse pass works.
        for i in (0..disk.nodes.len()).rev() {
            let n = &disk.nodes[i];
            let s = match n.kind {
                KIND_FILE => n.size,
                KIND_DIR => n.children.iter().map(|&c| subtree_size[c as usize]).sum(),
                _ => 0,
            };
            subtree_size[i] = s;
        }
        let mut parent = vec![0u32; disk.nodes.len()];
        for (i, n) in disk.nodes.iter().enumerate() {
            for &c in &n.children {
                parent[c as usize] = i as u32;
            }
        }
        Base { disk, hashes, subtree_size, parent }
    }

    pub fn load(path: &Path) -> io::Result<Base> {
        let data = fs::read(path)?;
        let disk: BaseDisk = serde_json::from_slice(&data).map_err(io::Error::other)?;
        Ok(Base::from_disk(disk))
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&self.disk).map_err(io::Error::other)?)?;
        fs::rename(tmp, path)
    }

    pub fn all_hashes(&self) -> impl Iterator<Item = &Hash> {
        self.hashes.iter().flatten()
    }
}

pub struct ImportStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub new_blobs: u64,
    pub new_bytes: u64,
}

/// Walk `src` and build a base manifest, inserting all regular files into the store.
/// `exclude_root` names are skipped at the top level (e.g. ".jj").
pub fn import(
    store: &Store,
    name: &str,
    src: &Path,
    exclude_root: &[&str],
    jj_rev: Option<String>,
) -> io::Result<(Base, ImportStats)> {
    // Pass 1: build the node tree (pre-order, children sorted) without hashing.
    let mut nodes: Vec<BaseNode> = Vec::new();
    let mut file_paths: Vec<(usize, PathBuf)> = Vec::new();
    fn meta_node(name: String, md: &fs::Metadata) -> BaseNode {
        let kind = if md.file_type().is_dir() {
            KIND_DIR
        } else if md.file_type().is_symlink() {
            KIND_SYMLINK
        } else {
            KIND_FILE
        };
        BaseNode {
            name,
            kind,
            perm: (md.permissions().mode() & 0o7777) as u16,
            mtime_s: md.mtime(),
            mtime_ns: md.mtime_nsec() as u32,
            size: if kind == KIND_FILE { md.len() } else { 0 },
            hash: None,
            target: None,
            children: vec![],
        }
    }
    let root_md = fs::symlink_metadata(src)?;
    nodes.push(meta_node(String::new(), &root_md));
    let mut stack: Vec<(usize, PathBuf)> = vec![(0, src.to_path_buf())];
    let mut stats = ImportStats { files: 0, dirs: 1, bytes: 0, new_blobs: 0, new_bytes: 0 };
    while let Some((idx, dir)) = stack.pop() {
        let mut ents: Vec<(String, PathBuf, fs::Metadata)> = Vec::new();
        for e in fs::read_dir(&dir)? {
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
            let mut node = meta_node(n, &md);
            match node.kind {
                KIND_DIR => {
                    stats.dirs += 1;
                    stack.push((ci, p));
                }
                KIND_SYMLINK => {
                    node.target = Some(fs::read_link(&p)?.to_string_lossy().to_string());
                }
                _ => {
                    stats.files += 1;
                    stats.bytes += md.len();
                    file_paths.push((ci, p));
                }
            }
            nodes.push(node);
            kids.push(ci as u32);
        }
        nodes[idx].children = kids;
    }
    // Pass 2: hash + insert files in parallel.
    let nthreads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let chunks: Vec<Vec<(usize, PathBuf)>> = {
        let mut c: Vec<Vec<(usize, PathBuf)>> = (0..nthreads).map(|_| Vec::new()).collect();
        for (i, fp) in file_paths.into_iter().enumerate() {
            c[i % nthreads].push(fp);
        }
        c
    };
    let results: Vec<io::Result<Vec<(usize, Hash, u64, bool)>>> = std::thread::scope(|s| {
        let hs: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                s.spawn(move || {
                    let mut out = Vec::new();
                    for (i, p) in chunk {
                        let (h, len, created) = store.insert_copy(&p)?;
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
            nodes[i].hash = Some(hex(&h));
            nodes[i].size = len;
            if created {
                stats.new_blobs += 1;
                stats.new_bytes += len;
            }
        }
    }
    let disk = BaseDisk {
        name: name.to_string(),
        source_dir: src.to_string_lossy().to_string(),
        jj_rev,
        nodes,
    };
    Ok((Base::from_disk(disk), stats))
}
