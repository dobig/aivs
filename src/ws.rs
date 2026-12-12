//! Per-workspace overlay state.
//!
//! A workspace is `base` (shared, immutable, Arc) plus a sparse map of *overridden* nodes.
//! Node indices `< OWN_START` refer to base nodes; an index is only present in `nodes` once it
//! has been modified in this workspace (attrs, content, or directory entries). New files and
//! dirs get indices `>= OWN_START`. Creating a workspace is therefore O(1).

use crate::base::{Base, KIND_DIR, KIND_FILE, KIND_SYMLINK};
use crate::store::{hex, unhex, Hash};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const OWN_START: u64 = 1 << 39;
pub const ROOT_IDX: u64 = 0;

#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    /// Committed, immutable blob in the CAS.
    Blob(Hash),
    /// Mutable upper file in store/tmp; `generation` bumps on every open-for-write / truncate.
    Upper { path: PathBuf, generation: u64 },
    Dir(BTreeMap<String, u64>),
    Symlink(String),
}

#[derive(Clone, Debug)]
pub struct Node {
    pub perm: u16,
    pub mtime_s: i64,
    pub mtime_ns: u32,
    pub size: u64,
    pub content: Content,
    /// Number of directory entries referring to this node (hard links).
    pub nlink: u32,
}

impl Node {
    pub fn kind(&self) -> u8 {
        match self.content {
            Content::Blob(_) | Content::Upper { .. } => KIND_FILE,
            Content::Dir(_) => KIND_DIR,
            Content::Symlink(_) => KIND_SYMLINK,
        }
    }
}

fn one() -> u32 {
    1
}

#[derive(Serialize, Deserialize)]
struct NodeDisk {
    #[serde(default = "one")]
    nlink: u32,
    perm: u16,
    mtime_s: i64,
    mtime_ns: u32,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upper: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dir: Option<BTreeMap<String, u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    symlink: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct WsDisk {
    name: String,
    base: Option<String>,
    next_idx: u64,
    nodes: Vec<(u64, NodeDisk)>,
}

pub struct WsState {
    pub name: String,
    pub base: Option<Arc<Base>>,
    pub nodes: HashMap<u64, Node>,
    pub next_idx: u64,
    /// Open writable handles per node (runtime only).
    pub writers: HashMap<u64, u32>,
    pub deleted: bool,
}

/// Borrowed view of a node, whether base-backed or overridden.
pub enum NodeRef<'a> {
    Base(&'a Base, u32),
    Own(&'a Node),
}

impl<'a> NodeRef<'a> {
    pub fn kind(&self) -> u8 {
        match self {
            NodeRef::Base(b, i) => b.node(*i).kind,
            NodeRef::Own(n) => n.kind(),
        }
    }
}

impl WsState {
    pub fn new(name: &str) -> WsState {
        let mut nodes = HashMap::new();
        let now = now_ts();
        // Unbound workspace: an empty root dir (a base can be bound later).
        nodes.insert(
            ROOT_IDX,
            Node { perm: 0o755, mtime_s: now.0, mtime_ns: now.1, size: 0, content: Content::Dir(BTreeMap::new()), nlink: 1 },
        );
        WsState {
            name: name.to_string(),
            base: None,
            nodes,
            next_idx: OWN_START,
            writers: HashMap::new(),
            deleted: false,
        }
    }

    pub fn get(&self, idx: u64) -> Option<NodeRef<'_>> {
        if let Some(n) = self.nodes.get(&idx) {
            return Some(NodeRef::Own(n));
        }
        if idx < OWN_START {
            if let Some(b) = &self.base {
                if (idx as usize) < b.len() {
                    return Some(NodeRef::Base(b, idx as u32));
                }
            }
        }
        None
    }

    pub fn lookup_child(&self, dir: u64, name: &str) -> Option<u64> {
        match self.get(dir)? {
            NodeRef::Own(n) => match &n.content {
                Content::Dir(m) => m.get(name).copied(),
                _ => None,
            },
            NodeRef::Base(b, i) => b.find_child(i, name).map(|c| c as u64),
        }
    }

    /// Children as (name, idx), sorted by name.
    pub fn children(&self, dir: u64) -> Vec<(String, u64)> {
        match self.get(dir) {
            Some(NodeRef::Own(n)) => match &n.content {
                Content::Dir(m) => m.iter().map(|(k, v)| (k.clone(), *v)).collect(),
                _ => vec![],
            },
            Some(NodeRef::Base(b, i)) => b
                .node(i)
                .children
                .iter()
                .map(|&c| (b.node(c).name.clone(), c as u64))
                .collect(),
            None => vec![],
        }
    }

    /// Ensure `idx` is overridden in this workspace and return it mutably.
    pub fn materialize(&mut self, idx: u64) -> Option<&mut Node> {
        if !self.nodes.contains_key(&idx) {
            let b = self.base.clone()?;
            if idx >= OWN_START || idx as usize >= b.len() {
                return None;
            }
            let bn = b.node(idx as u32);
            let content = match bn.kind {
                KIND_DIR => Content::Dir(
                    bn.children.iter().map(|&c| (b.node(c).name.clone(), c as u64)).collect(),
                ),
                KIND_SYMLINK => Content::Symlink(bn.target.clone().unwrap_or_default()),
                _ => Content::Blob(b.hashes[idx as usize].expect("base file without hash")),
            };
            self.nodes.insert(
                idx,
                Node { perm: bn.perm, mtime_s: bn.mtime_s, mtime_ns: bn.mtime_ns, size: bn.size, content, nlink: 1 },
            );
        }
        self.nodes.get_mut(&idx)
    }

    pub fn alloc(&mut self, node: Node) -> u64 {
        let idx = self.next_idx;
        self.next_idx += 1;
        self.nodes.insert(idx, node);
        idx
    }

    /// Bind a base under this workspace. Existing root entries shadow the base's.
    pub fn bind(&mut self, base: Arc<Base>) {
        let base_root: Vec<(String, u64)> =
            base.node(0).children.iter().map(|&c| (base.node(c).name.clone(), c as u64)).collect();
        self.base = Some(base);
        if let Some(Node { content: Content::Dir(m), .. }) = self.nodes.get_mut(&ROOT_IDX) {
            for (n, c) in base_root {
                m.entry(n).or_insert(c);
            }
        }
    }

    /// Blob hashes referenced by overridden nodes of this workspace.
    pub fn own_blobs(&self) -> impl Iterator<Item = &Hash> {
        self.nodes.values().filter_map(|n| match &n.content {
            Content::Blob(h) => Some(h),
            _ => None,
        })
    }

    /// Base directories that have an overridden node somewhere below them.
    fn hot_base_dirs(&self) -> std::collections::HashSet<u32> {
        let mut hot = std::collections::HashSet::new();
        if let Some(b) = &self.base {
            for &idx in self.nodes.keys() {
                if idx < OWN_START && (idx as usize) < b.len() {
                    let mut i = idx as u32;
                    while hot.insert(i) && i != 0 {
                        i = b.parent[i as usize];
                    }
                }
            }
        }
        hot
    }

    /// Visit every regular file visible in this workspace that is overridden here
    /// (callback gets the node); returns the total logical size of the view.
    fn walk_view(&self, on_own_file: &mut dyn FnMut(&Node)) -> u64 {
        let hot = self.hot_base_dirs();
        let mut total = 0u64;
        let mut stack = vec![ROOT_IDX];
        while let Some(idx) = stack.pop() {
            match self.get(idx) {
                Some(NodeRef::Own(n)) => match &n.content {
                    Content::Dir(m) => stack.extend(m.values().copied()),
                    Content::Blob(_) | Content::Upper { .. } => {
                        total += n.size;
                        on_own_file(n);
                    }
                    Content::Symlink(_) => {}
                },
                Some(NodeRef::Base(b, i)) => {
                    if hot.contains(&i) {
                        stack.extend(b.node(i).children.iter().map(|&c| c as u64));
                    } else {
                        total += b.subtree_size[i as usize];
                    }
                }
                None => {}
            }
        }
        total
    }

    /// Logical size: sum of regular file sizes visible in this workspace.
    pub fn logical_size(&self) -> u64 {
        self.walk_view(&mut |_| {})
    }

    /// Blobs reachable in this workspace's view through overridden file nodes.
    pub fn reachable_own_blobs(&self) -> Vec<(Hash, u64)> {
        let mut out = Vec::new();
        self.walk_view(&mut |n| {
            if let Content::Blob(h) = &n.content {
                out.push((*h, n.size));
            }
        });
        out
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let disk = WsDisk {
            name: self.name.clone(),
            base: self.base.as_ref().map(|b| b.disk.name.clone()),
            next_idx: self.next_idx,
            nodes: self
                .nodes
                .iter()
                .map(|(&i, n)| {
                    let mut d = NodeDisk {
                        nlink: n.nlink,
                        perm: n.perm,
                        mtime_s: n.mtime_s,
                        mtime_ns: n.mtime_ns,
                        size: n.size,
                        blob: None,
                        upper: None,
                        dir: None,
                        symlink: None,
                    };
                    match &n.content {
                        Content::Blob(h) => d.blob = Some(hex(h)),
                        Content::Upper { path, .. } => d.upper = Some(path.to_string_lossy().to_string()),
                        Content::Dir(m) => d.dir = Some(m.clone()),
                        Content::Symlink(t) => d.symlink = Some(t.clone()),
                    }
                    (i, d)
                })
                .collect(),
        };
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&disk).map_err(io::Error::other)?)?;
        fs::rename(tmp, path)
    }

    pub fn load(path: &Path, get_base: &mut dyn FnMut(&str) -> io::Result<Arc<Base>>) -> io::Result<WsState> {
        let disk: WsDisk = serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)?;
        let base = match &disk.base {
            Some(b) => Some(get_base(b)?),
            None => None,
        };
        let mut nodes = HashMap::new();
        for (i, d) in disk.nodes {
            let content = if let Some(b) = d.blob {
                Content::Blob(unhex(&b).ok_or_else(|| io::Error::other("bad hash"))?)
            } else if let Some(u) = d.upper {
                Content::Upper { path: PathBuf::from(u), generation: 0 }
            } else if let Some(m) = d.dir {
                Content::Dir(m)
            } else {
                Content::Symlink(d.symlink.unwrap_or_default())
            };
            nodes.insert(i, Node { perm: d.perm, mtime_s: d.mtime_s, mtime_ns: d.mtime_ns, size: d.size, content, nlink: d.nlink });
        }
        Ok(WsState { name: disk.name, base, nodes, next_idx: disk.next_idx, writers: HashMap::new(), deleted: false })
    }
}

pub fn now_ts() -> (i64, u32) {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    (d.as_secs() as i64, d.subsec_nanos())
}
