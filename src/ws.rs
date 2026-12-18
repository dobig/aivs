//! Per-workspace overlay state.
//!
//! A workspace is `base` (shared, immutable, Arc) plus a sparse map of *overridden* nodes.
//! Node indices `< OWN_START` refer to base nodes; an index is only present in `nodes` once it
//! has been modified in this workspace (attrs, content, or directory entries). New files and
//! dirs get indices `>= OWN_START`. Creating a workspace is therefore O(1).
//!
//! Persistence: a workspace is saved as the root hash of a Merkle tree of its whole view
//! (`ws/<name>.ws` is a tiny header). Unmodified base directories reuse the base's tree hashes and
//! identical subtrees in different workspaces are the same objects, so an unedited workspace costs
//! one small root tree. Loading diffs the saved tree against the base and only materializes the
//! subtrees that differ.

use crate::base::{Base, KIND_DIR, KIND_FILE, KIND_SYMLINK};
use crate::store::{hash_bytes, hex, unhex, Hash, Store};
use crate::tree::{self, Entry, Target};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const OWN_START: u64 = 1 << 39;
pub const ROOT_IDX: u64 = 0;

#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    /// Committed, immutable object in the CAS.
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

#[derive(Serialize, Deserialize, Clone)]
pub struct WsHeader {
    pub name: String,
    pub base: Option<String>,
    /// Root tree of the saved view.
    pub root: String,
    /// Save time (used as the mtime of directories on load).
    pub saved: i64,
}

pub fn ws_header_path(home: &Path, name: &str) -> PathBuf {
    home.join("ws").join(format!("{name}.ws"))
}

pub fn read_ws_header(path: &Path) -> io::Result<WsHeader> {
    serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)
}

pub fn list_ws_headers(home: &Path) -> io::Result<Vec<WsHeader>> {
    let mut v = vec![];
    if let Ok(rd) = fs::read_dir(home.join("ws")) {
        for e in rd {
            let p = e?.path();
            if p.extension().and_then(|x| x.to_str()) == Some("ws") {
                v.push(read_ws_header(&p)?);
            }
        }
    }
    v.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(v)
}

pub struct WsState {
    pub name: String,
    pub base: Option<Arc<Base>>,
    pub nodes: HashMap<u64, Node>,
    pub next_idx: u64,
    /// Open writable handles per node (runtime only).
    pub writers: HashMap<u64, u32>,
    pub deleted: bool,
    /// Root tree of the last save (objects reachable from it must survive gc).
    pub saved_root: Option<Hash>,
    /// Stable-path directory id -> node index cache (cleared when directories move or vanish).
    pub vid_memo: HashMap<u64, u64>,
    /// Names (parent dir, entry name) of nodes whose name differs from the base's, or that are
    /// not base nodes. Base nodes absent from this map have their base name and parent.
    pub names: HashMap<u64, Vec<(u64, String)>>,
    /// Paths changed since a sequence number (for the jj working copy's incremental snapshot).
    pub dirty: DirtyLog,
}

/// Changed workspace-relative paths, each with the sequence number of its last change.
///
/// A client (the jj working copy) remembers the sequence number it last saw; it asks for the
/// paths whose number is greater. `floor` is raised when entries are dropped (too many, or a
/// change that cannot be expressed as paths): a client older than `floor` must scan everything.
#[derive(Default)]
pub struct DirtyLog {
    pub seq: u64,
    pub floor: u64,
    pub paths: HashMap<String, u64>,
    /// Bumped on every query: a writer that marked its file after the last query need not mark it again.
    pub queries: u64,
}

/// Upper bound of remembered dirty paths; beyond it the log resets and clients rescan.
pub const DIRTY_CAP: usize = 262_144;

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
            saved_root: None,
            vid_memo: HashMap::new(),
            names: HashMap::new(),
            dirty: DirtyLog::default(),
        }
    }

    // ---------- names and dirty paths ----------

    /// Record that `child` is now also named `name` in `dir`.
    pub fn name_added(&mut self, dir: u64, name: &str, child: u64) {
        if !self.names.contains_key(&child) {
            let seed = self.base_name(child).into_iter().collect();
            self.names.insert(child, seed);
        }
        let v = self.names.get_mut(&child).unwrap();
        if !v.iter().any(|(d, n)| *d == dir && n == name) {
            v.push((dir, name.to_string()));
        }
    }

    /// Record that the entry `name` in `dir` (referring to `child`) is gone.
    pub fn name_removed(&mut self, dir: u64, name: &str, child: u64) {
        if !self.names.contains_key(&child) {
            let seed = self.base_name(child).into_iter().collect();
            self.names.insert(child, seed);
        }
        self.names.get_mut(&child).unwrap().retain(|(d, n)| !(*d == dir && n == name));
    }

    fn base_name(&self, idx: u64) -> Option<(u64, String)> {
        if idx == ROOT_IDX || idx >= OWN_START {
            return None;
        }
        let b = self.base.as_ref()?;
        if idx as usize >= b.len() {
            return None;
        }
        Some((b.parent[idx as usize] as u64, b.node(idx as u32).name.clone()))
    }

    /// Current names of a node (all of its hard links).
    pub fn names_of(&self, idx: u64) -> Vec<(u64, String)> {
        match self.names.get(&idx) {
            Some(v) => v.clone(),
            None => self.base_name(idx).into_iter().collect(),
        }
    }

    /// Workspace-relative path of a directory node ("" for the root).
    pub fn dir_path(&self, mut idx: u64) -> Option<String> {
        let mut comps = vec![];
        for _ in 0..4096 {
            if idx == ROOT_IDX {
                comps.reverse();
                return Some(comps.join("/"));
            }
            let (p, n) = match self.names.get(&idx) {
                Some(v) => v.first().cloned()?,
                None => self.base_name(idx)?,
            };
            comps.push(n);
            idx = p;
        }
        None
    }

    fn dirty_insert(&mut self, path: String) {
        if path == ".jj" || path.starts_with(".jj/") {
            return; // jj's own state (tree_state, locks) is not part of the working copy
        }
        self.dirty.seq += 1;
        let s = self.dirty.seq;
        self.dirty.paths.insert(path, s);
        if self.dirty.paths.len() > DIRTY_CAP {
            self.mark_all();
        }
    }

    /// Entry `name` of directory `dir` changed (created, removed, replaced, written).
    pub fn mark_name(&mut self, dir: u64, name: &str) {
        match self.dir_path(dir) {
            Some(d) if d.is_empty() => self.dirty_insert(name.to_string()),
            Some(d) => self.dirty_insert(format!("{d}/{name}")),
            None => self.mark_all(),
        }
    }

    /// A whole subtree appeared or vanished under this name (directory rename). Reported as a
    /// changed `<dir>/.gitignore`, which makes jj rescan the directory recursively.
    pub fn mark_tree(&mut self, dir: u64, name: &str) {
        self.mark_name(dir, &format!("{name}/.gitignore"));
    }

    /// Content or attributes of a file node changed: mark every name it has.
    pub fn mark_node(&mut self, idx: u64) {
        let names = self.names_of(idx);
        if names.is_empty() {
            return; // unlinked but open: not visible in the working copy
        }
        for (d, n) in names {
            self.mark_name(d, &n);
        }
    }

    /// Forget all dirty paths: every client must scan everything.
    pub fn mark_all(&mut self) {
        self.dirty.seq += 1;
        self.dirty.floor = self.dirty.seq;
        self.dirty.paths.clear();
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
            Some(NodeRef::Base(b, i)) => {
                b.node(i).children.iter().map(|&c| (b.node(c).name.clone(), c as u64)).collect()
            }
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
                KIND_DIR => Content::Dir(bn.children.iter().map(|&c| (b.node(c).name.clone(), c as u64)).collect()),
                KIND_SYMLINK => Content::Symlink(bn.target.clone().unwrap_or_default()),
                _ => Content::Blob(bn.hash.expect("base file without hash")),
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
        self.vid_memo.clear();
        self.mark_all();
        if let Some(Node { content: Content::Dir(m), .. }) = self.nodes.get_mut(&ROOT_IDX) {
            for (n, c) in base_root {
                m.entry(n).or_insert(c);
            }
        }
    }

    /// Object hashes referenced by overridden file nodes of this workspace.
    pub fn own_blobs(&self) -> impl Iterator<Item = &Hash> {
        self.nodes.values().filter_map(|n| match &n.content {
            Content::Blob(h) => Some(h),
            _ => None,
        })
    }

    /// Base directories that have an overridden node somewhere below them.
    fn hot_base_dirs(&self) -> HashSet<u32> {
        let mut hot = HashSet::new();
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

    /// Logical size: sum of regular file sizes visible in this workspace.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn logical_size(&self) -> u64 {
        let hot = self.hot_base_dirs();
        let mut total = 0u64;
        let mut stack = vec![ROOT_IDX];
        let mut seen = HashSet::new();
        while let Some(idx) = stack.pop() {
            match self.get(idx) {
                Some(NodeRef::Own(n)) => match &n.content {
                    Content::Dir(m) => stack.extend(m.values().copied()),
                    Content::Blob(_) | Content::Upper { .. } => {
                        if seen.insert(idx) {
                            total += n.size;
                        }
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

    /// Hard-link group ids: for every own file with nlink > 1, a stable id derived from the
    /// lexicographically smallest path it is reachable at (deterministic for identical layouts).
    fn link_groups(&self, hot: &HashSet<u32>) -> HashMap<u64, u64> {
        let mut min_path: HashMap<u64, String> = HashMap::new();
        if !self.nodes.values().any(|n| n.nlink > 1 && n.kind() == KIND_FILE) {
            return HashMap::new();
        }
        let mut stack: Vec<(u64, String)> = vec![(ROOT_IDX, String::new())];
        while let Some((idx, path)) = stack.pop() {
            let descend = match self.get(idx) {
                Some(NodeRef::Own(n)) => n.kind() == KIND_DIR,
                Some(NodeRef::Base(_, i)) => hot.contains(&i),
                None => false,
            };
            if !descend {
                continue;
            }
            for (name, c) in self.children(idx) {
                let p = format!("{path}/{name}");
                match self.nodes.get(&c) {
                    Some(n) if n.nlink > 1 && n.kind() == KIND_FILE => {
                        let e = min_path.entry(c).or_insert_with(|| p.clone());
                        if p < *e {
                            *e = p;
                        }
                    }
                    _ => stack.push((c, p)),
                }
            }
        }
        min_path
            .into_iter()
            .map(|(idx, p)| {
                let h = hash_bytes(p.as_bytes());
                (idx, u64::from_le_bytes(h[..8].try_into().unwrap()) | 1)
            })
            .collect()
    }

    /// Write the tree objects of this workspace's view into the store; returns the root tree.
    pub fn save_tree(&self, store: &Store) -> io::Result<Hash> {
        let hot = self.hot_base_dirs();
        let links = self.link_groups(&hot);
        self.tree_of(store, ROOT_IDX, &hot, &links)
    }

    fn tree_of(&self, store: &Store, idx: u64, hot: &HashSet<u32>, links: &HashMap<u64, u64>) -> io::Result<Hash> {
        if let Some(NodeRef::Base(b, i)) = self.get(idx) {
            if !hot.contains(&i) {
                return Ok(b.node(i).hash.unwrap());
            }
        }
        let kids = self.children(idx);
        let mut entries = Vec::with_capacity(kids.len());
        for (name, c) in kids {
            let e = match self.get(c) {
                None => continue,
                Some(NodeRef::Base(b, i)) => {
                    let mut e = b.entry(i);
                    e.name = name;
                    if e.kind == KIND_DIR {
                        e.target = Target::Hash(self.tree_of(store, c, hot, links)?);
                    }
                    e
                }
                Some(NodeRef::Own(n)) => {
                    let (kind, target) = match &n.content {
                        Content::Dir(_) => (KIND_DIR, Target::Hash(self.tree_of(store, c, hot, links)?)),
                        Content::Blob(h) => (KIND_FILE, Target::Hash(*h)),
                        Content::Upper { path, .. } => {
                            (KIND_FILE, Target::Upper(path.file_name().unwrap().to_string_lossy().to_string()))
                        }
                        Content::Symlink(t) => (KIND_SYMLINK, Target::Symlink(t.clone())),
                    };
                    let size = match &n.content {
                        Content::Upper { path, .. } => fs::metadata(path).map(|m| m.len()).unwrap_or(n.size),
                        _ => n.size,
                    };
                    Entry {
                        name,
                        kind,
                        perm: n.perm,
                        mtime_s: if kind == KIND_DIR { 0 } else { n.mtime_s },
                        mtime_ns: if kind == KIND_DIR { 0 } else { n.mtime_ns },
                        size: if kind == KIND_FILE { size } else { 0 },
                        target,
                        link: links.get(&c).copied().unwrap_or(0),
                    }
                }
            };
            entries.push(e);
        }
        Ok(store.put(&tree::encode(&entries))?.0)
    }

    /// Rebuild a workspace from a saved header: diff its tree against the base and only
    /// materialize what differs.
    pub fn load(
        store: &Store,
        hdr: &WsHeader,
        get_base: &mut dyn FnMut(&str) -> io::Result<Arc<Base>>,
    ) -> io::Result<WsState> {
        let mut st = WsState::new(&hdr.name);
        if let Some(b) = &hdr.base {
            st.base = Some(get_base(b)?);
        }
        let root = unhex(&hdr.root).ok_or_else(|| io::Error::other("bad root hash"))?;
        let mut links = HashMap::new();
        let base_root = st.base.as_ref().map(|_| 0u32);
        let m = st.load_dir(store, &root, base_root, hdr.saved, &mut links)?;
        if let Some(Node { content: Content::Dir(r), mtime_s, .. }) = st.nodes.get_mut(&ROOT_IDX) {
            *r = m;
            *mtime_s = hdr.saved;
        }
        st.saved_root = Some(root);
        // Names of overridden/new nodes (base nodes keep their base names unless overridden).
        let mut names: HashMap<u64, Vec<(u64, String)>> = HashMap::new();
        for (&d, n) in &st.nodes {
            if let Content::Dir(m) = &n.content {
                for (name, &c) in m {
                    names.entry(c).or_default().push((d, name.clone()));
                }
            }
        }
        st.names = names;
        Ok(st)
    }

    fn load_dir(
        &mut self,
        store: &Store,
        tree_h: &Hash,
        base_dir: Option<u32>,
        dir_mtime: i64,
        links: &mut HashMap<u64, u64>,
    ) -> io::Result<BTreeMap<String, u64>> {
        let entries = tree::decode(&store.read(tree_h)?)?;
        let base = self.base.clone();
        let mut m = BTreeMap::new();
        for e in entries {
            let bc = match (&base, base_dir) {
                (Some(b), Some(d)) => b.find_child(d, &e.name).map(|c| (b.clone(), c)),
                _ => None,
            };
            let idx = match e.kind {
                KIND_DIR => {
                    let th = *e.hash().ok_or_else(|| io::Error::other("dir entry without tree"))?;
                    match &bc {
                        Some((b, c)) if b.node(*c).kind == KIND_DIR => {
                            if b.node(*c).hash == Some(th) && b.node(*c).perm == e.perm {
                                *c as u64
                            } else {
                                let sub = self.load_dir(store, &th, Some(*c), dir_mtime, links)?;
                                self.nodes.insert(
                                    *c as u64,
                                    Node { perm: e.perm, mtime_s: dir_mtime, mtime_ns: 0, size: 0, content: Content::Dir(sub), nlink: 1 },
                                );
                                *c as u64
                            }
                        }
                        _ => {
                            let sub = self.load_dir(store, &th, None, dir_mtime, links)?;
                            self.alloc(Node { perm: e.perm, mtime_s: dir_mtime, mtime_ns: 0, size: 0, content: Content::Dir(sub), nlink: 1 })
                        }
                    }
                }
                _ => {
                    if e.link != 0 {
                        if let Some(&i) = links.get(&e.link) {
                            if let Some(n) = self.nodes.get_mut(&i) {
                                n.nlink += 1;
                            }
                            m.insert(e.name, i);
                            continue;
                        }
                    }
                    let same_as_base = match &bc {
                        Some((b, c)) => e.link == 0 && b.entry(*c) == Entry { name: b.node(*c).name.clone(), ..e.clone() },
                        None => false,
                    };
                    if same_as_base {
                        bc.as_ref().unwrap().1 as u64
                    } else {
                        let content = match &e.target {
                            Target::Hash(h) => Content::Blob(*h),
                            Target::Upper(n) => Content::Upper { path: store.tmp_dir().join(n), generation: 0 },
                            Target::Symlink(t) => Content::Symlink(t.clone()),
                        };
                        let size = if e.kind == KIND_SYMLINK {
                            if let Target::Symlink(t) = &e.target { t.len() as u64 } else { 0 }
                        } else {
                            e.size
                        };
                        let i = self.alloc(Node { perm: e.perm, mtime_s: e.mtime_s, mtime_ns: e.mtime_ns, size, content, nlink: 1 });
                        if e.link != 0 {
                            links.insert(e.link, i);
                        }
                        i
                    }
                }
            };
            m.insert(e.name, idx);
        }
        Ok(m)
    }

    pub fn header(&self, root: &Hash) -> WsHeader {
        WsHeader {
            name: self.name.clone(),
            base: self.base.as_ref().map(|b| b.name().to_string()),
            root: hex(root),
            saved: now_ts().0,
        }
    }
}

pub fn write_ws_header(home: &Path, h: &WsHeader) -> io::Result<()> {
    let p = ws_header_path(home, &h.name);
    let tmp = p.with_extension("ws.tmp");
    fs::write(&tmp, serde_json::to_vec(h).map_err(io::Error::other)?)?;
    fs::rename(tmp, p)
}

pub fn now_ts() -> (i64, u32) {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    (d.as_secs() as i64, d.subsec_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aivs-ws-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn blob(store: &Store, s: &str) -> Hash {
        store.put(s.as_bytes()).unwrap().0
    }

    fn mkfile(st: &mut WsState, dir: u64, name: &str, h: Hash, size: u64) -> u64 {
        let i = st.alloc(Node { perm: 0o644, mtime_s: 100, mtime_ns: 5, size, content: Content::Blob(h), nlink: 1 });
        if let Some(Content::Dir(m)) = st.materialize(dir).map(|n| &mut n.content) {
            m.insert(name.into(), i);
        }
        i
    }

    fn mkdir(st: &mut WsState, dir: u64, name: &str) -> u64 {
        let i = st.alloc(Node { perm: 0o755, mtime_s: 1, mtime_ns: 0, size: 0, content: Content::Dir(BTreeMap::new()), nlink: 1 });
        if let Some(Content::Dir(m)) = st.materialize(dir).map(|n| &mut n.content) {
            m.insert(name.into(), i);
        }
        i
    }

    #[test]
    fn identical_subtrees_are_shared_and_reload_roundtrips() {
        let d = tmpdir("merkle");
        let store = Store::open(&d.join("store")).unwrap();
        // Base: src/a.txt
        let src = d.join("src");
        fs::create_dir_all(src.join("src")).unwrap();
        fs::write(src.join("src/a.txt"), "hello").unwrap();
        let (root, _) = crate::base::import(&store, &src, &[], false).unwrap();
        let hdr = crate::base::BaseHeader { name: "b".into(), root: hex(&root), source_dir: String::new(), jj_rev: None, created: 7, auto: false, trusted: false };
        let base = Arc::new(Base::expand(&store, hdr).unwrap());

        // Two workspaces install the same "node_modules" tree independently.
        let mut roots = vec![];
        let mut wss = vec![];
        for name in ["w1", "w2"] {
            let mut st = WsState::new(name);
            st.bind(base.clone());
            let nm = mkdir(&mut st, ROOT_IDX, "node_modules");
            for i in 0..50 {
                let p = mkdir(&mut st, nm, &format!("pkg{i}"));
                let h = blob(&store, &format!("index of {i}"));
                let f = mkfile(&mut st, p, "index.js", h, 10);
                // hard link inside the workspace
                st.nodes.get_mut(&f).unwrap().nlink = 2;
                if let Some(Content::Dir(m)) = st.materialize(p).map(|n| &mut n.content) {
                    m.insert("alias.js".into(), f);
                }
            }
            let r = st.save_tree(&store).unwrap();
            roots.push(r);
            wss.push(st);
        }
        assert_eq!(roots[0], roots[1], "identical views have identical root trees");
        // An unedited workspace's tree is the base's root (plus nothing).
        let mut st3 = WsState::new("w3");
        st3.bind(base.clone());
        assert_eq!(st3.save_tree(&store).unwrap(), base.root_tree());

        // Reload w1 and check content, links and that unmodified base nodes are not overridden.
        let hdr = wss[0].header(&roots[0]);
        let mut gb = |_: &str| Ok(base.clone());
        let back = WsState::load(&store, &hdr, &mut gb).unwrap();
        let nm = back.lookup_child(ROOT_IDX, "node_modules").unwrap();
        let p7 = back.lookup_child(nm, "pkg7").unwrap();
        let a = back.lookup_child(p7, "index.js").unwrap();
        let b = back.lookup_child(p7, "alias.js").unwrap();
        assert_eq!(a, b, "hard link restored");
        assert_eq!(back.nodes[&a].nlink, 2);
        let srcdir = back.lookup_child(ROOT_IDX, "src").unwrap();
        assert!(srcdir < OWN_START && !back.nodes.contains_key(&srcdir), "base subtree not materialized");
        assert_eq!(back.save_tree(&store).unwrap(), roots[0], "reload is lossless");
        assert_eq!(back.logical_size(), wss[0].logical_size());
        fs::remove_dir_all(&d).unwrap();
    }
}
