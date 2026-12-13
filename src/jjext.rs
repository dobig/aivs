//! The jj CLI with aivs workspaces.
//!
//! Everything is upstream `jj-cli` (`CliRunner`), plus:
//! * the `aivs` working-copy type (`wc.rs`), registered with `add_working_copy_factories`;
//! * a dispatch hook that takes over `jj workspace add` (in repos with `aivs.enabled = true`),
//!   `forget`/`remove` (for aivs workspaces) and `list --aivs`, and adds `jj workspace run|shell`;
//!   every other invocation goes to upstream's dispatch unchanged;
//! * the `jj aivs ...` command group (daemon, bases, store maintenance).
//!
//! `CliRunner` has no setter for its clap `Command`, but `add_global_args::<A>()` calls
//! `A::augment_args(app)`; `Augment` implements `clap::Args` by hand to add the extra flags
//! and subcommands to upstream's `workspace` command tree.

use crate::{base, ctl, gitwt, ops, wc, ws};
use clap::{Arg, ArgAction, ArgMatches, Command, FromArgMatches};
use futures::future::try_join_all;
use jj_cli::cli_util::{BoxedAsyncCliDispatch, CliRunner, CommandHelper, RevisionArg, WorkspaceCommandHelper};
use jj_cli::command_error::{internal_error_with_message, user_error, CommandError};
use jj_cli::description_util::{add_trailers, join_message_paragraphs};
use jj_cli::ui::Ui;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::workspace::{WorkingCopyFactories, Workspace};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

pub fn run() -> ExitCode {
    let mut factories = WorkingCopyFactories::new();
    factories.insert(wc::NAME.to_owned(), Box::new(wc::AivsWorkingCopyFactory));
    CliRunner::init()
        .version(concat!("0.48.0+aivs.", env!("CARGO_PKG_VERSION")))
        .add_working_copy_factories(factories)
        .add_global_args(|_ui: &mut Ui, _a: Augment| Ok(()))
        .add_subcommand(aivs_command)
        .add_dispatch_hook(hook)
        .run()
        .into()
}

// ---------------------------------------------------------------- CLI surface

/// Adds aivs flags/subcommands to upstream's `jj workspace` (see module docs).
#[derive(Clone, Debug)]
struct Augment;

impl FromArgMatches for Augment {
    fn from_arg_matches(_: &ArgMatches) -> Result<Self, clap::Error> {
        Ok(Augment)
    }
    fn update_from_arg_matches(&mut self, _: &ArgMatches) -> Result<(), clap::Error> {
        Ok(())
    }
}

impl clap::Args for Augment {
    fn augment_args(cmd: Command) -> Command {
        augment(cmd)
    }
    fn augment_args_for_update(cmd: Command) -> Command {
        augment(cmd)
    }
}

const ADD_HELP: &str = "In a repository with `aivs.enabled = true` (see `jj aivs init`), DESTINATION is the \
name of a new aivs copy-on-write workspace: it is created at `<aivs.mnt>/<name>` in O(1), with the base's \
files and build outputs already present, and the aivs daemon is started if needed. Enter it with \
`jj workspace run <name> -- <cmd>` or `jj workspace shell <name>`. Without -r, the working-copy commit \
is created on top of the base's commit. Use --plain for a regular workspace.";

fn augment(cmd: Command) -> Command {
    cmd.mut_subcommand("workspace", |w| {
        w.mut_subcommand("add", |a| {
            a.arg(
                Arg::new("aivs_base")
                    .long("base")
                    .value_name("BASE")
                    .help("[aivs] Base to create the workspace from (default: `aivs.default-base`, else `main`)")
                    .conflicts_with("aivs_from"),
            )
            .arg(
                Arg::new("aivs_from")
                    .long("from")
                    .value_name("WORKSPACE")
                    .help("[aivs] Start from a zero-copy snapshot of this aivs workspace (its files and build outputs)"),
            )
            .arg(
                Arg::new("aivs_plain")
                    .long("plain")
                    .action(ArgAction::SetTrue)
                    .help("[aivs] Create a regular (non-aivs) workspace, as upstream jj does"),
            )
            .after_long_help(ADD_HELP)
        })
        .mut_subcommand("list", |l| {
            l.arg(Arg::new("aivs_list").long("aivs").action(ArgAction::SetTrue).help("[aivs] List aivs workspaces, bases and the daemon"))
        })
        .subcommand(<RunArgs as clap::Args>::augment_args(
            Command::new("run").about("[aivs] Run a command in a workspace at its stable path (`<aivs.mnt>/ws`)"),
        ))
        .subcommand(<RunArgs as clap::Args>::augment_args(
            Command::new("shell").about("[aivs] Start $SHELL in a workspace at its stable path"),
        ))
    })
}

#[derive(clap::Args, Clone, Debug)]
struct RunArgs {
    /// Workspace name
    name: String,
    /// ns: private mount namespace where `<mnt>/ws` is the workspace (fast); pid: the daemon
    /// resolves `<mnt>/ws` per process; auto (default, or $AIVS_RUN_MODE): ns if possible
    #[arg(long, value_parser = ["auto", "ns", "pid"])]
    mode: Option<String>,
    /// Start in this subdirectory of the workspace
    #[arg(long)]
    cd: Option<String>,
    /// Keep the current directory
    #[arg(long)]
    no_cd: bool,
    #[command(flatten)]
    loc: LocArgs,
    /// Command and arguments (default: $SHELL)
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(clap::Args, Clone, Debug, Default)]
struct LocArgs {
    /// aivs home (store, bases, workspace headers). Default: `aivs.home`, $AIVS_HOME, `<repo>/.jj/aivs`
    #[arg(long, value_name = "DIR")]
    home: Option<PathBuf>,
    /// Mount point. Default: `aivs.mnt`, $AIVS_MNT, `<home>/mnt`
    #[arg(long, value_name = "DIR")]
    mnt: Option<PathBuf>,
}

#[derive(clap::Subcommand, Clone, Debug)]
enum Top {
    /// aivs: copy-on-write agent workspaces (daemon, bases, store)
    #[command(subcommand)]
    Aivs(AivsCmd),
}

#[derive(clap::Subcommand, Clone, Debug)]
enum AivsCmd {
    /// Enable aivs workspaces for this repo and import this workspace (with build outputs) as a base
    Init {
        /// Name of the base
        #[arg(long, default_value = "main")]
        base: String,
        /// Move the files into the store instead of copying (this checkout is left empty)
        #[arg(long = "move")]
        consume: bool,
        /// Only enable aivs; import no base
        #[arg(long)]
        no_base: bool,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Import a directory (default: this workspace) as a base
    Import {
        base: String,
        dir: Option<PathBuf>,
        /// Move the files into the store instead of copying
        #[arg(long = "move")]
        consume: bool,
        /// Don't record jj metadata even if DIR is a jj workspace
        #[arg(long)]
        no_jj: bool,
        #[arg(long, hide = true)]
        jj: bool,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Start the daemon (in the background unless --foreground)
    Mount {
        /// Mount point (default: see --mnt)
        dir: Option<PathBuf>,
        #[arg(long)]
        foreground: bool,
        #[arg(long)]
        threads: Option<u64>,
        #[arg(long)]
        hash_threads: Option<u64>,
        #[arg(long)]
        ttl: Option<f64>,
        /// Automatic gc period in seconds (0 = off)
        #[arg(long)]
        gc_interval: Option<u64>,
        #[arg(long)]
        stable_name: Option<String>,
        #[arg(long)]
        stable_dir_ttl: Option<f64>,
        /// Kernel caching of directory listings: auto (default: full if ns mode works, else
        /// perws), full (no pid mode), perws, off
        #[arg(long)]
        dir_cache: Option<String>,
        /// Seconds the kernel caches a failed lookup under a per-workspace path (default 60, 0 = off)
        #[arg(long)]
        neg_ttl: Option<f64>,
        #[arg(long)]
        passthrough: bool,
        #[arg(long)]
        no_writeback: bool,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Unmount (stops the daemon)
    Umount {
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Show the daemon, bases and aivs workspaces
    Status {
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Create a raw aivs workspace (no jj working copy)
    New {
        ws: String,
        #[arg(long)]
        base: String,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Delete a raw aivs workspace (for jj workspaces use `jj workspace forget`)
    Rm {
        ws: String,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Same as `jj workspace run`
    Run(RunArgs),
    /// Same as `jj workspace shell`
    Shell(RunArgs),
    /// Freeze a workspace into a new base (zero copy)
    Snapshot {
        ws: String,
        base: String,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Mark & sweep now (the daemon also does it automatically)
    Gc {
        #[arg(long)]
        full: bool,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Prove the dedup invariant; report logical vs physical size
    Verify {
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Per-workspace exclusive bytes
    Du {
        /// Also list the exclusive paths of this workspace
        #[arg(long)]
        paths: Option<String>,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Manage bases
    #[command(subcommand)]
    Base(BaseCmd),
    #[command(hide = true)]
    RustcWrapper {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    #[command(hide = true)]
    ReflinkProbe { dir: PathBuf },
    #[command(hide = true)]
    ReflinkClone { src: PathBuf, dst: PathBuf },
}

#[derive(clap::Subcommand, Clone, Debug)]
enum BaseCmd {
    /// List bases
    List {
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Remove a base no workspace uses
    Rm {
        name: String,
        #[command(flatten)]
        loc: LocArgs,
    },
}

// ---------------------------------------------------------------- locations

fn ae(e: anyhow::Error) -> CommandError {
    user_error(format!("{e:#}"))
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(r) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(r),
        None => PathBuf::from(p),
    }
}

struct Loc {
    home: PathBuf,
    mnt: PathBuf,
    stable_name: String,
    daemon_args: Vec<String>,
}

fn repo_path(helper: &CommandHelper) -> Option<PathBuf> {
    helper.workspace_loader().ok().map(|l| l.repo_path().to_path_buf())
}

fn enabled(helper: &CommandHelper) -> bool {
    helper.settings().get_bool("aivs.enabled").unwrap_or(false)
}

fn loc(helper: &CommandHelper, a: &LocArgs) -> Result<Loc, CommandError> {
    let s = helper.settings();
    let repo = repo_path(helper);
    let repo_default = repo.as_ref().and_then(|r| r.parent()).map(|jj_dir| jj_dir.join("aivs"));
    let home = a
        .home
        .clone()
        .or_else(|| s.get_string("aivs.home").ok().map(|p| expand(&p)))
        .or_else(|| std::env::var_os("AIVS_HOME").map(PathBuf::from))
        .or(repo_default)
        .unwrap_or_else(ops::default_home);
    let mnt = a
        .mnt
        .clone()
        .or_else(|| s.get_string("aivs.mnt").ok().map(|p| expand(&p)))
        .or_else(|| std::env::var_os("AIVS_MNT").map(PathBuf::from))
        .unwrap_or_else(|| home.join("mnt"));
    let mnt = std::fs::canonicalize(&mnt).unwrap_or(mnt);
    Ok(Loc {
        home,
        mnt,
        stable_name: s.get_string("aivs.stable-name").unwrap_or_else(|_| "ws".into()),
        daemon_args: s.get::<Vec<String>>("aivs.daemon-args").unwrap_or_default(),
    })
}

/// The aivs directory name of jj workspace `name`, if it is an aivs workspace of `loc`.
fn aivs_name_of(repo: &jj_lib::repo::ReadonlyRepo, loc: &Loc, name: &WorkspaceName) -> Option<String> {
    let p = repo.loader().workspace_store().get_workspace_path(name).ok().flatten()?;
    let p = std::fs::canonicalize(&p).unwrap_or(p);
    if p.parent() == Some(loc.mnt.as_path()) {
        if let Some(m) = wc::read_meta(&p.join(".jj/working_copy")) {
            return Some(m.name);
        }
        return p.file_name().map(|n| n.to_string_lossy().to_string());
    }
    None
}

/// Release an aivs workspace's space, and its base if it was created for it alone; `git_admin`:
/// its git worktree admin dir (read before upstream's forget removed the `.git` file).
fn release(ui: &Ui, loc: &Loc, aname: &str, git_admin: Option<PathBuf>) -> Result<(), CommandError> {
    if let Some(adm) = git_admin {
        match gitwt::remove_admin(&adm) {
            Ok(()) => writeln!(ui.status(), "Removed Git worktree metadata {}", adm.display())?,
            Err(e) => writeln!(ui.warning_default(), "Git worktree metadata not removed: {e:#}")?,
        }
    }
    let base = wc::read_meta(&loc.mnt.join(aname).join(".jj/working_copy"))
        .map(|m| m.base)
        .filter(|b| !b.is_empty())
        .or_else(|| ws::read_ws_header(&ws::ws_header_path(&loc.home, aname)).ok().and_then(|h| h.base));
    ops::rm_ws(&loc.mnt, aname).map_err(ae)?;
    writeln!(ui.status(), "Released aivs workspace {aname} ({})", loc.mnt.join(aname).display())?;
    if let Some(b) = base {
        if base::read_header(&loc.home, &b).map(|h| h.auto).unwrap_or(false) && ops::remove_base(&loc.home, &b).is_ok() {
            writeln!(ui.status(), "Removed base {b} (created for that workspace)")?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- dispatch

async fn hook(ui: &mut Ui, helper: &CommandHelper, old: BoxedAsyncCliDispatch<'_>) -> Result<(), CommandError> {
    if let Some(("workspace", m)) = helper.matches().subcommand() {
        match m.subcommand() {
            Some(("add", am)) => {
                let wants = am.get_one::<String>("aivs_base").is_some() || am.get_one::<String>("aivs_from").is_some();
                if !am.get_flag("aivs_plain") && (enabled(helper) || wants) {
                    if !enabled(helper) {
                        return Err(user_error("aivs is not enabled for this repository").hinted("Run `jj aivs init` first."));
                    }
                    return workspace_add(ui, helper, am).await;
                }
            }
            Some((sub @ ("run" | "shell"), rm)) => {
                let a = RunArgs::from_arg_matches(rm).map_err(|e| user_error(e.to_string()))?;
                return workspace_run(ui, helper, a, sub == "shell").await;
            }
            Some(("forget", fm)) if enabled(helper) => return workspace_forget(ui, helper, fm, old).await,
            Some(("remove", rm)) if enabled(helper) => return workspace_remove(ui, helper, rm, old).await,
            Some(("list", lm)) if lm.get_flag("aivs_list") => return workspace_list_aivs(ui, helper).await,
            _ => {}
        }
    }
    old.call(ui, helper).await
}

// ---------------------------------------------------------------- jj workspace add

async fn workspace_add(ui: &mut Ui, helper: &CommandHelper, am: &ArgMatches) -> Result<(), CommandError> {
    if helper.global_args().ignore_working_copy || helper.global_args().no_integrate_operation {
        return Err(user_error("This command must be able to update the working copy."));
    }
    let t0 = Instant::now();
    let loc = loc(helper, &LocArgs::default())?;
    let dest = am.get_one::<String>("destination").cloned().unwrap_or_default();
    let name: WorkspaceNameBuf = match am.try_get_one::<WorkspaceNameBuf>("name").ok().flatten() {
        Some(n) => n.clone(),
        None => {
            let p = Path::new(&dest);
            if dest.contains('/') {
                let abs = helper.cwd().join(p);
                let parent = abs.parent().map(|x| std::fs::canonicalize(x).unwrap_or(x.to_path_buf()));
                if parent.as_deref() != Some(loc.mnt.as_path()) {
                    return Err(user_error(format!(
                        "aivs workspaces live under {}; give a name, not a path",
                        loc.mnt.display()
                    ))
                    .hinted("Use `--plain` to create a regular workspace at a path."));
                }
            }
            p.file_name().and_then(|n| n.to_str()).unwrap_or("").into()
        }
    };
    let aname = name.as_str().to_string();
    if !ops::valid_ws_name(&aname, &loc.stable_name) {
        return Err(user_error(format!(
            "Invalid aivs workspace name {aname:?} (letters, digits, `-_.@+`; not `{}`)",
            loc.stable_name
        )));
    }
    if am.value_source("sparse_patterns") == Some(clap::parser::ValueSource::CommandLine) {
        return Err(user_error("--sparse-patterns is not supported for aivs workspaces (they inherit the base's)"));
    }
    let started = ops::ensure_daemon(&loc.home, &loc.mnt, &loc.daemon_args).map_err(ae)?;
    let old_wc = helper.workspace_helper(ui).await?;
    let repo = old_wc.repo().clone();
    // Git worktree, as upstream decides it: --colocate / --no-colocate, else colocated when the
    // current workspace is and `git.colocate` is true.
    let flag = |id: &str| am.try_get_one::<bool>(id).ok().flatten() == Some(&true);
    let colocate = if flag("colocate") {
        true
    } else if flag("no_colocate") {
        false
    } else {
        old_wc.working_copy_shared_with_git() && old_wc.settings().get_bool("git.colocate").unwrap_or(false)
    };
    let git_backend = if colocate {
        Some(jj_lib::git::get_git_backend(repo.store()).map_err(|e| user_error(format!("Cannot create a Git worktree: {e}")))?)
    } else {
        None
    };
    if repo.view().get_wc_commit_id(&name).is_some() {
        return Err(user_error(format!("Workspace named '{}' already exists", name.as_symbol())));
    }
    if loc.mnt.join(&aname).exists() {
        return Err(user_error(format!("{} already exists", loc.mnt.join(&aname).display()))
            .hinted("Remove a leftover raw workspace with `jj aivs rm <name>`."));
    }

    // Base
    let t_base = Instant::now();
    let base_name = if let Some(from) = am.get_one::<String>("aivs_from") {
        snapshot_jj_ws(ui, helper, &loc, from, None).await?
    } else {
        am.get_one::<String>("aivs_base")
            .cloned()
            .or_else(|| helper.settings().get_string("aivs.default-base").ok())
            .unwrap_or_else(|| "main".into())
    };
    let t_base = t_base.elapsed();
    let bh = base::read_header(&loc.home, &base_name)
        .map_err(|e| user_error(format!("No aivs base '{base_name}' in {}: {e}", loc.home.display())).hinted("Create one with `jj aivs init` or `jj aivs import <base>`."))?;
    let rev = bh.jj_rev.clone().ok_or_else(|| user_error(format!("Base '{base_name}' was not imported from a jj workspace")))?;
    let template = base::tree_state_path(&loc.home, &base_name);
    if !template.exists() {
        return Err(user_error(format!("Base '{base_name}' has no jj tree_state ({})", template.display())));
    }
    let base_commit_id = CommitId::try_from_hex(&rev).ok_or_else(|| user_error(format!("bad commit id {rev}")))?;
    repo.store()
        .get_commit_async(&base_commit_id)
        .await
        .map_err(|e| user_error(format!("The commit of base '{base_name}' ({rev}) is not in this repository: {e}")))?;

    // Parents (resolve before creating anything)
    let revisions: Vec<RevisionArg> =
        am.try_get_many::<RevisionArg>("revisions").ok().flatten().map(|v| v.cloned().collect()).unwrap_or_default();
    let parent_ids: Vec<CommitId> = if revisions.is_empty() {
        vec![base_commit_id.clone()]
    } else {
        old_wc.resolve_some_revsets(ui, &revisions).await?.into_iter().collect()
    };
    let parents = try_join_all(parent_ids.iter().map(|id| repo.store().get_commit_async(id))).await?;

    // The aivs workspace: O(1), the base's files are visible immediately
    let t_ws = Instant::now();
    ops::new_ws(&loc.mnt, &aname, &base_name).map_err(ae)?;
    let t_ws = t_ws.elapsed();
    let wsdir = loc.mnt.join(&aname);

    // Git worktree, part 1: the base's index (generated once per base) and, when the new `@` is
    // not on the base commit, the worktree itself before jj's transaction, so that upstream's
    // HEAD/index export moves it to the real parent (copying stat data from the base's index).
    let t_git = Instant::now();
    let mut git_index: Option<PathBuf> = None;
    let mut git_note = String::new();
    let fast_git = git_backend.is_some() && parent_ids == [base_commit_id.clone()];
    if let Some(gb) = git_backend {
        match gitwt::ensure_base_index(&loc.home, &base_name, &gb.git_repo(), &rev, &wsdir) {
            Ok((p, st)) => {
                if st.generated {
                    git_note = format!(
                        ", git index for base {base_name} generated: {} entries, {} stat'ed, {} bytes",
                        st.entries, st.stat_ok, st.bytes
                    );
                }
                git_index = Some(p);
            }
            Err(e) => writeln!(ui.warning_default(), "Could not prepare the base's git index ({e:#}); git will rebuild it")?,
        }
        if !fast_git {
            gitwt::create(gb.git_repo_path(), &wsdir, &aname, &rev, git_index.as_deref()).map_err(|e| {
                let _ = ops::rm_ws(&loc.mnt, &aname);
                ae(e.context("create the git worktree"))
            })?;
        }
    }
    let t_git = t_git.elapsed();

    let t_jj = Instant::now();
    *wc::PENDING.lock().unwrap() = Some(wc::Pending {
        template_tree_state: template,
        meta: wc::Meta { name: aname.clone(), home: loc.home.clone(), mnt: loc.mnt.clone(), base: base_name.clone() },
    });
    let init = Workspace::init_workspace_with_existing_repo(
        &wsdir,
        old_wc.repo_path(),
        &repo,
        &wc::AivsWorkingCopyFactory,
        name.clone(),
        Some(old_wc.workspace_name()),
    )
    .await;
    wc::PENDING.lock().unwrap().take();
    let git_backend_used = git_backend.is_some();
    let repo_for_git = repo.clone();
    let (new_workspace, repo) = match init {
        Ok(x) => x,
        Err(e) => {
            let _ = ops::rm_ws(&loc.mnt, &aname);
            return Err(e.into());
        }
    };
    let mut new_cmd = helper.for_workable_repo(ui, new_workspace, repo)?;
    let mut tx = new_cmd.start_transaction();
    tx.set_workspace_name(old_wc.workspace_name());
    let tree = merge_commit_trees(tx.repo(), &parents).await?;
    let parent_ids_first = parent_ids[0].clone();
    let mut builder = tx.repo_mut().new_commit(parent_ids, tree).detach();
    let paragraphs: Vec<String> =
        am.try_get_many::<String>("message_paragraphs").ok().flatten().map(|v| v.cloned().collect()).unwrap_or_default();
    let mut description = join_message_paragraphs(&paragraphs);
    if !description.is_empty() {
        builder.set_description(description);
        description = add_trailers(ui, &tx, &builder).await?;
    }
    builder.set_description(&description);
    let new_wc_commit = builder.write(tx.repo_mut()).await?;
    tx.edit(&new_wc_commit)?;
    if fast_git {
        // HEAD is written below as the parent; record it so jj doesn't import it as a git change.
        tx.repo_mut().set_git_head_target(&name, RefTarget::normal(parent_ids_first.clone()));
    }
    tx.finish(ui, format!("create initial working-copy commit in workspace {}", name.as_symbol())).await?;
    let t_jj = t_jj.elapsed();
    // Git worktree, part 2 (new `@` on the base commit): HEAD = base commit, index = the base's.
    if fast_git {
        let gb = jj_lib::git::get_git_backend(repo_for_git.store()).map_err(|e| user_error(e.to_string()))?;
        gitwt::create(gb.git_repo_path(), &wsdir, &aname, &parent_ids_first.hex(), git_index.as_deref())
            .map_err(|e| ae(e.context("create the git worktree")))?;
    }
    if git_backend_used {
        // As upstream: keep the worktree from tracking jj's own files.
        std::fs::write(wsdir.join(".jj/.gitignore"), "/*\n")?;
        writeln!(ui.status(), "Created Git worktree for the new workspace.")?;
    }
    writeln!(
        ui.status(),
        "Created aivs workspace \"{}\" in {} from base {base_name} in {:.0?} (aivs {:.1?}, jj {:.0?}{}{}{})",
        aname,
        wsdir.display(),
        t0.elapsed(),
        t_ws,
        t_jj,
        if git_backend_used { format!(", git {:.1?}{git_note}", t_git) } else { String::new() },
        if am.get_one::<String>("aivs_from").is_some() { format!(", snapshot {:.0?}", t_base) } else { String::new() },
        if started { ", daemon started" } else { "" },
    )?;
    writeln!(ui.hint_default(), "Enter it with `jj workspace run {aname} -- <cmd>` or `jj workspace shell {aname}`.")?;
    Ok(())
}

/// Snapshot jj workspace at `<mnt>/<from>` (jj + aivs) into a new base; returns the base name.
async fn snapshot_jj_ws(
    ui: &mut Ui,
    helper: &CommandHelper,
    loc: &Loc,
    from: &str,
    base_name: Option<&str>,
) -> Result<String, CommandError> {
    let path = loc.mnt.join(from);
    if !path.join(".jj/working_copy").is_dir() {
        return Err(user_error(format!("{} is not a jj workspace on the aivs mount", path.display())));
    }
    let (rev, tree_state) = snapshot_workspace_at(ui, helper, &path, true).await?;
    let bname = match base_name {
        Some(b) => b.to_string(),
        None => format!("{from}-{}", ws::now_ts().0),
    };
    if base::base_path(&loc.home, &bname).exists() {
        return Err(user_error(format!("Base {bname} already exists")));
    }
    ops::snapshot(&loc.home, &loc.mnt, from, &bname, Some(ops::JjMeta { rev, tree_state })).map_err(ae)?;
    if base_name.is_none() {
        ops::set_base_auto(&loc.home, &bname).map_err(ae)?;
    }
    Ok(bname)
}

/// Snapshot the jj working copy at `path` (any workspace of any repo); returns its working-copy
/// commit and tree_state path (now up to date).
async fn snapshot_workspace_at(ui: &mut Ui, helper: &CommandHelper, path: &Path, for_base: bool) -> Result<(String, PathBuf), CommandError> {
    let ws = helper.load_workspace_at(path, helper.settings())?;
    let repo = ws.repo_loader().load_at_head(Some(ws.workspace_name())).await?;
    let mut h: WorkspaceCommandHelper = helper.for_workable_repo(ui, ws, repo)?;
    h.maybe_snapshot(ui).await?;
    let id = h.get_wc_commit_id().ok_or_else(|| user_error("workspace has no working-copy commit"))?.clone();
    let rev = if for_base { base_commit_for(ui, h.repo(), &id).await? } else { id.hex() };
    Ok((rev, h.workspace_root().join(".jj/working_copy/tree_state")))
}

/// The commit a base of working-copy commit `id` is recorded at: its parent when `@` has no
/// changes (same tree), so new workspaces don't build on another workspace's mutable `@`.
async fn base_commit_for(ui: &Ui, repo: &std::sync::Arc<jj_lib::repo::ReadonlyRepo>, id: &CommitId) -> Result<String, CommandError> {
    let c = repo.store().get_commit_async(id).await?;
    if let [p] = c.parent_ids() {
        let pc = repo.store().get_commit_async(p).await?;
        if pc.tree_ids() == c.tree_ids() {
            return Ok(p.hex());
        }
    }
    writeln!(
        ui.warning_default(),
        "The working-copy commit {} has changes; new workspaces will be created on top of it.",
        &id.hex()[..12]
    )?;
    writeln!(ui.hint_default(), "Commit them first (`jj commit`) to start workspaces from an immutable point.")?;
    Ok(id.hex())
}

// ---------------------------------------------------------------- run / shell

async fn workspace_run(ui: &mut Ui, helper: &CommandHelper, a: RunArgs, shell: bool) -> Result<(), CommandError> {
    if shell && !a.command.is_empty() {
        return Err(user_error("`shell` takes no command; use `run`"));
    }
    let loc = loc(helper, &a.loc)?;
    let mode = a.mode.clone().or_else(|| std::env::var("AIVS_RUN_MODE").ok()).unwrap_or_else(|| "auto".into());
    let aivs_dir = loc.mnt.join(&a.name);
    if !ops::is_mounted(&loc.mnt) && enabled(helper) {
        ops::ensure_daemon(&loc.home, &loc.mnt, &loc.daemon_args).map_err(ae)?;
    }
    if ops::is_mounted(&loc.mnt) && aivs_dir.is_dir() {
        ui.finalize_pager();
        return ops::reexec_enter(ops::Enter {
            mnt: loc.mnt,
            ws: a.name,
            mode,
            stable_name: loc.stable_name,
            cd: a.cd,
            no_cd: a.no_cd,
            cmd: a.command,
        })
        .map_err(ae);
    }
    // A regular jj workspace: run the command in its directory.
    let wsc = helper.workspace_helper_no_snapshot(ui).await?;
    let name = WorkspaceNameBuf::from(a.name.clone());
    let path = wsc
        .repo()
        .loader()
        .workspace_store()
        .get_workspace_path(&name)
        .ok()
        .flatten()
        .ok_or_else(|| user_error(format!("No workspace {} (no aivs workspace under {} either)", a.name, loc.mnt.display())))?;
    use std::os::unix::process::CommandExt;
    let cmdv = if a.command.is_empty() { vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())] } else { a.command };
    let mut c = std::process::Command::new(&cmdv[0]);
    c.args(&cmdv[1..]);
    if !a.no_cd {
        let dir = match &a.cd {
            Some(sub) => path.join(sub),
            None => path,
        };
        c.current_dir(&dir).env("PWD", &dir);
    }
    ui.finalize_pager();
    Err(user_error(format!("exec {}: {}", cmdv[0], c.exec())))
}

// ---------------------------------------------------------------- forget / remove / list

fn names_arg(m: &ArgMatches) -> Vec<WorkspaceNameBuf> {
    m.try_get_many::<WorkspaceNameBuf>("workspaces").ok().flatten().map(|v| v.cloned().collect()).unwrap_or_default()
}

async fn workspace_forget(ui: &mut Ui, helper: &CommandHelper, fm: &ArgMatches, old: BoxedAsyncCliDispatch<'_>) -> Result<(), CommandError> {
    let loc = loc(helper, &LocArgs::default())?;
    let aivs: Vec<String> = {
        let wsc = helper.workspace_helper_no_snapshot(ui).await?;
        let mut names = names_arg(fm);
        if names.is_empty() {
            names.push(wsc.workspace_name().to_owned());
        }
        names
            .iter()
            .filter(|n| wsc.repo().view().get_wc_commit_id(n).is_some())
            .filter_map(|n| aivs_name_of(wsc.repo(), &loc, n))
            .collect::<Vec<_>>()
    };
    if !aivs.is_empty() {
        // Before upstream's forget, which unlinks the workspaces' git worktrees (`.git` on the mount).
        ops::ensure_daemon(&loc.home, &loc.mnt, &loc.daemon_args).map_err(ae)?;
    }
    let aivs: Vec<(String, Option<PathBuf>)> = aivs.into_iter().map(|a| { let g = gitwt::admin_of(&loc.mnt.join(&a)); (a, g) }).collect();
    old.call(ui, helper).await?;
    for (a, g) in aivs {
        release(ui, &loc, &a, g)?;
    }
    Ok(())
}

async fn workspace_remove(ui: &mut Ui, helper: &CommandHelper, rm: &ArgMatches, old: BoxedAsyncCliDispatch<'_>) -> Result<(), CommandError> {
    let loc = loc(helper, &LocArgs::default())?;
    let names = names_arg(rm);
    let mut wsc = helper.workspace_helper(ui).await?;
    let mut targets: Vec<(WorkspaceNameBuf, String)> = vec![];
    for n in &names {
        if wsc.repo().view().get_wc_commit_id(n).is_some() {
            if let Some(a) = aivs_name_of(wsc.repo(), &loc, n) {
                targets.push((n.clone(), a));
            }
        }
    }
    if targets.is_empty() {
        drop(wsc);
        return old.call(ui, helper).await;
    }
    if targets.len() != names.len() {
        return Err(user_error("Remove aivs workspaces and regular workspaces in separate commands"));
    }
    if targets.iter().any(|(n, _)| AsRef::<WorkspaceName>::as_ref(n) == wsc.workspace_name()) {
        return Err(user_error("Cannot remove the current workspace; run this from another workspace"));
    }
    ops::ensure_daemon(&loc.home, &loc.mnt, &loc.daemon_args).map_err(ae)?;
    // Snapshot each workspace first, so tracked changes survive as a commit (as upstream does).
    for (_, a) in &targets {
        snapshot_workspace_at(ui, helper, &loc.mnt.join(a), false).await?;
    }
    drop(wsc);
    wsc = helper.workspace_helper_no_snapshot(ui).await?;
    let store = wsc.repo().loader().workspace_store().clone();
    let mut tx = wsc.start_transaction();
    for (n, _) in &targets {
        tx.repo_mut().remove_workspace(n).await?;
    }
    let list = targets.iter().map(|(n, _)| n.as_symbol().to_string()).collect::<Vec<_>>().join(", ");
    tx.finish(ui, format!("remove workspace{} {list}", if targets.len() > 1 { "s" } else { "" })).await?;
    let refs: Vec<&WorkspaceName> = targets.iter().map(|(n, _)| AsRef::<WorkspaceName>::as_ref(n)).collect();
    store.forget(&refs)?;
    for (_, a) in &targets {
        let g = gitwt::admin_of(&loc.mnt.join(a));
        release(ui, &loc, a, g)?;
    }
    Ok(())
}

async fn workspace_list_aivs(ui: &mut Ui, helper: &CommandHelper) -> Result<(), CommandError> {
    let loc = loc(helper, &LocArgs::default())?;
    let wsc = helper.workspace_helper_no_snapshot(ui).await.ok();
    print_status(ui, &loc, wsc.as_ref())
}

fn print_status(ui: &mut Ui, loc: &Loc, wsc: Option<&WorkspaceCommandHelper>) -> Result<(), CommandError> {
    let mounted = ops::is_mounted(&loc.mnt);
    let daemon = ctl::ping(&loc.home);
    let mut out = ui.stdout();
    writeln!(out, "home:   {}", loc.home.display())?;
    writeln!(
        out,
        "mount:  {} ({})",
        loc.mnt.display(),
        match (mounted, daemon) {
            (true, Some((_, pid))) => format!("mounted, daemon pid {pid}"),
            (true, None) => "mounted, daemon not answering".into(),
            (false, _) => "not mounted".into(),
        }
    )?;
    writeln!(out, "bases:")?;
    for b in base::list_bases(&loc.home).unwrap_or_default() {
        let h = base::read_header(&loc.home, &b).ok();
        let rev = h.as_ref().and_then(|h| h.jj_rev.clone()).map(|r| r[..12.min(r.len())].to_string()).unwrap_or("-".into());
        let auto = if h.as_ref().map(|h| h.auto).unwrap_or(false) { " (auto)" } else { "" };
        writeln!(out, "  {b:<24} commit {rev}{auto}")?;
    }
    writeln!(out, "workspaces:")?;
    for w in ws::list_ws_headers(&loc.home).unwrap_or_default() {
        let jj = match wsc {
            Some(wsc) => {
                let n = WorkspaceNameBuf::from(w.name.clone());
                let meta = wc::read_meta(&loc.mnt.join(&w.name).join(".jj/working_copy"));
                match (wsc.repo().view().get_wc_commit_id(&n), meta) {
                    (Some(id), _) => format!("jj workspace {} @ {}", w.name, &id.hex()[..12]),
                    (None, Some(_)) => "jj working copy, not in the repo view (forgotten?)".into(),
                    (None, None) => "raw (no jj working copy)".into(),
                }
            }
            None => String::new(),
        };
        let git = match gitwt::admin_of(&loc.mnt.join(&w.name)) {
            Some(a) => format!(", git worktree {}", a.file_name().unwrap_or_default().to_string_lossy()),
            None => String::new(),
        };
        writeln!(out, "  {:<24} base {:<20} {jj}{git}", w.name, w.base.unwrap_or_else(|| "-".into()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------- jj aivs ...

async fn aivs_command(ui: &mut Ui, helper: &CommandHelper, cmd: Top) -> Result<(), CommandError> {
    let Top::Aivs(cmd) = cmd;
    match cmd {
        AivsCmd::Init { base: bname, consume, no_base, loc: la } => {
            let mut wsc = helper.workspace_helper(ui).await?;
            if wsc.working_copy().name() == wc::NAME {
                return Err(user_error("Run `jj aivs init` in a regular workspace (e.g. the main one)"));
            }
            let loc = loc(helper, &la)?;
            std::fs::create_dir_all(&loc.home)?;
            if !no_base {
                if base::base_path(&loc.home, &bname).exists() {
                    writeln!(ui.status(), "Base {bname} already exists; not re-importing")?;
                } else {
                    let id = wsc.get_wc_commit_id().ok_or_else(|| user_error("no working-copy commit"))?.clone();
                    let rev = base_commit_for(ui, wsc.repo(), &id).await?;
                    let root = wsc.workspace_root().to_path_buf();
                    let meta = ops::JjMeta { rev, tree_state: root.join(".jj/working_copy/tree_state") };
                    ops::import(&loc.home, &bname, &root, consume, Some(meta), false).map_err(ae)?;
                    if consume {
                        // The files now live only in the base. Give this workspace an empty sparse set
                        // (as `jj sparse set --clear` would) so jj doesn't snapshot them as deleted.
                        let (mut locked, _) = wsc.start_working_copy_mutation().await?;
                        locked.locked_wc().set_sparse_patterns(vec![]).await.map_err(|e| {
                            internal_error_with_message("Failed to clear the sparse patterns", e)
                        })?;
                        let op_id = locked.locked_wc().old_operation_id().clone();
                        locked.finish(op_id).await?;
                        writeln!(
                            ui.status(),
                            "Workspace {} now checks out no files (sparse patterns cleared; `jj sparse reset` restores them)",
                            wsc.workspace_name().as_symbol()
                        )?;
                        if wsc.working_copy_shared_with_git() {
                            writeln!(
                                ui.warning_default(),
                                "This checkout is colocated with git: `git status` here shows the moved files as deleted \
                                 (git has no sparse patterns); the aivs workspaces are unaffected"
                            )?;
                        }
                    }
                }
            }
            let exe = std::env::current_exe()?;
            let set = |k: &str, v: &str| -> Result<(), CommandError> {
                let st = std::process::Command::new(&exe)
                    .args(["--ignore-working-copy", "-R"])
                    .arg(wsc.workspace_root())
                    .args(["config", "set", "--repo", k, v])
                    .status()?;
                if !st.success() {
                    return Err(user_error(format!("jj config set --repo {k} failed")));
                }
                Ok(())
            };
            set("aivs.enabled", "true")?;
            if la.home.is_some() {
                set("aivs.home", &loc.home.to_string_lossy())?;
            }
            if la.mnt.is_some() {
                set("aivs.mnt", &loc.mnt.to_string_lossy())?;
            }
            if bname != "main" {
                set("aivs.default-base", &bname)?;
            }
            writeln!(ui.status(), "aivs enabled: home {}, mount {}", loc.home.display(), loc.mnt.display())?;
            writeln!(ui.hint_default(), "Create agent workspaces with `jj workspace add <name>`.")?;
        }
        AivsCmd::Import { base: bname, dir, consume, no_jj, jj: _, loc: la } => {
            let loc = loc(helper, &la)?;
            if base::base_path(&loc.home, &bname).exists() {
                return Err(user_error(format!("Base {bname} already exists")).hinted("Pick a new name, or `jj aivs base rm` it first."));
            }
            let dir = match dir {
                Some(d) => helper.cwd().join(d),
                None => helper.workspace_helper_no_snapshot(ui).await?.workspace_root().to_path_buf(),
            };
            let meta = if !no_jj && dir.join(".jj").is_dir() {
                let (rev, tree_state) = snapshot_workspace_at(ui, helper, &dir, true).await?;
                Some(ops::JjMeta { rev, tree_state })
            } else {
                None
            };
            ops::import(&loc.home, &bname, &dir, consume, meta, false).map_err(ae)?;
        }
        AivsCmd::Mount { dir, foreground, threads, hash_threads, ttl, gc_interval, stable_name, stable_dir_ttl, dir_cache, neg_ttl, passthrough, no_writeback, loc: la } => {
            let mut la = la;
            if dir.is_some() {
                la.mnt = dir;
            }
            if let Some(m) = &la.mnt {
                std::fs::create_dir_all(m)?;
            }
            let loc = loc(helper, &la)?;
            let mut args: Vec<String> = loc.daemon_args.clone();
            let mut push = |k: &str, v: Option<String>| {
                if let Some(v) = v {
                    args.push(format!("--{k}"));
                    args.push(v);
                }
            };
            push("threads", threads.map(|x| x.to_string()));
            push("hash-threads", hash_threads.map(|x| x.to_string()));
            push("ttl", ttl.map(|x| x.to_string()));
            push("gc-interval", gc_interval.map(|x| x.to_string()));
            push("stable-name", stable_name);
            push("stable-dir-ttl", stable_dir_ttl.map(|x| x.to_string()));
            push("dir-cache", dir_cache);
            push("neg-ttl", neg_ttl.map(|x| x.to_string()));
            if passthrough {
                args.push("--passthrough".into());
            }
            if no_writeback {
                args.push("--no-writeback".into());
            }
            if foreground {
                let (_, fl, _) = crate::flags(&args, crate::MOUNT_SWITCHES);
                std::fs::create_dir_all(&loc.mnt)?;
                ops::mount(&loc.home, &loc.mnt, ops::mount_opts(&fl)).map_err(ae)?;
            } else if ops::ensure_daemon(&loc.home, &loc.mnt, &args).map_err(ae)? {
                writeln!(ui.status(), "Mounted {} (daemon log: {})", loc.mnt.display(), loc.home.join("daemon.log").display())?;
            } else {
                writeln!(ui.status(), "Already mounted: {}", loc.mnt.display())?;
            }
        }
        AivsCmd::Umount { loc: la } => {
            let loc = loc(helper, &la)?;
            ops::umount(&loc.mnt).map_err(ae)?;
            writeln!(ui.status(), "Unmounted {}", loc.mnt.display())?;
        }
        AivsCmd::Status { loc: la } => {
            let loc = loc(helper, &la)?;
            let wsc = helper.workspace_helper_no_snapshot(ui).await.ok();
            print_status(ui, &loc, wsc.as_ref())?;
        }
        AivsCmd::New { ws: w, base: b, loc: la } => {
            let loc = loc(helper, &la)?;
            let t = ops::new_ws(&loc.mnt, &w, &b).map_err(ae)?;
            writeln!(ui.status(), "created {w} in {t:.1?}")?;
        }
        AivsCmd::Rm { ws: w, loc: la } => {
            let loc = loc(helper, &la)?;
            ops::rm_ws(&loc.mnt, &w).map_err(ae)?;
            writeln!(ui.status(), "removed {w}")?;
        }
        AivsCmd::Run(a) => return workspace_run(ui, helper, a, false).await,
        AivsCmd::Shell(a) => return workspace_run(ui, helper, a, true).await,
        AivsCmd::Snapshot { ws: w, base: b, loc: la } => {
            let loc = loc(helper, &la)?;
            let t = Instant::now();
            if loc.mnt.join(&w).join(".jj/working_copy").is_dir() {
                snapshot_jj_ws(ui, helper, &loc, &w, Some(&b)).await?;
            } else {
                ops::snapshot(&loc.home, &loc.mnt, &w, &b, None).map_err(ae)?;
            }
            writeln!(ui.stdout(), "snapshot {w} -> base {b} in {:.1?}", t.elapsed())?;
        }
        AivsCmd::Gc { full, loc: la } => {
            let loc = loc(helper, &la)?;
            let mnt = ops::is_mounted(&loc.mnt).then_some(loc.mnt.as_path());
            ops::gc(&loc.home, mnt, full).map_err(ae)?;
        }
        AivsCmd::Verify { loc: la } => {
            let loc = loc(helper, &la)?;
            if ops::is_mounted(&loc.mnt) {
                ops::flush(&loc.home, &loc.mnt).map_err(ae)?;
            }
            ops::verify(&loc.home, true, None).map_err(ae)?;
        }
        AivsCmd::Du { paths, loc: la } => {
            let loc = loc(helper, &la)?;
            if ops::is_mounted(&loc.mnt) {
                ops::flush(&loc.home, &loc.mnt).map_err(ae)?;
            }
            ops::verify(&loc.home, false, paths.as_deref()).map_err(ae)?;
        }
        AivsCmd::Base(BaseCmd::List { loc: la }) => {
            let loc = loc(helper, &la)?;
            for b in base::list_bases(&loc.home).unwrap_or_default() {
                let h = base::read_header(&loc.home, &b).map_err(|e| user_error(e.to_string()))?;
                writeln!(ui.stdout(), "{b}\tcommit {}\tfrom {}{}", h.jj_rev.unwrap_or("-".into()), h.source_dir, if h.auto { "\tauto" } else { "" })?;
            }
        }
        AivsCmd::Base(BaseCmd::Rm { name, loc: la }) => {
            let loc = loc(helper, &la)?;
            ops::remove_base(&loc.home, &name).map_err(ae)?;
            writeln!(ui.status(), "Removed base {name}")?;
        }
        AivsCmd::RustcWrapper { args } => ops::rustc_wrapper(&args).map_err(ae)?,
        AivsCmd::ReflinkProbe { dir } => ops::reflink_probe(&dir),
        AivsCmd::ReflinkClone { src, dst } => ops::reflink_clone(&src, &dst).map_err(ae)?,
    }
    Ok(())
}
