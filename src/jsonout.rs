//! `--json`: one JSON document on stdout for the commands agents use (schemas in docs/agent.md).
//!
//! Commit and operation objects are rendered with jj's own `json()` template function, plus a few
//! fields computed here (bookmarks, working copies, empty/conflict). Diffs, status and lists have
//! custom serializers built on the same jj-lib / jj-cli code the human output uses.
//! Any other command run with `--json` is wrapped: its output is captured and returned as
//! `{"ok": true, "command", "stdout", "messages", "operation", "working_copy"}`.

use crate::agent;
use crate::jjext::{self, fallback};
use clap::ArgMatches;
use futures::{StreamExt as _, TryStreamExt as _};
use jj_cli::cli_util::{BoxedAsyncCliDispatch, CommandHelper, RevisionArg, WorkspaceCommandHelper};
use jj_cli::command_error::{user_error, CommandError};
use jj_cli::diff_util::{get_copy_records, DiffStatOptions, DiffStats};
use jj_cli::formatter::PlainTextFormatter;
use jj_cli::templater::TemplateRenderer;
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::conflicts::ConflictMaterializeOptions;
use jj_lib::copies::CopyRecords;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::operation::Operation;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::merge_commit_trees;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Commands that print their own JSON (or exec another program): not wrapped.
pub fn has_own_json(m: &ArgMatches) -> bool {
    match m.subcommand() {
        Some(("land", _)) => true,
        Some(("aivs", a)) => matches!(a.subcommand(), Some(("overlap" | "land" | "run" | "shell" | "dedup", _))),
        Some(("workspace", w)) => matches!(w.subcommand(), Some(("run" | "shell", _))),
        _ => false,
    }
}

/// JSON implementations of upstream commands; None if this command has none.
pub async fn dispatch_json(ui: &mut Ui, helper: &CommandHelper) -> Option<Result<(), CommandError>> {
    let m = helper.matches();
    Some(match m.subcommand() {
        Some(("status", sm)) => status(ui, helper, sm).await,
        Some(("log", sm)) => log(ui, helper, sm).await,
        Some(("diff", sm)) => diff(ui, helper, sm).await,
        Some(("operation", om)) => match om.subcommand() {
            Some(("log", sm)) => op_log(ui, helper, sm).await,
            _ => return None,
        },
        Some(("workspace", wm)) => match wm.subcommand() {
            Some(("list", _)) => workspace_list(ui, helper).await,
            _ => return None,
        },
        Some(("bookmark", bm)) => match bm.subcommand() {
            Some(("list", sm)) => bookmark_list(ui, helper, sm).await,
            _ => return None,
        },
        Some(("resolve", sm)) if sm.get_flag("list") => resolve_list(ui, helper, sm).await,
        _ => return None,
    })
}

fn revs(m: &ArgMatches, id: &str) -> Vec<RevisionArg> {
    m.try_get_many::<RevisionArg>(id).ok().flatten().map(|v| v.cloned().collect()).unwrap_or_default()
}

fn rev(m: &ArgMatches, id: &str) -> Option<RevisionArg> {
    m.try_get_one::<RevisionArg>(id).ok().flatten().cloned()
}

fn strings(m: &ArgMatches, id: &str) -> Vec<String> {
    m.try_get_many::<String>(id).ok().flatten().map(|v| v.cloned().collect()).unwrap_or_default()
}

fn flag(m: &ArgMatches, id: &str) -> bool {
    m.try_get_one::<bool>(id).ok().flatten().copied().unwrap_or(false)
}

/// Adds the fields every top-level document carries.
fn finish_doc(mut v: Value) -> Value {
    let st = agent::stale_recovered();
    v["stale_recovered"] = if st.is_null() { json!(false) } else { json!(true) };
    if !st.is_null() {
        v["stale_recovery"] = st;
    }
    v
}

// ---------------------------------------------------------------- commits

const COMMIT_TEMPLATE: &str = r#""{\"commit\":" ++ json(self) ++ ",\"empty\":" ++ json(empty) ++ ",\"conflict\":" ++ json(conflict) ++ ",\"immutable\":" ++ json(immutable) ++ ",\"divergent\":" ++ json(divergent) ++ "}""#;

/// Renders commits as JSON: jj's `json(self)` plus bookmarks, working copies and flags.
pub struct CommitJson<'a> {
    tmpl: TemplateRenderer<'a, Commit>,
    bookmarks: HashMap<CommitId, Vec<String>>,
    wcs: HashMap<CommitId, Vec<String>>,
    current: Option<CommitId>,
}

impl<'a> CommitJson<'a> {
    pub fn new(ui: &Ui, wch: &'a WorkspaceCommandHelper) -> Result<Self, CommandError> {
        let tmpl = wch.parse_commit_template(ui, COMMIT_TEMPLATE)?;
        let view = wch.repo().view();
        let mut bookmarks: HashMap<CommitId, Vec<String>> = HashMap::new();
        for (name, t) in view.local_bookmarks() {
            for id in t.present_adds() {
                bookmarks.entry(id.clone()).or_default().push(name.as_str().to_string());
            }
        }
        let mut wcs: HashMap<CommitId, Vec<String>> = HashMap::new();
        for (name, id) in view.wc_commit_ids() {
            wcs.entry(id.clone()).or_default().push(name.as_str().to_string());
        }
        Ok(CommitJson { tmpl, bookmarks, wcs, current: wch.get_wc_commit_id().cloned() })
    }

    pub fn render(&self, c: &Commit) -> Result<Value, CommandError> {
        let mut buf = vec![];
        self.tmpl.format(c, &mut PlainTextFormatter::new(&mut buf))?;
        let v: Value = serde_json::from_slice(&buf).map_err(|e| user_error(format!("bad commit JSON from template: {e}")))?;
        let mut out = Map::new();
        if let Value::Object(o) = &v["commit"] {
            out.extend(o.clone());
        }
        for k in ["empty", "conflict", "immutable", "divergent"] {
            out.insert(k.into(), v[k].clone());
        }
        out.insert("bookmarks".into(), json!(self.bookmarks.get(c.id()).cloned().unwrap_or_default()));
        out.insert("working_copies".into(), json!(self.wcs.get(c.id()).cloned().unwrap_or_default()));
        out.insert("current_working_copy".into(), json!(self.current.as_ref() == Some(c.id())));
        Ok(Value::Object(out))
    }
}

// ---------------------------------------------------------------- diff helpers

/// Files changed between two trees, with line stats (as `jj diff --stat`) and renames.
async fn changed_files(
    wch: &WorkspaceCommandHelper,
    from: &jj_lib::merged_tree::MergedTree,
    to: &jj_lib::merged_tree::MergedTree,
    matcher: &dyn jj_lib::matchers::Matcher,
    copy_records: &CopyRecords,
    with_stats: bool,
) -> Result<(Vec<Value>, Value), CommandError> {
    let repo = wch.repo();
    let mut files = vec![];
    if with_stats {
        let options = DiffStatOptions::default();
        let materialize = ConflictMaterializeOptions {
            marker_style: wch.env().conflict_marker_style(),
            marker_len: None,
            merge: repo.store().merge_options().clone(),
        };
        let stats = DiffStats::calculate(repo.store(), from.diff_with_copies(to, matcher, copy_records), &options, &materialize).await?;
        for e in stats.entries() {
            let mut f = json!({
                "path": e.path.target().as_internal_file_string(),
                "status": e.status.label(),
                "source": Value::Null,
                "added": e.added_removed.map(|x| x.0),
                "removed": e.added_removed.map(|x| x.1),
                "binary": e.added_removed.is_none(),
                "bytes_delta": e.bytes_delta,
            });
            if e.path.copy_operation().is_some() {
                f["source"] = json!(e.path.source().as_internal_file_string());
            }
            files.push(f);
        }
        let total = json!({
            "files": files.len(),
            "added": stats.count_total_added(),
            "removed": stats.count_total_removed(),
        });
        Ok((files, total))
    } else {
        let mut s = from.diff_with_copies(to, matcher, copy_records);
        while let Some(entry) = s.next().await {
            let values = entry.values?;
            let status = jj_cli::diff_util::diff_status(&entry.path, &values);
            let mut f = json!({"path": entry.path.target().as_internal_file_string(), "status": status.label(), "source": Value::Null});
            if entry.path.copy_operation().is_some() {
                f["source"] = json!(entry.path.source().as_internal_file_string());
            }
            files.push(f);
        }
        let total = json!({"files": files.len()});
        Ok((files, total))
    }
}

async fn copy_records_between(
    wch: &WorkspaceCommandHelper,
    from: &[Commit],
    to: &[Commit],
    matcher: &dyn jj_lib::matchers::Matcher,
) -> Result<CopyRecords, CommandError> {
    let mut cr = CopyRecords::default();
    for p in from {
        for t in to {
            let records = get_copy_records(wch.repo().store(), p.id(), t.id(), matcher).await?;
            cr.add_records(records);
        }
    }
    Ok(cr)
}

/// Conflicted paths of a tree, with the number of sides.
async fn conflicts_of(tree: &jj_lib::merged_tree::MergedTree, matcher: &dyn jj_lib::matchers::Matcher) -> Result<Vec<Value>, CommandError> {
    let mut out = vec![];
    let mut s = tree.conflicts_matching(matcher);
    while let Some((path, v)) = s.next().await {
        let v = v?;
        out.push(json!({"path": path.as_internal_file_string(), "sides": v.num_sides()}));
    }
    Ok(out)
}

// ---------------------------------------------------------------- status

async fn status(ui: &mut Ui, helper: &CommandHelper, m: &ArgMatches) -> Result<(), CommandError> {
    let wch = helper.workspace_helper(ui).await?;
    let paths = strings(m, "paths");
    let fileset = wch.parse_file_patterns(ui, &paths)?;
    let matcher = fileset.to_matcher();
    let cj = CommitJson::new(ui, &wch)?;
    let mut doc = json!({"workspace": wch.workspace_name().as_str(), "working_copy": Value::Null, "parents": [], "changes": [], "conflicts": []});
    if let Some(wc) = wch.get_wc_commit().await? {
        let parents = wc.parents().await?;
        let from = merge_commit_trees(wch.repo().as_ref(), &parents).await?;
        let to = wc.tree();
        let cr = copy_records_between(&wch, &parents, std::slice::from_ref(&wc), matcher.as_ref()).await?;
        let (files, _) = changed_files(&wch, &from, &to, matcher.as_ref(), &cr, false).await?;
        doc["working_copy"] = cj.render(&wc)?;
        doc["parents"] = Value::Array(parents.iter().map(|p| cj.render(p)).collect::<Result<_, _>>()?);
        doc["changes"] = json!(files);
        doc["conflicts"] = json!(conflicts_of(&to, matcher.as_ref()).await?);
    }
    if crate::overlap::warning_enabled(helper) {
        doc["overlaps"] = crate::overlap::for_current(ui, helper, &wch).await.unwrap_or(Value::Null);
    }
    agent::print_json(ui, &finish_doc(doc))
}

// ---------------------------------------------------------------- log

async fn log(ui: &mut Ui, helper: &CommandHelper, m: &ArgMatches) -> Result<(), CommandError> {
    use jj_lib::revset::{RevsetExpression, RevsetFilterPredicate};
    let wch = helper.workspace_helper(ui).await?;
    let revisions = revs(m, "revisions");
    let paths = strings(m, "paths");
    let limit = m.try_get_one::<usize>("limit").ok().flatten().copied().unwrap_or(usize::MAX);
    let reversed = flag(m, "reversed");
    let fileset = wch.parse_file_patterns(ui, &paths)?;
    let mut expr = if revisions.is_empty() && paths.is_empty() {
        let s = wch.settings().get_string("revsets.log")?;
        wch.parse_revset(ui, &RevisionArg::from(s))?
    } else if !revisions.is_empty() {
        wch.parse_union_revsets(ui, &revisions)?
    } else {
        wch.attach_revset_evaluator(RevsetExpression::all())
    };
    if !paths.is_empty() {
        expr.intersect_with(&RevsetExpression::filter(RevsetFilterPredicate::File(fileset.clone())));
    }
    let revset = expr.evaluate().await?;
    if flag(m, "count") {
        let n = revset.stream().take(limit).try_fold(0usize, |n, _| async move { Ok(n + 1) }).await?;
        return agent::print_json(ui, &finish_doc(json!({"count": n})));
    }
    let ids: Vec<CommitId> = revset.stream().take(limit).try_collect().await?;
    let cj = CommitJson::new(ui, &wch)?;
    let mut commits = Vec::with_capacity(ids.len());
    for id in &ids {
        let c = wch.repo().store().get_commit_async(id).await?;
        commits.push(cj.render(&c)?);
    }
    if reversed {
        commits.reverse();
    }
    agent::print_json(ui, &finish_doc(json!({"commits": commits})))
}

// ---------------------------------------------------------------- diff

async fn diff(ui: &mut Ui, helper: &CommandHelper, m: &ArgMatches) -> Result<(), CommandError> {
    let wch = helper.workspace_helper(ui).await?;
    let repo = wch.repo().clone();
    let paths = strings(m, "paths");
    let fileset = wch.parse_file_patterns(ui, &paths)?;
    let matcher = fileset.to_matcher();
    let from_arg = rev(m, "from");
    let to_arg = rev(m, "to");
    let (from_tree, to_tree, from_commits, to_commits);
    if from_arg.is_some() || to_arg.is_some() {
        let f = wch.resolve_single_rev(ui, from_arg.as_ref().unwrap_or(&RevisionArg::AT)).await?;
        let t = wch.resolve_single_rev(ui, to_arg.as_ref().unwrap_or(&RevisionArg::AT)).await?;
        from_tree = f.tree();
        to_tree = t.tree();
        from_commits = vec![f];
        to_commits = vec![t];
    } else {
        let r = revs(m, "revisions");
        let r = if r.is_empty() { vec![RevisionArg::AT] } else { r };
        let ev = wch.parse_union_revsets(ui, &r)?;
        let target = ev.expression();
        jj_cli::diff_util::check_diff_revset_has_no_gaps(&wch, target).await?;
        let heads: Vec<Commit> = wch.attach_revset_evaluator(target.heads()).evaluate_to_commits().await?.try_collect().await?;
        let roots: Vec<Commit> = wch.attach_revset_evaluator(target.roots()).evaluate_to_commits().await?.try_collect().await?;
        let mut parents: Vec<Commit> = vec![];
        for c in &roots {
            for p in c.parents().await? {
                if !parents.iter().any(|x| x.id() == p.id()) {
                    parents.push(p);
                }
            }
        }
        from_tree = merge_commit_trees(repo.as_ref(), &parents).await?;
        to_tree = merge_commit_trees(repo.as_ref(), &heads).await?;
        from_commits = parents;
        to_commits = heads;
    }
    let cr = copy_records_between(&wch, &from_commits, &to_commits, matcher.as_ref()).await?;
    let names_only = flag(m, "summary") || flag(m, "name_only") || flag(m, "types");
    let (files, total) = changed_files(&wch, &from_tree, &to_tree, matcher.as_ref(), &cr, !names_only).await?;
    let cj = CommitJson::new(ui, &wch)?;
    let doc = json!({
        "from": from_commits.iter().map(|c| c.id().hex()).collect::<Vec<_>>(),
        "to": to_commits.iter().map(|c| cj.render(c)).collect::<Result<Vec<_>, _>>()?,
        "files": files,
        "total": total,
    });
    agent::print_json(ui, &finish_doc(doc))
}

// ---------------------------------------------------------------- op log

async fn op_log(ui: &mut Ui, helper: &CommandHelper, m: &ArgMatches) -> Result<(), CommandError> {
    let wch = helper.workspace_helper_no_snapshot(ui).await?;
    let limit = m.try_get_one::<usize>("limit").ok().flatten().copied().unwrap_or(usize::MAX);
    let tmpl = wch.parse_operation_template(ui, "json(self)")?;
    let head = wch.repo().operation().clone();
    let current_wc_op = wch.working_copy().operation_id().clone();
    let ops: Vec<Operation> = jj_lib::op_walk::walk_ancestors(&[head]).take(limit).try_collect().await?;
    let mut out = vec![];
    for op in &ops {
        let mut buf = vec![];
        tmpl.format(op, &mut PlainTextFormatter::new(&mut buf))?;
        let mut v: Value = serde_json::from_slice(&buf).map_err(|e| user_error(format!("bad operation JSON from template: {e}")))?;
        v["working_copy_operation"] = json!(op.id() == &current_wc_op);
        out.push(v);
    }
    if flag(m, "reversed") {
        out.reverse();
    }
    agent::print_json(ui, &finish_doc(json!({"operations": out})))
}

// ---------------------------------------------------------------- workspace list

async fn workspace_list(ui: &mut Ui, helper: &CommandHelper) -> Result<(), CommandError> {
    let wch = helper.workspace_helper(ui).await?;
    let loc = jjext::loc(helper, &Default::default()).ok();
    let cj = CommitJson::new(ui, &wch)?;
    let repo = wch.repo();
    let store = repo.loader().workspace_store();
    let mut out = vec![];
    for (name, id) in repo.view().wc_commit_ids() {
        let c = repo.store().get_commit_async(id).await?;
        let path = store.get_workspace_path(name).ok().flatten();
        let aivs = loc.as_ref().and_then(|l| jjext::aivs_name_of(repo, l, name)).map(|a| {
            let l = loc.as_ref().unwrap();
            let meta = crate::wc::read_meta(&l.mnt.join(&a).join(".jj/working_copy"));
            json!({"name": a, "base": meta.map(|m| m.base), "path": l.mnt.join(&a)})
        });
        let git = path.as_ref().and_then(|p| crate::gitwt::admin_of(p)).map(|a| a.file_name().unwrap_or_default().to_string_lossy().to_string());
        out.push(json!({
            "name": name.as_str(),
            "current": AsRef::<jj_lib::ref_name::WorkspaceName>::as_ref(name) == wch.workspace_name(),
            "path": path,
            "target": cj.render(&c)?,
            "aivs": aivs,
            "git_worktree": git,
        }));
    }
    // Reflink (macOS): replaced files waiting in the dedup quarantine, and conflicts.
    #[cfg(target_os = "macos")]
    let q = loc.as_ref().and_then(|l| crate::quarantine::read_summary(&l.home)).map(|s| json!(s)).unwrap_or(Value::Null);
    #[cfg(not(target_os = "macos"))]
    let q = Value::Null;
    agent::print_json(ui, &finish_doc(json!({"workspaces": out, "dedup_quarantine": q})))
}

// ---------------------------------------------------------------- bookmark list

fn target_json(t: &RefTarget) -> Value {
    json!({
        "commit_id": t.as_normal().map(|id| id.hex()),
        "conflict": !t.is_resolved(),
        "added": t.present_adds().map(|id| id.hex()).collect::<Vec<_>>(),
        "removed": t.present_removes().map(|id| id.hex()).collect::<Vec<_>>(),
    })
}

fn glob_match(pat: &str, s: &str) -> bool {
    let pat = pat.strip_prefix("glob:").unwrap_or(pat);
    let pat = pat.strip_prefix("exact:").unwrap_or(pat);
    fn rec(p: &[u8], s: &[u8]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => rec(&p[1..], s) || (!s.is_empty() && rec(p, &s[1..])),
            (Some(b'?'), Some(_)) => rec(&p[1..], &s[1..]),
            (Some(a), Some(b)) if a == b => rec(&p[1..], &s[1..]),
            _ => false,
        }
    }
    rec(pat.as_bytes(), s.as_bytes())
}

async fn bookmark_list(ui: &mut Ui, helper: &CommandHelper, m: &ArgMatches) -> Result<(), CommandError> {
    let wch = helper.workspace_helper(ui).await?;
    let names = strings(m, "names");
    let remotes = strings(m, "remotes");
    let all = flag(m, "all_remotes");
    let tracked_only = flag(m, "tracked");
    let conflicted_only = flag(m, "conflicted");
    let revisions = revs(m, "revisions");
    let rev_filter: Option<std::collections::HashSet<CommitId>> = if revisions.is_empty() {
        None
    } else {
        let ev = wch.parse_union_revsets(ui, &revisions)?;
        Some(ev.evaluate_to_commit_ids().await?.try_collect().await?)
    };
    let mut out = vec![];
    for (name, t) in wch.repo().view().bookmarks() {
        let n = name.as_str();
        if !names.is_empty() && !names.iter().any(|p| glob_match(p, n)) {
            continue;
        }
        if conflicted_only && !!t.local_target.is_resolved() {
            continue;
        }
        if let Some(f) = &rev_filter {
            if !t.local_target.present_adds().any(|id| f.contains(id)) {
                continue;
            }
        }
        let mut rr = vec![];
        for (remote, r) in &t.remote_refs {
            let rn = remote.as_str();
            if rn == "git" {
                continue;
            }
            let shown = all || r.is_tracked() || remotes.iter().any(|p| glob_match(p, rn));
            if !shown || (tracked_only && !r.is_tracked()) || (!remotes.is_empty() && !remotes.iter().any(|p| glob_match(p, rn))) {
                continue;
            }
            let mut v = target_json(&r.target);
            v["remote"] = json!(rn);
            v["tracked"] = json!(r.is_tracked());
            rr.push(v);
        }
        if tracked_only && rr.is_empty() {
            continue;
        }
        if !t.local_target.is_present() && rr.is_empty() {
            continue;
        }
        let mut v = target_json(t.local_target);
        v["name"] = json!(n);
        v["present"] = json!(t.local_target.is_present());
        v["remotes"] = json!(rr);
        out.push(v);
    }
    agent::print_json(ui, &finish_doc(json!({"bookmarks": out})))
}

// ---------------------------------------------------------------- resolve --list

async fn resolve_list(ui: &mut Ui, helper: &CommandHelper, m: &ArgMatches) -> Result<(), CommandError> {
    let wch = helper.workspace_helper(ui).await?;
    let r = rev(m, "revision").unwrap_or(RevisionArg::AT);
    let c = wch.resolve_single_rev(ui, &r).await?;
    let paths = strings(m, "paths");
    let fileset = wch.parse_file_patterns(ui, &paths)?;
    let matcher = fileset.to_matcher();
    let conflicts = conflicts_of(&c.tree(), matcher.as_ref()).await?;
    let cj = CommitJson::new(ui, &wch)?;
    agent::print_json(ui, &finish_doc(json!({"revision": cj.render(&c)?, "conflicts": conflicts})))
}

// ---------------------------------------------------------------- any other command

/// `--json` on a command without a JSON form: run it with stdout/stderr captured.
pub async fn generic(ui: &mut Ui, helper: &CommandHelper, old: Option<BoxedAsyncCliDispatch<'_>>) -> Result<(), CommandError> {
    let cap = agent::capture_fds();
    let r = Box::pin(fallback(ui, helper, old)).await;
    let captured = cap.map(|c| c.finish());
    let (out, err) = match &captured {
        Some(c) => (String::from_utf8_lossy(&c.stdout).to_string(), String::from_utf8_lossy(&c.stderr).to_string()),
        None => (String::new(), String::new()),
    };
    let messages: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
    let sub: Vec<String> = {
        let mut v = vec![];
        let mut mm = helper.matches();
        while let Some((n, sm)) = mm.subcommand() {
            v.push(n.to_string());
            mm = sm;
        }
        v
    };
    if let Err(e) = r {
        // The error is reported by the hook; keep the command's output with it.
        if !messages.is_empty() || !out.is_empty() {
            return Err(e.hinted(format!("command output: {}", json!({"stdout": out, "messages": messages}))));
        }
        return Err(e);
    }
    let mut doc = json!({"ok": true, "command": sub.join(" "), "stdout": out, "messages": messages, "operation": Value::Null, "working_copy": Value::Null});
    if let Ok(wch) = helper.workspace_helper_no_snapshot(ui).await {
        doc["operation"] = json!(wch.repo().op_id().hex());
        if let Ok(Some(c)) = wch.get_wc_commit().await {
            if let Ok(cj) = CommitJson::new(ui, &wch) {
                doc["working_copy"] = cj.render(&c).unwrap_or(Value::Null);
            }
        }
    }
    agent::print_json(ui, &finish_doc(doc))
}
