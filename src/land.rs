//! `jj land <ws>`: merge a workspace back into trunk in one step, then clean it up.
//!
//! 1. Snapshot the workspace (its unsnapshotted edits are part of what lands).
//! 2. Under the land lock (`.jj/repo/aivs-land.lock`: lands run one at a time), load the repo at
//!    the newest operation and rebase `trunk..@` (without an empty `@`) onto the trunk bookmark.
//! 3. If any rebased commit has conflicts: drop the transaction (nothing is written to the
//!    operation log) and report the conflicted paths.
//! 4. Otherwise, in the same transaction: move the trunk bookmark to the new head and remove the
//!    workspace from the view (or, with `--keep`, give it a new empty `@` on the new trunk).
//! 5. Before committing, the operation head is re-checked: if another command changed the repo
//!    meanwhile and the trunk bookmark moved, everything is recomputed (up to 5 times). After
//!    committing, the bookmark is verified at the merged head.
//! 6. Forget the workspace's directory: aivs workspaces are released (files, git worktree), plain
//!    git worktrees are unlinked. `--push` runs `jj git push --bookmark <trunk>`.

use crate::agent::{self, coded, ExitCategory};
use crate::jjext::{self, Loc};
use crate::{gitwt, overlap};
use futures::{StreamExt as _, TryStreamExt as _};
use jj_cli::cli_util::{CommandHelper, WorkspaceCommandHelper};
use jj_cli::command_error::{user_error, CommandError};
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{RefName, WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::Repo as _;
use jj_lib::revset::RevsetExpression;
use jj_lib::rewrite::{move_commits, MoveCommitsLocation, MoveCommitsTarget, RebaseOptions, RebasedCommit};
use serde_json::{json, Value};
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(clap::Args, Clone, Debug)]
pub struct LandArgs {
    /// Workspace to land (default: the current one)
    #[arg(value_name = "WORKSPACE")]
    ws: Option<String>,
    /// Trunk bookmark to land on (default: `aivs.trunk`, else `main`)
    #[arg(long, value_name = "BOOKMARK")]
    onto: Option<String>,
    /// Keep the workspace (its `@` becomes a new empty commit on the new trunk)
    #[arg(long)]
    keep: bool,
    /// Push the trunk bookmark afterwards (`jj git push --bookmark <trunk>`)
    #[arg(long)]
    push: bool,
    /// Remote for --push
    #[arg(long, value_name = "REMOTE", requires = "push")]
    remote: Option<String>,
    /// Land even if the commits include another workspace's working-copy commit (`@` of the main
    /// checkout, say): by default that is refused, since it would put that workspace's
    /// uncommitted changes on trunk
    #[arg(long)]
    allow_working_copies: bool,
    /// Seconds to wait for another land to finish (default 300)
    #[arg(long, value_name = "SECONDS", default_value_t = 300)]
    lock_timeout: u64,
}

struct LandLock(std::fs::File);

fn lock(repo_path: &Path, timeout: Duration) -> Result<(LandLock, Duration), CommandError> {
    let t = Instant::now();
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(repo_path.join("aivs-land.lock"))?;
    loop {
        // SAFETY: flock on an fd we own.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok((LandLock(f), t.elapsed()));
        }
        if t.elapsed() > timeout {
            return Err(coded("land_lock_timeout", ExitCategory::Concurrency, format!("Another land held the land lock for more than {}s", timeout.as_secs()))
                .hint("Retry, or raise --lock-timeout.")
                .into_cmd());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Drop for LandLock {
    fn drop(&mut self) {
        // SAFETY: unlock our fd.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

async fn is_empty(repo: &dyn jj_lib::repo::Repo, c: &Commit) -> Result<bool, CommandError> {
    let parents = c.parents().await?;
    let pt = jj_lib::rewrite::merge_commit_trees(repo, &parents).await?;
    Ok(pt.tree_ids() == c.tree().tree_ids())
}

fn short(id: &CommitId) -> String {
    id.hex()[..12].to_string()
}

struct Plan {
    trunk_name: String,
    trunk_old: CommitId,
    /// Commits to land, parents first.
    commits: Vec<Commit>,
    head: Option<CommitId>,
}

async fn plan(ui: &Ui, wch: &WorkspaceCommandHelper, ws: &WorkspaceName, onto: Option<&str>) -> Result<Plan, CommandError> {
    let repo = wch.repo();
    let (trunk_name, bookmark, trunk_old) = overlap::resolve_trunk(ui, wch, onto).await?;
    let Some(trunk_name) = bookmark.map(|_| trunk_name) else {
        return Err(coded("bookmark_not_found", ExitCategory::NotFound, "No trunk bookmark (`main` doesn't exist)")
            .hint("Name the bookmark to land on with --onto, or set `aivs.trunk`.")
            .suggest(format!("jj land {} --onto <bookmark>", ws.as_str()))
            .into_cmd());
    };
    let wc_id = repo.view().get_wc_commit_id(ws).ok_or_else(|| {
        coded("workspace_not_found", ExitCategory::NotFound, format!("No such workspace: {}", ws.as_str())).suggest("jj workspace list").into_cmd()
    })?;
    let wc = repo.store().get_commit_async(wc_id).await?;
    let head = if is_empty(repo.as_ref(), &wc).await? {
        match wc.parent_ids() {
            [p] => p.clone(),
            _ => {
                return Err(coded("land_merge_head", ExitCategory::User, "The workspace's @ is an empty merge commit; land needs a single head")
                    .hint("Squash or abandon the merge first.")
                    .into_cmd())
            }
        }
    } else {
        wc_id.clone()
    };
    if repo.index().is_ancestor(&head, &trunk_old).await.map_err(jj_cli::command_error::internal_error)? {
        return Ok(Plan { trunk_name, trunk_old, commits: vec![], head: None });
    }
    let expr = RevsetExpression::commit(trunk_old.clone()).range(&RevsetExpression::commit(head.clone()));
    let mut commits: Vec<Commit> = wch.attach_revset_evaluator(expr).evaluate_to_commits().await?.try_collect().await?;
    commits.reverse(); // parents first
    Ok(Plan { trunk_name, trunk_old, commits, head: Some(head) })
}

/// Refuse to land commits that are another workspace's `@` (its uncommitted, still changing
/// state), or the working-copy commit a base was imported from with uncommitted changes (base.rs
/// `fork_path`): landing them would put that workspace's working-copy changes on trunk.
fn check_foreign_working_copies(wch: &WorkspaceCommandHelper, ws: &WorkspaceName, p: &Plan, loc: Option<&Loc>) -> Result<(), CommandError> {
    let repo = wch.repo();
    let wcs = repo.view().wc_commit_ids();
    let mut dirty_bases: Vec<(String, CommitId)> = vec![];
    if let Some(l) = loc {
        for b in crate::base::list_bases(&l.home).unwrap_or_default() {
            if crate::base::read_fork(&l.home, &b).is_some() {
                if let Some(id) = crate::base::read_header(&l.home, &b).ok().and_then(|h| h.jj_rev).and_then(|r| CommitId::try_from_hex(&r)) {
                    dirty_bases.push((b, id));
                }
            }
        }
    }
    let mut foreign: Vec<(String, &Commit)> = vec![];
    for c in &p.commits {
        for (n, id) in wcs {
            if n.as_str() != ws.as_str() && id == c.id() {
                foreign.push((format!("the working-copy commit of workspace {}", n.as_str()), c));
            }
        }
        for (b, id) in &dirty_bases {
            if id == c.id() && !foreign.iter().any(|(_, f)| f.id() == c.id()) {
                foreign.push((format!("the working-copy commit base {b} was imported from (uncommitted changes of the checkout)"), c));
            }
        }
    }
    if foreign.is_empty() {
        return Ok(());
    }
    let is_foreign = |id: &CommitId| foreign.iter().any(|(_, f)| f.id() == id);
    let own_roots: Vec<String> = p
        .commits
        .iter()
        .filter(|c| !is_foreign(c.id()) && c.parent_ids().iter().any(|pid| is_foreign(pid)))
        .map(|c| c.change_id().reverse_hex()[..12].to_string())
        .collect();
    let suggested = match own_roots.first() {
        Some(r) => format!("jj rebase -s {r} -d {} && jj land {}", p.trunk_name, ws.as_str()),
        None => format!("jj land {} --allow-working-copies", ws.as_str()),
    };
    Err(coded(
        "land_includes_working_copy",
        ExitCategory::User,
        format!(
            "Landing {} would move {} onto {}: {} ({}); nothing was changed",
            ws.as_str(),
            if foreign.len() == 1 { "a working-copy commit of another workspace".to_string() } else { format!("{} working-copy commits of other workspaces", foreign.len()) },
            p.trunk_name,
            foreign[0].0,
            short(foreign[0].1.id())
        ),
    )
    .hint(format!(
        "Those changes are not committed work of {}. Rebase the workspace's own commits onto {} first, or pass --allow-working-copies to land them anyway.",
        ws.as_str(),
        p.trunk_name
    ))
    .suggest(suggested)
    .details(json!({
        "workspace": ws.as_str(),
        "trunk": p.trunk_name,
        "working_copies": foreign.iter().map(|(why, c)| json!({"commit_id": c.id().hex(), "change_id": c.change_id().reverse_hex(), "what": why})).collect::<Vec<_>>(),
    }))
    .into_cmd())
}

pub async fn cmd_land(ui: &mut Ui, helper: &CommandHelper, a: LandArgs) -> Result<(), CommandError> {
    let t0 = Instant::now();
    if helper.global_args().ignore_working_copy || helper.global_args().no_integrate_operation {
        return Err(user_error("jj land must be able to update the working copy"));
    }
    let mut wch = helper.workspace_helper(ui).await?;
    let ws: WorkspaceNameBuf = match &a.ws {
        Some(w) => w.as_str().into(),
        None => wch.workspace_name().to_owned(),
    };
    if wch.repo().view().get_wc_commit_id(&ws).is_none() {
        return Err(coded("workspace_not_found", ExitCategory::NotFound, format!("No such workspace: {}", ws.as_str())).suggest("jj workspace list").into_cmd());
    }
    let is_current = AsRef::<WorkspaceName>::as_ref(&ws) == wch.workspace_name();
    let loc: Option<Loc> = if jjext::enabled(helper) { jjext::loc(helper, &Default::default()).ok() } else { None };
    let ws_path: Option<PathBuf> = wch.repo().loader().workspace_store().get_workspace_path(&ws).ok().flatten();
    let aivs_name: Option<String> = loc.as_ref().and_then(|l| jjext::aivs_name_of(wch.repo(), l, &ws));
    if let (Some(l), Some(_)) = (&loc, &aivs_name) {
        l.ensure_ready().map_err(|e| user_error(format!("{e:#}")))?;
    }
    // 1. Snapshot the workspace being landed (the current one was snapshotted above).
    if !is_current {
        if let Some(p) = ws_path.as_ref().filter(|p| p.join(".jj/working_copy").is_dir()) {
            snapshot_other(ui, helper, p).await?;
        }
    }
    drop(wch);
    // 2.-5.
    let repo_path = helper.workspace_helper_no_snapshot(ui).await?.repo_path().to_path_buf();
    let (_lock, waited) = lock(&repo_path, Duration::from_secs(a.lock_timeout))?;
    let mut attempt = 0;
    let (plan_done, new_head, op_id) = loop {
        attempt += 1;
        wch = helper.workspace_helper_no_snapshot(ui).await?;
        let p = plan(ui, &wch, &ws, a.onto.as_deref()).await?;
        if !a.allow_working_copies {
            check_foreign_working_copies(&wch, &ws, &p, loc.as_ref())?;
        }
        let base_op = wch.repo().op_id().clone();
        let base_repo = wch.repo().clone();
        let mut tx = wch.start_transaction();
        let mut new_head: Option<Commit> = None;
        if let Some(head) = &p.head {
            let set: std::collections::HashSet<&CommitId> = p.commits.iter().map(|c| c.id()).collect();
            let roots: Vec<CommitId> = p.commits.iter().filter(|c| !c.parent_ids().iter().any(|pid| set.contains(pid))).map(|c| c.id().clone()).collect();
            let stats = move_commits(
                tx.repo_mut(),
                &MoveCommitsLocation { new_parent_ids: vec![p.trunk_old.clone()], new_child_ids: vec![], target: MoveCommitsTarget::Roots(roots) },
                &RebaseOptions::default(),
            )
            .await?;
            let map = |id: &CommitId| match stats.rebased_commits.get(id) {
                Some(RebasedCommit::Rewritten(c)) => Some(c.clone()),
                Some(RebasedCommit::Abandoned { .. }) => None,
                None => Some(p.commits.iter().find(|c| c.id() == id).cloned().unwrap()),
            };
            // 3. Conflicts?
            let mut conflicts = vec![];
            for c in &p.commits {
                let Some(nc) = map(c.id()) else { continue };
                if nc.has_conflict() {
                    let mut paths = vec![];
                    let mut s = nc.tree().conflicts();
                    while let Some((path, _)) = s.next().await {
                        paths.push(path.as_internal_file_string().to_string());
                    }
                    conflicts.push(json!({"change_id": c.change_id().reverse_hex(), "commit_id": c.id().hex(), "description": c.description().lines().next().unwrap_or(""), "paths": paths}));
                }
            }
            if !conflicts.is_empty() {
                drop(tx);
                let all: std::collections::BTreeSet<String> =
                    conflicts.iter().flat_map(|c| c["paths"].as_array().cloned().unwrap_or_default()).filter_map(|p| p.as_str().map(String::from)).collect();
                return Err(coded(
                    "land_conflict",
                    ExitCategory::Conflict,
                    format!(
                        "Landing {} onto {} would conflict in {} file(s): {}; nothing was changed",
                        ws.as_str(),
                        p.trunk_name,
                        all.len(),
                        all.iter().cloned().collect::<Vec<_>>().join(", ")
                    ),
                )
                .hint(format!(
                    "Rebase the workspace onto {t} and resolve the conflicts there, then land again.",
                    t = p.trunk_name
                ))
                .suggest(format!("jj rebase -b {}@ -d {} && jj resolve --list", ws.as_str(), p.trunk_name))
                .details(json!({"workspace": ws.as_str(), "trunk": p.trunk_name, "trunk_commit": p.trunk_old.hex(), "conflicts": conflicts, "paths": all}))
                .into_cmd());
            }
            let nh = map(head).ok_or_else(|| user_error("the head to land was abandoned by the rebase"))?;
            // 4.
            tx.repo_mut().set_local_bookmark_target(RefName::new(&p.trunk_name), RefTarget::normal(nh.id().clone()));
            new_head = Some(nh);
        }
        if a.keep {
            if let Some(nh) = &new_head {
                // @ itself landed: give the workspace a new empty commit on the new trunk.
                let wc_id = tx.repo().view().get_wc_commit_id(&ws).cloned();
                if wc_id.as_ref() == Some(nh.id()) {
                    tx.repo_mut().check_out(ws.clone(), nh).await?;
                }
            }
        } else {
            tx.repo_mut().remove_workspace(&ws).await?;
        }
        tx.repo_mut().rebase_descendants().await?;
        if !tx.repo().has_changes() {
            drop(tx);
            break (p, None, base_op.clone());
        }
        // 5. Re-check: did anything else commit since we loaded?
        let heads = base_repo.loader().op_heads_store().get_op_heads().await.map_err(jj_cli::command_error::internal_error)?;
        if heads != [base_op.clone()] && attempt < 5 {
            let fresh = base_repo.reload_at_head(None).await?;
            if fresh.view().get_local_bookmark(RefName::new(&p.trunk_name)) != &RefTarget::normal(p.trunk_old.clone()) {
                drop(tx);
                writeln!(ui.status(), "Trunk moved while landing; retrying (attempt {})", attempt + 1)?;
                continue;
            }
        }
        let desc = format!(
            "land workspace {} onto {}{}",
            ws.as_str(),
            p.trunk_name,
            new_head.as_ref().map(|h| format!(" ({})", short(h.id()))).unwrap_or_default()
        );
        tx.finish(ui, desc).await?;
        let op = wch.repo().op_id().clone();
        break (p, new_head, op);
    };
    // Verify at the merged head.
    let mut race: Option<Value> = None;
    if let Some(nh) = &new_head {
        let check = helper.workspace_helper_no_snapshot(ui).await?;
        let t = check.repo().view().get_local_bookmark(RefName::new(&plan_done.trunk_name)).clone();
        if t != RefTarget::normal(nh.id().clone()) {
            let ours_in = match t.as_normal() {
                Some(id) => check.repo().index().is_ancestor(nh.id(), id).await.unwrap_or(false),
                None => false,
            };
            if !ours_in {
                race = Some(json!({"bookmark": plan_done.trunk_name, "now": t.present_adds().map(|i| i.hex()).collect::<Vec<_>>()}));
            }
        }
    }
    drop(_lock);
    // 6. Clean up the workspace's directory.
    let mut released = false;
    if !a.keep {
        let check = helper.workspace_helper_no_snapshot(ui).await?;
        let store = check.repo().loader().workspace_store().clone();
        let removed = check.repo().view().get_wc_commit_id(&ws).is_none();
        if removed {
            match (&loc, &aivs_name) {
                (Some(l), Some(an)) => {
                    let g = gitwt::admin_of(&l.mnt.join(an));
                    store.forget(&[AsRef::<WorkspaceName>::as_ref(&ws)])?;
                    jjext::release(ui, l, an, g)?;
                    released = true;
                }
                _ => {
                    store.forget(&[AsRef::<WorkspaceName>::as_ref(&ws)])?;
                    if let Some(p) = &ws_path {
                        let opts = jj_lib::git::GitSubprocessOptions::from_settings(check.settings())?;
                        let _ = jj_cli::git_util::unlink_git_worktree(ui, check.repo().store(), opts, p);
                    }
                }
            }
        }
    } else if !is_current {
        // Bring the kept workspace's files up to date (its @ moved).
        if let Some(p) = ws_path.as_ref().filter(|p| p.join(".jj/working_copy").is_dir()) {
            let _ = run_self(&[OsArg::from("-R"), p.as_os_str().into(), "--quiet".into(), "status".into()], &[("AIVS_AGENT", "1")]);
        }
    }
    // --push
    let mut pushed: Value = Value::Null;
    if a.push && new_head.is_some() {
        let check = helper.workspace_helper_no_snapshot(ui).await?;
        let root = check.workspace_root().to_path_buf();
        let root = if root.exists() { root } else { other_workspace_root(&check).unwrap_or(root) };
        let mut args: Vec<OsArg> = vec!["-R".into(), root.as_os_str().into(), "--ignore-working-copy".into(), "git".into(), "push".into(), "--bookmark".into(), plan_done.trunk_name.as_str().into()];
        if let Some(r) = &a.remote {
            args.push("--remote".into());
            args.push(r.as_str().into());
        }
        let out = run_self(&args, &[("AIVS_AGENT", "0")])?;
        let ok = out.status.success();
        pushed = json!({"ok": ok, "output": String::from_utf8_lossy(&out.stderr).trim()});
        if !ok {
            return Err(coded("push_failed", ExitCategory::Git, format!("Landed, but `jj git push --bookmark {}` failed", plan_done.trunk_name))
                .hint(String::from_utf8_lossy(&out.stderr).trim().to_string())
                .suggest(format!("jj git push --bookmark {}", plan_done.trunk_name))
                .details(json!({"landed": true, "operation": op_id.hex(), "new_trunk": new_head.as_ref().map(|h| h.id().hex())}))
                .into_cmd());
        }
    }
    let landed: Vec<Value> = plan_done
        .commits
        .iter()
        .map(|c| json!({"change_id": c.change_id().reverse_hex(), "old_commit_id": c.id().hex(), "description": c.description().lines().next().unwrap_or("")}))
        .collect();
    if let Some(r) = race {
        return Err(coded("land_race", ExitCategory::Concurrency, format!("Landed, but another command moved {} at the same time; the bookmark is now conflicted", plan_done.trunk_name))
            .hint(format!("Pick the right target: `jj bookmark set {} -r <revision>`.", plan_done.trunk_name))
            .suggest(format!("jj bookmark list {}", plan_done.trunk_name))
            .details(r)
            .into_cmd());
    }
    if agent::json() {
        let doc = json!({
            "landed": new_head.is_some(),
            "workspace": ws.as_str(),
            "trunk": {"name": plan_done.trunk_name, "old": plan_done.trunk_old.hex(), "new": new_head.as_ref().map(|h| h.id().hex())},
            "commits": landed,
            "removed": !a.keep,
            "released": released,
            "pushed": pushed,
            "operation": op_id.hex(),
            "attempts": attempt,
            "lock_wait_ms": waited.as_millis() as u64,
            "ms": t0.elapsed().as_millis() as u64,
            "stale_recovered": !agent::stale_recovered().is_null(),
        });
        agent::print_json(ui, &doc)?;
    } else {
        match &new_head {
            Some(h) => writeln!(
                ui.status(),
                "Landed {} commit(s) from workspace {} onto {}: {} -> {}{}",
                landed.len(),
                ws.as_str(),
                plan_done.trunk_name,
                short(&plan_done.trunk_old),
                short(h.id()),
                if a.keep { "" } else { "; workspace removed" }
            )?,
            None => writeln!(
                ui.status(),
                "Nothing to land from workspace {} (no changes outside {}){}",
                ws.as_str(),
                plan_done.trunk_name,
                if a.keep { "" } else { "; workspace removed" }
            )?,
        }
    }
    Ok(())
}

type OsArg = std::ffi::OsString;

fn run_self(args: &[OsArg], env: &[(&str, &str)]) -> Result<std::process::Output, CommandError> {
    let exe = std::env::current_exe()?;
    let mut c = std::process::Command::new(exe);
    c.args(args).stdin(std::process::Stdio::null());
    agent::restore_child_env(&mut c);
    for (k, v) in env {
        c.env(k, v);
    }
    Ok(c.output()?)
}

fn other_workspace_root(wch: &WorkspaceCommandHelper) -> Option<PathBuf> {
    let store = wch.repo().loader().workspace_store();
    for name in wch.repo().view().wc_commit_ids().keys() {
        if let Ok(Some(p)) = store.get_workspace_path(name) {
            if p.join(".jj").is_dir() {
                return Some(p);
            }
        }
    }
    None
}

/// Snapshot another workspace; a stale one is first brought up to date by `jj status` in it
/// (agent mode: lossless automatic recovery).
async fn snapshot_other(ui: &mut Ui, helper: &CommandHelper, path: &Path) -> Result<(), CommandError> {
    match jjext::snapshot_workspace_at(ui, helper, path, false).await {
        Ok(_) => Ok(()),
        Err(e) if jjext::is_stale_error(&e) => {
            let out = run_self(&["-R".into(), path.as_os_str().into(), "--quiet".into(), "--config".into(), "aivs.auto-update-stale=true".into(), "status".into()], &[("AIVS_AGENT", "1")])?;
            if !out.status.success() {
                return Err(e);
            }
            jjext::snapshot_workspace_at(ui, helper, path, false).await.map(|_| ())
        }
        Err(e) => Err(e),
    }
}
