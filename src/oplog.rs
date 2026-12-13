//! Bounded jj operation log for repos with many aivs workspaces (docs/jj-dist.md §10).
//!
//! Every jj operation stores a view that lists every workspace's working-copy commit, so with N
//! workspaces each operation costs O(N) bytes and the history grows without bound. jj itself
//! can only shrink it with `jj op abandon ..X` + `jj util gc`. This module does the same thing
//! automatically, on a size policy, and safely for the other workspaces:
//!
//! * keep the newest operations whose views total at most `aivs.op-log.max-size` bytes (but at
//!   least `aivs.op-log.min-ops` operations); everything older is cut off (as `jj op abandon
//!   ..X`): the kept operations are rewritten onto the root operation;
//! * every workspace's working-copy state records the operation it was last updated at; upstream
//!   `jj op abandon` only remaps the current workspace (the others become "stale" / "operation
//!   not found"). Here every workspace of the repo is remapped (under its working-copy lock) to
//!   the rewritten operation. If its operation X was cut off, X's stand-in must show the same
//!   working-copy commit for that workspace (jj's staleness check and `update-stale` read it
//!   there): the oldest kept operation if it does (the usual case: an idle workspace), else X
//!   itself is kept, spliced in below the kept range ("pinned");
//! * the index segments of the rewritten operations are linked to the new ids (no reindex);
//! * `OpStore::gc` then deletes unreachable operations and views older than
//!   `aivs.op-log.gc-grace` seconds (the old ids of recent operations stay for that long).
//!
//! The check after each command is incremental: `.jj/repo/aivs_op_log` remembers the head and
//! the view bytes accumulated up to it, so only operations created since are read.

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use jj_lib::lock::FileLock;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::op_store::{OpStore, Operation, OperationId, ViewId};
use jj_lib::repo::RepoLoader;

#[derive(Clone, Debug)]
pub struct Policy {
    /// Bytes of views to keep (0 = never prune automatically).
    pub max_size: u64,
    /// Always keep at least this many operations.
    pub min_ops: usize,
    /// Unreachable operations and views younger than this are not deleted yet.
    pub grace: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Policy { max_size: 512 << 20, min_ops: 200, grace: Duration::from_secs(600) }
    }
}

/// Parse `123`, `64K`, `512M`, `1G`, `2GiB`... (bytes).
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: u64 = n.parse().ok()?;
    let m = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        _ => return None,
    };
    Some(n * m)
}

#[derive(Debug, Default)]
pub struct Stats {
    pub ops_walked: usize,
    pub kept: usize,
    pub kept_bytes: u64,
    pub workspaces_remapped: usize,
    /// Cut-off operations kept because a workspace's working copy needs them.
    pub pinned: usize,
    pub index_links: usize,
    pub new_head: Option<OperationId>,
    /// Something was cut off.
    pub pruned: bool,
    pub ms: u128,
}

struct Node {
    id: OperationId,
    op: Operation,
    /// Size of its view file, counted once per view.
    bytes: u64,
}

fn end_ms(op: &Operation) -> i64 {
    op.metadata.time.end.timestamp.0
}

/// Walks the op DAG from `head`, newest first. Stops expanding at `stop`; `until` decides,
/// given the node and the running totals, whether to stop the walk (the node is not taken).
struct Walker<'a> {
    store: &'a dyn OpStore,
    views: PathBuf,
    seen_views: HashSet<ViewId>,
    heap: BinaryHeap<(i64, OperationId)>,
    queued: HashSet<OperationId>,
}

impl<'a> Walker<'a> {
    async fn new(store: &'a dyn OpStore, repo_path: &Path, head: &OperationId) -> Result<Walker<'a>> {
        let mut w = Walker {
            store,
            views: repo_path.join("op_store").join("views"),
            seen_views: HashSet::new(),
            heap: BinaryHeap::new(),
            queued: HashSet::new(),
        };
        if head != store.root_operation_id() {
            let op = store.read_operation(head).await?;
            w.queued.insert(head.clone());
            w.heap.push((end_ms(&op), head.clone()));
        }
        Ok(w)
    }

    /// Next operation (newest first); `expand`: queue its parents.
    async fn next(&mut self, expand: impl Fn(&OperationId) -> bool) -> Result<Option<Node>> {
        let Some((_, id)) = self.heap.pop() else { return Ok(None) };
        let op = self.store.read_operation(&id).await?;
        let bytes = if self.seen_views.insert(op.view_id.clone()) {
            std::fs::metadata(self.views.join(op.view_id.hex())).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        if expand(&id) {
            for p in &op.parents {
                if p != self.store.root_operation_id() && self.queued.insert(p.clone()) {
                    let pop = self.store.read_operation(p).await?;
                    self.heap.push((end_ms(&pop), p.clone()));
                }
            }
        }
        Ok(Some(Node { id, op, bytes }))
    }
}

const STAMP: &str = "aivs_op_log";

fn read_stamp(repo_path: &Path) -> Option<(OperationId, u64, u64)> {
    let s = std::fs::read_to_string(repo_path.join(STAMP)).ok()?;
    let mut it = s.split_whitespace();
    let h = OperationId::try_from_hex(it.next()?)?;
    let b = it.next()?.parse().ok()?;
    Some((h, b, it.next().and_then(|n| n.parse().ok()).unwrap_or(0)))
}

/// `head`, view bytes up to it, operations since the last prune.
fn write_stamp(repo_path: &Path, head: &OperationId, bytes: u64, ops: u64) {
    let p = repo_path.join(STAMP);
    let tmp = repo_path.join(format!("{STAMP}.{}", std::process::id()));
    if std::fs::write(&tmp, format!("{} {bytes} {ops}\n", head.hex())).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// After a command: account for the operations created since the last check and prune if the
/// views exceed 1.5 × max-size and at least min-ops/2 operations were added since the last prune
/// (min-ops can keep more than max-size: without the second condition every command would prune).
/// Returns the prune stats if it pruned.
pub async fn maybe_prune(loader: &RepoLoader, repo_path: &Path, policy: &Policy) -> Result<Option<Stats>> {
    if policy.max_size == 0 {
        return Ok(None);
    }
    let heads = loader.op_heads_store().get_op_heads().await?;
    let [head] = &heads[..] else { return Ok(None) };
    let stamp = read_stamp(repo_path);
    let due = |bytes: u64, ops: u64| bytes > policy.max_size + policy.max_size / 2 && ops >= (policy.min_ops as u64 / 2).max(1);
    if let Some((h, b, o)) = &stamp
        && h == head
    {
        if !due(*b, *o) {
            return Ok(None);
        }
    } else {
        let store = loader.op_store().as_ref();
        let mut w = Walker::new(store, repo_path, head).await?;
        let stop = stamp.as_ref().map(|s| s.0.clone());
        let (mut bytes, mut ops, mut found) = (0u64, 0u64, false);
        while let Some(n) = w.next(|id| Some(id) != stop.as_ref()).await? {
            if Some(&n.id) == stop.as_ref() {
                found = true;
                continue;
            }
            bytes += n.bytes;
            ops += 1;
        }
        let (total, ops) = match (&stamp, found) {
            (Some((_, b, o)), true) => (b + bytes, o + ops),
            _ => (bytes, ops),
        };
        write_stamp(repo_path, head, total, ops);
        if !due(total, ops) {
            return Ok(None);
        }
    }
    let st = prune(loader, repo_path, policy, false).await?;
    Ok(st.pruned.then_some(st))
}

/// Cut the op log down to `policy` now (`jj aivs op-prune`).
pub async fn prune(loader: &RepoLoader, repo_path: &Path, policy: &Policy, dry_run: bool) -> Result<Stats> {
    let t0 = Instant::now();
    // One pruner at a time; skip (don't wait) if another process is pruning.
    let Some(_plock) = FileLock::try_lock(repo_path.join("aivs_op_prune.lock")).map_err(|e| anyhow!("{e}"))? else {
        return Err(anyhow!("another process is pruning the operation log"));
    };
    let ohs = loader.op_heads_store();
    let _hlock = ohs.lock().await?;
    let heads = ohs.get_op_heads().await?;
    let [head] = &heads[..] else {
        return Err(anyhow!("the operation log has {} heads; run any jj command to merge them first", heads.len()));
    };
    let store = loader.op_store().as_ref();
    let root = store.root_operation_id().clone();
    let mut st = Stats::default();

    // 1. The operations to keep: newest first, within max-size (at least min-ops).
    let mut w = Walker::new(store, repo_path, head).await?;
    let mut keep: Vec<Node> = vec![];
    let mut cut = false;
    while let Some(n) = w.next(|_| true).await? {
        st.ops_walked += 1;
        if keep.len() >= policy.min_ops && st.kept_bytes + n.bytes > policy.max_size {
            cut = true;
            break;
        }
        st.kept_bytes += n.bytes;
        keep.push(n);
    }
    st.kept = keep.len();
    if !cut || keep.is_empty() {
        st.new_head = Some(head.clone());
        if !dry_run {
            // Nothing to cut; still delete what earlier prunes left for the grace period.
            let keep_newer = SystemTime::now().checked_sub(policy.grace).unwrap_or(SystemTime::UNIX_EPOCH);
            store.gc(std::slice::from_ref(head), keep_newer).await?;
            write_stamp(repo_path, head, st.kept_bytes, 0);
        }
        st.ms = t0.elapsed().as_millis();
        return Ok(st);
    }
    if dry_run {
        st.ms = t0.elapsed().as_millis();
        return Ok(st);
    }
    let idx: HashMap<OperationId, usize> = keep.iter().enumerate().map(|(i, n)| (n.id.clone(), i)).collect();
    // The oldest kept operations: those with a parent that is cut off.
    let bottom = (0..keep.len())
        .filter(|&i| keep[i].op.parents.iter().any(|p| !idx.contains_key(p)))
        .min_by_key(|&i| end_ms(&keep[i].op))
        .unwrap_or(keep.len() - 1);
    let head_ms = end_ms(&keep[idx[head]].op);

    if std::env::var_os("AIVS_OPLOG_DEBUG").is_some() { eprintln!("oplog: {:?} before {}", t0.elapsed(), "// 2. Workspaces who"); }
    // 2. Workspaces whose working copy was last updated at a cut-off operation X. Standing in for
    //    X, an operation must show the same working-copy commit for that workspace (jj's
    //    staleness check and `update-stale` read it from there): the oldest kept operation if
    //    its view does, else X itself is kept ("pinned"), spliced in below the kept range.
    let head_view = store.read_view(&keep[idx[head]].op.view_id).await?;
    let bottom_view = store.read_view(&keep[bottom].op.view_id).await?;
    let mut wss: Vec<(WorkspaceNameBuf, PathBuf)> = vec![];
    // The workspace store, read once (its API reads the whole file per lookup: O(N²) here).
    let paths = read_workspace_paths(repo_path);
    for name in head_view.wc_commit_ids.keys() {
        let path = match paths.as_ref().map(|m| m.get(name.as_str())) {
            Some(Some(p)) => p.clone(),
            Some(None) => continue,
            None => {
                let Ok(Some(p)) = loader.workspace_store().get_workspace_path(name) else { continue };
                p
            }
        };
        let wc = path.join(".jj").join("working_copy");
        if wc.join("checkout").is_file() {
            wss.push((name.clone(), wc));
        }
    }
    let mut to_bottom: HashSet<OperationId> = HashSet::new();
    let mut pins: HashMap<OperationId, Operation> = HashMap::new();
    let mut wc_of: HashMap<OperationId, Option<BTreeMap<WorkspaceNameBuf, CommitId>>> = HashMap::new();
    let mut op_cache: HashMap<OperationId, Option<Operation>> = HashMap::new();
    for (name, wc) in &wss {
        let Ok(Some(x)) = read_checkout_op(wc) else { continue };
        if idx.contains_key(&x) || pins.contains_key(&x) {
            continue;
        }
        if !op_cache.contains_key(&x) {
            let r = store.read_operation(&x).await.ok();
            op_cache.insert(x.clone(), r);
        }
        let op = match op_cache[&x].clone() {
            Some(op) => op,
            None => {
                to_bottom.insert(x); // already gone: the best we can do
                continue;
            }
        };
        if end_ms(&op) > head_ms {
            continue; // newer than this prune (a concurrent command): leave it
        }
        if !wc_of.contains_key(&x) {
            let v = store.read_view(&op.view_id).await.ok().map(|v| v.wc_commit_ids);
            wc_of.insert(x.clone(), v);
        }
        let here = wc_of[&x].as_ref().and_then(|m| m.get(name));
        if std::env::var_os("AIVS_OPLOG_DEBUG").is_some() {
            eprintln!(
                "oplog: {} at {} ({}): {:?} vs bottom {:?}",
                name.as_symbol(),
                &x.hex()[..12],
                op.metadata.description,
                here.map(|c| c.hex()[..8].to_string()),
                bottom_view.wc_commit_ids.get(name).map(|c| c.hex()[..8].to_string())
            );
        }
        // Per operation: pinned if any workspace at it needs that (exact for all of them).
        if here.is_some() && here == bottom_view.wc_commit_ids.get(name) {
            to_bottom.insert(x);
        } else {
            to_bottom.remove(&x);
            pins.insert(x, op);
        }
    }
    drop(wc_of);
    drop(op_cache);

    if std::env::var_os("AIVS_OPLOG_DEBUG").is_some() { eprintln!("oplog: {:?} before {}", t0.elapsed(), "// 3. Rewrite: the p"); }
    // 3. Rewrite: the pinned operations as a chain on the root operation (oldest first), then the
    //    kept ones on top of it, parents first (Kahn's order).
    let mut map: HashMap<OperationId, OperationId> = HashMap::new();
    let mut pin_list: Vec<(OperationId, Operation)> = pins.into_iter().collect();
    pin_list.sort_by_key(|(_, op)| end_ms(op));
    let mut floor = root.clone();
    for (id, op) in &pin_list {
        let mut data = op.clone();
        data.parents = vec![floor.clone()];
        floor = store.write_operation(&data).await?;
        map.insert(id.clone(), floor.clone());
    }
    st.pinned = pin_list.len();
    let mut pending: Vec<usize> = keep.iter().map(|n| n.op.parents.iter().filter(|p| idx.contains_key(*p)).count()).collect();
    let mut children: Vec<Vec<usize>> = vec![vec![]; keep.len()];
    for (i, n) in keep.iter().enumerate() {
        for p in &n.op.parents {
            if let Some(&j) = idx.get(p) {
                children[j].push(i);
            }
        }
    }
    let mut ready: Vec<usize> = (0..keep.len()).filter(|&i| pending[i] == 0).collect();
    let mut done = 0;
    while let Some(i) = ready.pop() {
        let n = &keep[i];
        let mut data = n.op.clone();
        let mut floor_once = Some(floor.clone());
        data.parents = n
            .op
            .parents
            .iter()
            .filter_map(|p| if idx.contains_key(p) { map.get(p).cloned() } else { floor_once.take() })
            .collect();
        let new_id = store.write_operation(&data).await?;
        map.insert(n.id.clone(), new_id);
        done += 1;
        for &c in &children[i] {
            pending[c] -= 1;
            if pending[c] == 0 {
                ready.push(c);
            }
        }
    }
    if done != keep.len() {
        return Err(anyhow!("operation graph has a cycle?"));
    }
    let new_head = map[head].clone();
    let new_bottom = map[&keep[bottom].id].clone();
    if std::env::var_os("AIVS_OPLOG_DEBUG").is_some() { eprintln!("oplog: {:?} before {}", t0.elapsed(), "// 4. Index:"); }
    // 4. Index: the rewritten operations index exactly the same commits.
    let links = repo_path.join("index").join("op_links");
    if links.is_dir() {
        for (old, new) in &map {
            if old != new && std::fs::copy(links.join(old.hex()), links.join(new.hex())).is_ok() {
                st.index_links += 1;
            }
        }
    }

    // Working copies at cut-off operations shown by the oldest kept one (after the index links:
    // the old operation's index is older than its stand-in's).
    for x in to_bottom {
        map.insert(x, new_bottom.clone());
    }

    if std::env::var_os("AIVS_OPLOG_DEBUG").is_some() { eprintln!("oplog: {:?} before {}", t0.elapsed(), "// 5. The new head."); }
    // 5. The new head.
    ohs.update_op_heads(std::slice::from_ref(head), &new_head).await?;

    if std::env::var_os("AIVS_OPLOG_DEBUG").is_some() { eprintln!("oplog: {:?} before {}", t0.elapsed(), "// 6. Every workspac"); }
    // 6. Every workspace's working copy: its operation id, remapped (under its lock; one that
    //    moved meanwhile to an operation we don't know is left alone).
    {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let remapped = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|sc| {
            for _ in 0..8.min(wss.len().max(1)) {
                sc.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some((name, wc)) = wss.get(i) else { break };
                        match remap_checkout(wc, &map) {
                            Ok(true) => {
                                remapped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            Ok(false) => {}
                            Err(e) => eprintln!("Warning: workspace {}: operation id not remapped: {e:#}", name.as_symbol()),
                        }
                    }
                });
            }
        });
        st.workspaces_remapped = remapped.into_inner();
    }


    if std::env::var_os("AIVS_OPLOG_DEBUG").is_some() { eprintln!("oplog: {:?} before {}", t0.elapsed(), "// 7. Delete what is"); }
    // 7. Delete what is unreachable now (older than the grace period).
    let keep_newer = SystemTime::now().checked_sub(policy.grace).unwrap_or(SystemTime::UNIX_EPOCH);
    store.gc(std::slice::from_ref(&new_head), keep_newer).await?;
    if std::env::var_os("AIVS_OPLOG_DEBUG").is_some() { eprintln!("oplog: {:?} after gc", t0.elapsed()); }
    write_stamp(repo_path, &new_head, st.kept_bytes, 0);
    st.new_head = Some(new_head);
    st.pruned = true;
    st.ms = t0.elapsed().as_millis();
    Ok(st)
}

/// `.jj/repo/workspace_store/index` of jj's simple workspace store (protobuf `Workspaces {
/// repeated Workspace { string name = 1; bytes path = 2 } }`, paths relative to the repo dir):
/// name -> path. None if it isn't that store or can't be parsed (then the store API is used).
fn read_workspace_paths(repo_path: &Path) -> Option<HashMap<String, PathBuf>> {
    let dir = repo_path.join("workspace_store");
    if std::fs::read_to_string(dir.join("type")).ok()?.trim() != "simple_workspace_store" {
        return None;
    }
    let buf = std::fs::read(dir.join("index")).ok()?;
    let mut out = HashMap::new();
    for (f, w) in parse_proto(&buf)? {
        if f != 1 {
            return None;
        }
        let fields = parse_proto(w)?;
        let name = std::str::from_utf8(fields.iter().find(|x| x.0 == 1)?.1).ok()?;
        let rel = std::str::from_utf8(fields.iter().find(|x| x.0 == 2)?.1).ok()?;
        // Resolve `..` lexically, as jj does.
        let mut p = PathBuf::new();
        for c in repo_path.join(rel).components() {
            match c {
                std::path::Component::ParentDir => {
                    p.pop();
                }
                std::path::Component::CurDir => {}
                c => p.push(c),
            }
        }
        out.insert(name.to_string(), p);
    }
    Some(out)
}

/// Register many workspaces in jj's simple workspace store with one locked read-modify-write
/// (`WorkspaceStore::add` rewrites the whole file per workspace). Same format and locking as
/// upstream; returns false if the store isn't the simple one (then use `add`).
pub fn add_workspaces(repo_path: &Path, entries: &[(String, PathBuf)]) -> Result<bool> {
    let dir = repo_path.join("workspace_store");
    if std::fs::read_to_string(dir.join("type")).map(|t| t.trim() != "simple_workspace_store").unwrap_or(true) {
        return Ok(false);
    }
    let index = dir.join("index");
    let _lock = FileLock::lock(index.with_extension("lock")).map_err(|e| anyhow!("{e}"))?;
    let buf = std::fs::read(&index)?;
    let old = parse_proto(&buf).ok_or_else(|| anyhow!("cannot parse {}", index.display()))?;
    let names: HashSet<&str> = entries.iter().map(|e| e.0.as_str()).collect();
    let mut out = Vec::with_capacity(buf.len() + entries.len() * 64);
    let field = |out: &mut Vec<u8>, n: u64, b: &[u8]| {
        put_varint(out, n << 3 | 2);
        put_varint(out, b.len() as u64);
        out.extend_from_slice(b);
    };
    for (f, w) in old {
        let name = parse_proto(w).and_then(|fs| fs.iter().find(|x| x.0 == 1).map(|x| x.1.to_vec()));
        if f == 1 && name.as_deref().is_some_and(|n| names.contains(std::str::from_utf8(n).unwrap_or(""))) {
            continue; // replaced, as `add` does
        }
        field(&mut out, f, w);
    }
    let repo_abs = std::fs::canonicalize(repo_path)?;
    for (name, path) in entries {
        let rel = jj_lib::file_util::relative_path(&repo_abs, path);
        let rel = if rel.is_relative() { jj_lib::file_util::slash_path(&rel).into_owned() } else { rel };
        let mut w = vec![];
        field(&mut w, 1, name.as_bytes());
        field(&mut w, 2, rel.as_os_str().as_encoded_bytes());
        field(&mut out, 1, &w);
    }
    let tmp = dir.join(format!("index.aivs-{}", std::process::id()));
    std::fs::write(&tmp, &out)?;
    std::fs::rename(&tmp, &index)?;
    Ok(true)
}

fn read_checkout_op(wc: &Path) -> Result<Option<OperationId>> {
    let buf = std::fs::read(wc.join("checkout"))?;
    let fields = parse_proto(&buf).ok_or_else(|| anyhow!("cannot parse {}/checkout", wc.display()))?;
    Ok(fields.iter().find(|f| f.0 == 2).map(|f| OperationId::new(f.1.to_vec())))
}

/// `checkout` (LocalWorkingCopy's, also aivs's): protobuf `{ bytes operation_id = 2; string
/// workspace_name = 3; }`. Rewrites field 2 if it is in `map`, keeps everything else.
fn remap_checkout(wc: &Path, map: &HashMap<OperationId, OperationId>) -> Result<bool> {
    let _lock = FileLock::lock(wc.join("working_copy.lock")).map_err(|e| anyhow!("{e}"))?;
    let path = wc.join("checkout");
    let buf = std::fs::read(&path).with_context(|| path.display().to_string())?;
    let fields = parse_proto(&buf).ok_or_else(|| anyhow!("cannot parse {}", path.display()))?;
    let old = fields.iter().find(|f| f.0 == 2).map(|f| OperationId::new(f.1.to_vec())).ok_or_else(|| anyhow!("no operation id"))?;
    let Some(new) = map.get(&old) else { return Ok(false) };
    let mut out = Vec::with_capacity(buf.len());
    for (field, bytes) in &fields {
        let b: &[u8] = if *field == 2 { new.as_bytes() } else { bytes };
        out.push((field << 3 | 2) as u8);
        put_varint(&mut out, b.len() as u64);
        out.extend_from_slice(b);
    }
    let tmp = wc.join(format!("checkout.aivs-{}", std::process::id()));
    std::fs::write(&tmp, &out)?;
    std::fs::rename(&tmp, &path)?;
    Ok(true)
}

fn get_varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let x = *b.get(*i)?;
        *i += 1;
        v |= ((x & 0x7f) as u64) << shift;
        if x & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Length-delimited fields only (all the checkout message has).
pub fn parse_proto(b: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut i = 0;
    let mut out = vec![];
    while i < b.len() {
        let key = get_varint(b, &mut i)?;
        if key & 7 != 2 || key >> 3 > 15 {
            return None;
        }
        let len = get_varint(b, &mut i)? as usize;
        out.push((key >> 3, b.get(i..i + len)?));
        i += len;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_proto_roundtrip() {
        let orig = vec![0x12, 3, 1, 2, 3, 0x1a, 2, b'w', b'1'];
        let f = parse_proto(&orig).unwrap();
        assert_eq!(f, vec![(2, &[1u8, 2, 3][..]), (3, &b"w1"[..])]);
        let mut b = vec![];
        for (field, bytes) in &f {
            b.push((field << 3 | 2) as u8);
            put_varint(&mut b, bytes.len() as u64);
            b.extend_from_slice(bytes);
        }
        assert_eq!(b, vec![0x12, 3, 1, 2, 3, 0x1a, 2, b'w', b'1']);
        assert_eq!(parse_size("512M"), Some(512 << 20));
        assert_eq!(parse_size("2GiB"), Some(2 << 30));
        assert_eq!(parse_size("100"), Some(100));
        assert_eq!(parse_size("x"), None);
    }
}
