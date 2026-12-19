//! `jj aivs overlap`: files that two or more workspaces are changing at the same time.
//!
//! A workspace "changes" a path if
//! * **committed**: the path differs between the workspace's `@` and its fork point from trunk
//!   (the best common ancestors of `@` and the trunk bookmark), i.e. everything in `trunk..@`
//!   including snapshotted working-copy changes; or
//! * **live**: the aivs daemon recorded a write to the path after the workspace's last snapshot or
//!   checkout (`aivs-overlap-token`), minus ignored files: edits no jj command has seen yet.
//!
//! Cost with N workspaces: the committed sets are cached per (`@`, fork point) pair in
//! `.jj/repo/aivs_overlap_cache.json` (a tree diff only for workspaces whose `@` or fork point
//! changed, and that diff only visits the differing subtrees); the live sets come from the daemon
//! in one request for all workspaces. No working copy is scanned.

use crate::agent::{self, coded, ExitCategory};
use crate::jjext::{self, Loc};
use crate::{ctl, wc};
use futures::StreamExt as _;
use jj_cli::cli_util::{CommandHelper, RevisionArg, WorkspaceCommandHelper};
use jj_cli::command_error::CommandError;
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::RefName;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[derive(clap::Args, Clone, Debug)]
pub struct OverlapArgs {
    /// Only files this workspace changes (with the other workspaces changing them)
    #[arg(long, value_name = "WORKSPACE")]
    ws: Option<String>,
    /// Trunk bookmark (default: `aivs.trunk`, else `main`, else the `trunk()` revset)
    #[arg(long, value_name = "BOOKMARK")]
    onto: Option<String>,
    /// Exit with status 1 if there is any overlap
    #[arg(long)]
    exit_code: bool,
}

/// Trunk: a bookmark (`name`, else `aivs.trunk`, else `main`), else `trunk()` when no name was
/// given and `main` doesn't exist. Returns (display name, bookmark name if any, commit).
pub async fn resolve_trunk(
    ui: &Ui,
    wch: &WorkspaceCommandHelper,
    name: Option<&str>,
) -> Result<(String, Option<String>, CommitId), CommandError> {
    let configured = wch.settings().get_string("aivs.trunk").ok();
    let explicit = name.is_some() || configured.is_some();
    let b = name.map(str::to_string).or(configured).unwrap_or_else(|| "main".into());
    let t = wch.repo().view().get_local_bookmark(RefName::new(&b));
    if !t.is_resolved() {
        return Err(coded("trunk_conflicted", ExitCategory::Concurrency, format!("Bookmark {b} is conflicted"))
            .hint(format!("Resolve it first: `jj bookmark set {b} -r <revision>`."))
            .suggest(format!("jj bookmark set {b} -r <revision>"))
            .into_cmd());
    }
    if let Some(id) = t.as_normal() {
        return Ok((b.clone(), Some(b), id.clone()));
    }
    if explicit {
        return Err(coded("bookmark_not_found", ExitCategory::NotFound, format!("No bookmark named {b}"))
            .hint("Create the trunk bookmark, or name another one with --onto.")
            .suggest(format!("jj bookmark create {b} -r <revision>"))
            .into_cmd());
    }
    let c = wch.resolve_single_rev(ui, &RevisionArg::from("trunk()".to_string())).await?;
    Ok(("trunk()".into(), None, c.id().clone()))
}

/// What one workspace changes.
#[derive(Default, Debug)]
pub struct WsChanges {
    pub name: String,
    pub committed: BTreeSet<String>,
    pub live: BTreeSet<String>,
    /// "exact", "since-daemon-start" (token from another daemon run), "none" (no daemon/plain)
    pub live_source: &'static str,
    /// Paths trunk changed since this workspace's fork point (already landed work it may
    /// conflict with).
    pub trunk_changed: BTreeSet<String>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Cache {
    version: u32,
    /// "<@ commit>:<fork point(s)>" -> changed paths
    entries: HashMap<String, Vec<String>>,
}

pub struct Collected {
    pub trunk: (String, Option<String>, CommitId),
    /// The reflink backend: no daemon keeps a live dirty set.
    pub reflink: bool,
    pub workspaces: Vec<WsChanges>,
    pub daemon: bool,
    pub cache_hits: usize,
    pub diffs: usize,
    pub ms: u128,
}

/// Ignore rules per workspace directory (the workspace's own `.gitignore` files).
struct Ignores {
    base: Arc<GitIgnoreFile>,
    dirs: HashMap<(PathBuf, RepoPathBuf), Arc<GitIgnoreFile>>,
}

impl Ignores {
    fn chain_for(&mut self, root: &Path, dir: &RepoPath) -> Arc<GitIgnoreFile> {
        let key = (root.to_path_buf(), dir.to_owned());
        if let Some(g) = self.dirs.get(&key) {
            return g.clone();
        }
        let parent = match dir.parent() {
            Some(p) => self.chain_for(root, p),
            None => self.base.clone(),
        };
        let file = dir.to_fs_path_unchecked(root).join(".gitignore");
        let g = parent.chain_with_file(dir, file).unwrap_or(parent);
        self.dirs.insert(key, g.clone());
        g
    }

    fn ignored(&mut self, root: &Path, path: &str) -> bool {
        let Ok(rp) = RepoPathBuf::from_internal_string(path) else { return false };
        let comps: Vec<_> = rp.components().collect();
        let mut cur = RepoPathBuf::root();
        for (i, c) in comps.iter().enumerate() {
            let g = self.chain_for(root, &cur);
            let next = cur.join(c);
            if i + 1 == comps.len() {
                return g.matches_file(&next);
            }
            if g.matches_dir(&next) {
                return true;
            }
            cur = next;
        }
        false
    }
}

fn read_token(state: &Path) -> Option<(u64, u64)> {
    let t = std::fs::read_to_string(state.join(wc::OVERLAP_TOKEN))
        .or_else(|_| std::fs::read_to_string(state.join("aivs-dirty-token")))
        .ok()?;
    wc::parse_token(&t)
}

/// Collect every workspace's changed paths.
pub async fn collect(ui: &Ui, helper: &CommandHelper, wch: &WorkspaceCommandHelper, onto: Option<&str>) -> Result<Collected, CommandError> {
    let t0 = Instant::now();
    let trunk = resolve_trunk(ui, wch, onto).await?;
    let repo = wch.repo();
    let store = repo.store();
    let index = repo.index();
    let loc: Option<Loc> = if jjext::enabled(helper) { jjext::loc(helper, &Default::default()).ok() } else { None };
    // Committed paths (cached).
    let cache_path = wch.repo_path().join("aivs_overlap_cache.json");
    let mut cache: Cache = std::fs::read(&cache_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if cache.version != 2 {
        cache = Cache { version: 2, ..Default::default() };
    }
    let mut used: HashMap<String, Vec<String>> = HashMap::new();
    let (mut hits, mut diffs) = (0, 0);
    let mut out: Vec<WsChanges> = vec![];
    let wcs: Vec<(String, CommitId)> = repo.view().wc_commit_ids().iter().map(|(n, id)| (n.as_str().to_string(), id.clone())).collect();
    // Shared starting points that are not trunk: the working-copy commits of plain workspaces
    // (the main checkout's `@`, which workspaces of older aivs versions forked from) and the
    // commits of bases imported with uncommitted changes. What a workspace inherited from one is
    // not its own change: its committed set starts there, so the inherited diff (e.g. a CRLF
    // checkout artifact in the main `@`) isn't reported as an overlap of every workspace.
    let mut shared_starts: Vec<CommitId> = vec![];
    if let Some(l) = &loc {
        for b in crate::base::list_bases(&l.home).unwrap_or_default() {
            if crate::base::read_fork(&l.home, &b).is_some() {
                if let Some(id) = crate::base::read_header(&l.home, &b).ok().and_then(|h| h.jj_rev).and_then(|r| CommitId::try_from_hex(&r)) {
                    shared_starts.push(id);
                }
            }
        }
    }
    for (n, id) in &wcs {
        let plain = match &loc {
            Some(l) => jjext::aivs_name_of(repo, l, jj_lib::ref_name::WorkspaceName::new(n)).is_none(),
            None => true,
        };
        if plain && shared_starts.len() < 32 {
            shared_starts.push(id.clone());
        }
    }
    let anc = |a: &CommitId, b: &CommitId| {
        let (a, b) = (a.clone(), b.clone());
        async move { index.is_ancestor(&a, &b).await.unwrap_or(false) }
    };
    let mut starts_in_trunk: HashMap<CommitId, bool> = HashMap::new();
    for c in &shared_starts {
        let v = anc(c, &trunk.2).await;
        starts_in_trunk.insert(c.clone(), v);
    }
    for (name, wc_id) in &wcs {
        let trunk_forks = index.common_ancestors(std::slice::from_ref(wc_id), std::slice::from_ref(&trunk.2)).await.map_err(|e| jj_cli::command_error::internal_error(e))?;
        let mut heads = vec![trunk.2.clone()];
        for c in &shared_starts {
            if c != wc_id && !starts_in_trunk[c] && anc(c, wc_id).await {
                heads.push(c.clone());
            }
        }
        let forks = if heads.len() == 1 {
            trunk_forks.clone()
        } else {
            index.common_ancestors(std::slice::from_ref(wc_id), &heads).await.map_err(|e| jj_cli::command_error::internal_error(e))?
        };
        // What trunk changed since the workspace forked from it (landed work).
        let tkey = format!("T:{}:{}", trunk_forks.iter().map(|f| f.hex()).collect::<Vec<_>>().join(","), trunk.2.hex());
        let trunk_paths: Vec<String> = if trunk_forks.as_slice() == std::slice::from_ref(&trunk.2) {
            vec![]
        } else if let Some(p) = cache.entries.get(&tkey).or_else(|| used.get(&tkey)) {
            hits += 1;
            p.clone()
        } else {
            diffs += 1;
            let mut fork_commits = vec![];
            for f in &trunk_forks {
                fork_commits.push(store.get_commit_async(f).await?);
            }
            let from = jj_lib::rewrite::merge_commit_trees(repo.as_ref(), &fork_commits).await?;
            let to = store.get_commit_async(&trunk.2).await?.tree();
            let mut v = vec![];
            let mut s = from.diff(&to, &jj_lib::matchers::EverythingMatcher);
            while let Some(e) = s.next().await {
                v.push(e.path.as_internal_file_string().to_string());
            }
            v
        };
        used.insert(tkey, trunk_paths.clone());
        let key = format!("{}:{}", wc_id.hex(), forks.iter().map(|f| f.hex()).collect::<Vec<_>>().join(","));
        let paths = if let Some(p) = cache.entries.get(&key).or_else(|| used.get(&key)) {
            hits += 1;
            p.clone()
        } else if forks.as_slice() == std::slice::from_ref(wc_id) {
            vec![] // @ is already in trunk
        } else {
            diffs += 1;
            let wc_commit = store.get_commit_async(wc_id).await?;
            let mut fork_commits = vec![];
            for f in &forks {
                fork_commits.push(store.get_commit_async(f).await?);
            }
            let from = jj_lib::rewrite::merge_commit_trees(repo.as_ref(), &fork_commits).await?;
            let to = wc_commit.tree();
            let mut v = vec![];
            let mut s = from.diff(&to, &jj_lib::matchers::EverythingMatcher);
            while let Some(e) = s.next().await {
                v.push(e.path.as_internal_file_string().to_string());
            }
            v
        };
        used.insert(key, paths.clone());
        out.push(WsChanges { name: name.clone(), committed: paths.into_iter().collect(), live_source: "none", trunk_changed: trunk_paths.into_iter().collect(), ..Default::default() });
    }
    if used.len() != cache.entries.len() || used.keys().any(|k| !cache.entries.contains_key(k)) {
        let c = Cache { version: 2, entries: used };
        let tmp = cache_path.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, serde_json::to_vec(&c).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &cache_path);
        }
    }
    // Live paths from the daemon (aivs workspaces only).
    let mut daemon = false;
    if let Some(loc) = &loc {
        if let Some((inst, _)) = ctl::ping(&loc.home) {
            daemon = true;
            let mut qs: Vec<(usize, String, (u64, u64), bool, PathBuf)> = vec![];
            for (i, w) in out.iter().enumerate() {
                let Some(a) = jjext::aivs_name_of(repo, loc, jj_lib::ref_name::WorkspaceName::new(&w.name)) else { continue };
                let root = loc.mnt.join(&a);
                let tok = read_token(&root.join(".jj/working_copy"));
                let (tok, exact) = match tok {
                    Some((i2, s)) if i2 == inst => ((i2, s), true),
                    _ => ((inst, 0), false),
                };
                qs.push((i, a, tok, exact, root));
            }
            let req: Vec<(String, (u64, u64))> = qs.iter().map(|q| (q.1.clone(), q.2)).collect();
            if let Ok(ans) = ctl::peek_many(&loc.home, &req) {
                let mut ig = Ignores { base: wch.base_ignores().unwrap_or_else(|_| GitIgnoreFile::empty()), dirs: HashMap::new() };
                for (q, a) in qs.iter().zip(ans) {
                    let Ok(d) = a else { continue };
                    let Some(paths) = d.paths else {
                        out[q.0].live_source = "unknown";
                        continue;
                    };
                    let w = &mut out[q.0];
                    w.live_source = if q.3 { "exact" } else { "since-daemon-start" };
                    for p in paths {
                        if p == ".git" || p.starts_with(".jj/") || p == ".jj" {
                            continue;
                        }
                        // Directory renames/removals are recorded as `<dir>/.gitignore`.
                        let p = match p.strip_suffix("/.gitignore") {
                            Some(dir) if !q.4.join(&p).exists() => format!("{dir}/"),
                            _ => p,
                        };
                        let check = p.trim_end_matches('/');
                        if ig.ignored(&q.4, check) {
                            continue;
                        }
                        w.live.insert(p);
                    }
                }
            }
        }
    }
    let reflink = loc.as_ref().is_some_and(|l| l.backend == crate::ops::Backend::Reflink);
    Ok(Collected { trunk, reflink, workspaces: out, daemon, cache_hits: hits, diffs, ms: t0.elapsed().as_millis() })
}

/// path -> [(workspace, kind)] for paths changed by 2+ workspaces (restricted to `only`'s paths).
/// Trunk counts as one more changer (name `trunk`, kind `trunk`) for the paths it changed since a
/// workspace's fork point that the workspace changes too: work that already landed and that the
/// workspace's land would conflict with or overwrite.
pub fn overlaps(ws: &[WsChanges], only: Option<&str>, trunk: &str) -> BTreeMap<String, Vec<(String, &'static str)>> {
    let mut by_path: BTreeMap<String, Vec<(String, &'static str)>> = BTreeMap::new();
    for w in ws {
        let all: BTreeSet<&String> = w.committed.iter().chain(w.live.iter()).collect();
        for p in all {
            let kind = match (w.committed.contains(p), w.live.contains(p)) {
                (true, true) => "committed+live",
                (true, false) => "committed",
                _ => "live",
            };
            let e = by_path.entry(p.clone()).or_default();
            e.push((w.name.clone(), kind));
            let landed = w.trunk_changed.contains(p) || w.trunk_changed.iter().any(|t| p.ends_with('/') && t.starts_with(p.as_str()));
            if landed && !e.iter().any(|x| x.1 == "trunk") {
                e.push((trunk.to_string(), "trunk"));
            }
        }
    }
    // A directory entry ("dir/") overlaps with every path under it.
    let dirs: Vec<(String, Vec<(String, &'static str)>)> = by_path.iter().filter(|(p, _)| p.ends_with('/')).map(|(p, v)| (p.clone(), v.clone())).collect();
    for (d, v) in dirs {
        for (p, users) in by_path.iter_mut() {
            if p != &d && p.starts_with(&d) {
                for u in &v {
                    if !users.iter().any(|x| x.0 == u.0) {
                        users.push(u.clone());
                    }
                }
            }
        }
    }
    by_path.retain(|_, v| {
        let mut names: Vec<&String> = v.iter().map(|x| &x.0).collect();
        names.sort();
        names.dedup();
        names.len() >= 2
    });
    if let Some(o) = only {
        by_path.retain(|_, v| v.iter().any(|x| x.0 == o));
    }
    by_path
}

fn overlaps_json(ov: &BTreeMap<String, Vec<(String, &'static str)>>) -> Value {
    json!(ov
        .iter()
        .map(|(p, v)| json!({"path": p, "workspaces": v.iter().map(|(n, k)| json!({"name": n, "kind": k})).collect::<Vec<_>>()}))
        .collect::<Vec<_>>())
}

/// What the report can't see, for the human output.
fn note(c: &Collected) -> &'static str {
    if c.daemon {
        ""
    } else if c.reflink {
        // The reflink backend's maintenance daemon keeps no dirty set (that is the FUSE daemon's).
        "; reflink backend: committed and snapshotted changes only (edits no jj command has seen yet are not included)"
    } else {
        "; daemon not running: committed changes only"
    }
}

pub async fn cmd_overlap(ui: &mut Ui, helper: &CommandHelper, a: OverlapArgs) -> Result<(), CommandError> {
    let wch = helper.workspace_helper(ui).await?;
    if let Some(w) = &a.ws {
        if wch.repo().view().get_wc_commit_id(jj_lib::ref_name::WorkspaceName::new(w)).is_none() {
            return Err(coded("workspace_not_found", ExitCategory::NotFound, format!("No such workspace: {w}"))
                .suggest("jj workspace list")
                .into_cmd());
        }
    }
    let c = collect(ui, helper, &wch, a.onto.as_deref()).await?;
    let ov = overlaps(&c.workspaces, a.ws.as_deref(), &c.trunk.0);
    if agent::json() {
        let mine = a.ws.as_ref().and_then(|w| c.workspaces.iter().find(|x| &x.name == w)).map(|w| {
            json!({"committed": w.committed, "live": w.live, "live_source": w.live_source, "trunk_changed": w.committed.iter().chain(w.live.iter()).filter(|p| w.trunk_changed.contains(*p)).collect::<BTreeSet<_>>()})
        });
        let doc = json!({
            "trunk": {"name": c.trunk.0, "bookmark": c.trunk.1, "commit_id": c.trunk.2.hex()},
            "workspace": a.ws,
            "workspace_changes": mine,
            "workspaces_scanned": c.workspaces.len(),
            "daemon": c.daemon,
            "live_supported": !c.reflink,
            "overlaps": overlaps_json(&ov),
            "count": ov.len(),
            "stats": {"cache_hits": c.cache_hits, "tree_diffs": c.diffs, "ms": c.ms},
            "stale_recovered": !agent::stale_recovered().is_null(),
        });
        agent::print_json(ui, &doc)?;
    } else {
        let mut out = ui.stdout();
        if ov.is_empty() {
            writeln!(
                out,
                "No overlapping changes{} ({} workspaces, trunk {} {}{}).",
                a.ws.as_ref().map(|w| format!(" for workspace {w}")).unwrap_or_default(),
                c.workspaces.len(),
                c.trunk.0,
                &c.trunk.2.hex()[..12],
                note(&c)
            )?;
        } else {
            writeln!(
                out,
                "{} file(s) changed in more than one workspace (trunk {} {}{}):",
                ov.len(),
                c.trunk.0,
                &c.trunk.2.hex()[..12],
                note(&c)
            )?;
            let w = ov.keys().map(|p| p.len()).max().unwrap_or(0).min(60);
            for (p, v) in &ov {
                let users = v.iter().map(|(n, k)| format!("{n} ({k})")).collect::<Vec<_>>().join(", ");
                writeln!(out, "  {p:<w$}  {users}")?;
            }
        }
    }
    if a.exit_code && !ov.is_empty() {
        return Err(coded("overlap_found", ExitCategory::User, format!("{} file(s) are changed in more than one workspace", ov.len()))
            .details(overlaps_json(&ov))
            .into_cmd());
    }
    Ok(())
}

/// `aivs.overlap-warning = true` or `AIVS_OVERLAP_WARNING=1`: `jj status` warns about overlaps.
pub fn warning_enabled(helper: &CommandHelper) -> bool {
    if let Ok(v) = std::env::var("AIVS_OVERLAP_WARNING") {
        return matches!(v.as_str(), "1" | "true" | "yes" | "on");
    }
    helper.settings().get_bool("aivs.overlap-warning").unwrap_or(false)
}

/// Overlaps of the current workspace, for `jj status --json`.
pub async fn for_current(ui: &Ui, helper: &CommandHelper, wch: &WorkspaceCommandHelper) -> Option<Value> {
    let c = collect(ui, helper, wch, None).await.ok()?;
    let me = wch.workspace_name().as_str().to_string();
    Some(overlaps_json(&overlaps(&c.workspaces, Some(&me), &c.trunk.0)))
}

/// One line on stderr after `jj status` when this workspace's files overlap with others'.
pub async fn status_warning(ui: &mut Ui, helper: &CommandHelper) {
    let Ok(wch) = helper.workspace_helper_no_snapshot(ui).await else { return };
    let Ok(c) = collect(ui, helper, &wch, None).await else { return };
    let me = wch.workspace_name().as_str().to_string();
    let ov = overlaps(&c.workspaces, Some(&me), &c.trunk.0);
    if ov.is_empty() {
        return;
    }
    let mut others: BTreeSet<&str> = BTreeSet::new();
    for v in ov.values() {
        for (n, _) in v {
            if n != &me {
                others.insert(n);
            }
        }
    }
    let files: Vec<&str> = ov.keys().map(String::as_str).take(3).collect();
    let _ = writeln!(
        ui.warning_default(),
        "{} file(s) you changed are also being changed in {}: {}{} (`jj aivs overlap --ws {me}`)",
        ov.len(),
        others.iter().copied().collect::<Vec<_>>().join(", "),
        files.join(", "),
        if ov.len() > 3 { ", ..." } else { "" }
    );
}

