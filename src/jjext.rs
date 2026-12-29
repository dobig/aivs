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

use crate::{agent, base, ctl, gitwt, jsonout, land, oplog, ops, overlap, wc, ws};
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
    let agent_layer = agent::init();
    let mut factories = WorkingCopyFactories::new();
    factories.insert(wc::NAME.to_owned(), Box::new(wc::AivsWorkingCopyFactory));
    let mut runner = CliRunner::init()
        .version(concat!("0.48.0+aivs.", env!("CARGO_PKG_VERSION")))
        .add_working_copy_factories(factories);
    if let Some(l) = agent_layer {
        runner = runner.add_extra_config(l);
    }
    let code = runner
        .add_global_args(|_ui: &mut Ui, _a: Augment| Ok(()))
        .add_subcommand(aivs_command)
        .add_dispatch_hook(hook)
        .run();
    agent::finish(code)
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
    cmd.arg(
        Arg::new("aivs_json")
            .long("json")
            .global(true)
            .action(ArgAction::SetTrue)
            .help_heading("Global Options")
            .help("[aivs] Machine-readable output: one JSON document on stdout, errors as JSON on stderr (docs/agent.md)")
            // Listed in help and completions only in agent mode, so human `jj --help` stays upstream's.
            .hide(!agent::agent()),
    )
    .mut_subcommand("workspace", |w| {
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
            .arg(
                Arg::new("aivs_count")
                    .long("count")
                    .value_name("N")
                    .value_parser(clap::value_parser!(u32).range(1..))
                    .help("[aivs] Create N workspaces named DESTINATION<K>..DESTINATION<K+N-1> in one operation"),
            )
            .arg(
                Arg::new("aivs_start")
                    .long("start")
                    .value_name("K")
                    .value_parser(clap::value_parser!(u32))
                    .requires("aivs_count")
                    .help("[aivs] First number for --count (default 1)"),
            )
            .after_long_help(ADD_HELP)
        })
        .mut_subcommand("list", |l| {
            l.arg(Arg::new("aivs_list").long("aivs").action(ArgAction::SetTrue).help("[aivs] List aivs workspaces, bases and the daemon"))
        })
        .subcommand(<RunArgs as clap::Args>::augment_args(
            Command::new("run").about("[aivs] Run a command in a workspace at its stable path (`<aivs.mnt>/ws`)"),
        ))
        .subcommand(<ShellArgs as clap::Args>::augment_args(
            Command::new("shell").about("[aivs] Start $SHELL in a workspace at its stable path (to run a command: `run`)"),
        ))
    })
}

// `shell`: `run` without a command (`$SHELL`). (No doc comment: it would replace the `about`.)
#[derive(clap::Args, Clone, Debug)]
struct ShellArgs {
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
}

impl From<ShellArgs> for RunArgs {
    fn from(a: ShellArgs) -> RunArgs {
        RunArgs { name: a.name, mode: a.mode, cd: a.cd, no_cd: a.no_cd, loc: a.loc, command: vec![] }
    }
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
pub(crate) struct LocArgs {
    /// aivs home (store, bases, workspace headers). Default: `aivs.home`, $AIVS_HOME, else
    /// reflink: `<repo-parent>/<repo-name>.aivs` (`aivs.home-layout`), FUSE: `<repo>/.jj/aivs`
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
    /// [aivs] Land a workspace: rebase its commits onto trunk, move the trunk bookmark, remove the workspace
    Land(land::LandArgs),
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
        /// How workspaces are made: `fuse` (daemon + store; O(1) creation, dirty set, stable path) or
        /// `reflink` (CoW clones of the base: APFS clonefile, btrfs/XFS FICLONE; no FUSE daemon).
        /// `auto`: macOS → reflink if the filesystem supports it, else fuse; Linux → fuse.
        #[arg(long, default_value = "auto", value_parser = ["auto", "fuse", "reflink"])]
        backend: String,
        /// Reflink: then run `jj aivs warm` (build the base's dependencies once, for every workspace to reuse)
        #[arg(long)]
        warm: bool,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Reflink: build a base's cargo dependencies once through the aivs wrapper, so that new
    /// workspaces reuse them (trusted dependency builds, docs/jj-dist.md §12)
    Warm {
        /// The base (default: `aivs.default-base`, else main)
        #[arg(long)]
        base: Option<String>,
        /// Also `cargo test --no-run` (dev-dependencies, test profile)
        #[arg(long)]
        tests: bool,
        /// Mark the base trusted first: you vouch for its files (warming runs its build scripts and
        /// proc macros as you, and every workspace then reuses what it built). Needed for bases
        /// made by `jj aivs snapshot`, `workspace add --from`, or an older aivs
        #[arg(long)]
        trust: bool,
        /// Arguments for every cargo command (after `--`), e.g. `-- --release --all-features`
        #[arg(last = true)]
        cargo_args: Vec<String>,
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
        /// Mark the base trusted: DIR is your own checkout, so workspaces may reuse the dependency
        /// builds of `jj aivs warm` (docs/jj-dist.md §12). Refused for directories in aivs
        /// workspaces or an aivs home. Without it the base is untrusted (only `jj aivs init` trusts
        /// implicitly)
        #[arg(long)]
        trust: bool,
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
    /// Files that two or more workspaces are changing (early conflict warning)
    Overlap(overlap::OverlapArgs),
    /// Same as `jj land`
    Land(land::LandArgs),
    /// Same as `jj workspace run`
    Run(RunArgs),
    /// Same as `jj workspace shell`
    Shell(ShellArgs),
    /// Freeze a workspace into a new base (zero copy)
    Snapshot {
        ws: String,
        base: String,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Mark & sweep now (the daemon also does it automatically). Reflink backend: `aivs dedup`
    Gc {
        #[arg(long)]
        full: bool,
        /// Reflink backend: don't run `jj aivs dedup`
        #[arg(long)]
        no_dedup: bool,
        #[command(flatten)]
        loc: LocArgs,
    },
    /// Bound the operation log now: keep the newest operations within `aivs.op-log.max-size`
    /// bytes of views (also done automatically after commands); remaps every workspace
    OpPrune {
        /// Bytes of views to keep (e.g. 512M; default: `aivs.op-log.max-size`, else 512M)
        #[arg(long)]
        max_size: Option<String>,
        /// Keep at least this many operations (default: `aivs.op-log.min-ops`, else 200)
        #[arg(long)]
        min_ops: Option<usize>,
        /// Only report what would be kept
        #[arg(long)]
        dry_run: bool,
    },
    /// [reflink, macOS] Make identical files in bases and workspaces share their blocks again
    /// (replaces duplicates with APFS clones; never hard links)
    Dedup(DedupArgs),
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

#[derive(clap::Args, Clone, Debug, Default)]
pub(crate) struct DedupArgs {
    /// Only report what would be replaced (groups, bytes reclaimable)
    #[arg(long)]
    dry_run: bool,
    /// Ignore files smaller than this, e.g. 64K (default: `aivs.dedup.min-size`, else 4K)
    #[arg(long, value_name = "SIZE")]
    min_size: Option<String>,
    /// Leave files whose data or metadata changed within this many seconds alone
    /// (default: `aivs.dedup.quiet-period`, else 30)
    #[arg(long, value_name = "SECONDS")]
    quiet_period: Option<f64>,
    /// Also replace files in workspaces where some process has its working directory
    /// (files open in any process are still skipped)
    #[arg(long)]
    include_busy: bool,
    /// Keep running: watch bases and workspaces with FSEvents and dedup changed files once they
    /// have been quiet for the quiet period
    #[arg(long)]
    watch: bool,
    /// List every replaced group (default: the 20 largest)
    #[arg(long)]
    all: bool,
    /// Keep replaced files in quarantine at least this many seconds before deleting them
    /// (default: `aivs.dedup.grace`, else 600)
    #[arg(long, value_name = "SECONDS")]
    grace: Option<f64>,
    /// List the quarantine (replaced files waiting for their grace period, conflicts, orphans);
    /// with --restore/--discard, resolve entries. Nothing else is done.
    #[arg(long)]
    recover: bool,
    /// With --recover: put the quarantined version of entry ID back at its path (what is at the
    /// path takes its place in quarantine; nothing is overwritten)
    #[arg(long, value_name = "ID", requires = "recover")]
    restore: Vec<String>,
    /// With --recover: delete the quarantined file of entry ID (or an orphan's name)
    #[arg(long, value_name = "ID", requires = "recover")]
    discard: Vec<String>,
    #[command(flatten)]
    loc: LocArgs,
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

pub(crate) struct Loc {
    pub home: PathBuf,
    /// Where workspace `X` lives (`<mnt>/X`): the FUSE mount, or a plain directory (reflink).
    pub mnt: PathBuf,
    pub stable_name: String,
    pub daemon_args: Vec<String>,
    pub backend: ops::Backend,
    /// Reflink: the cargo rustc-wrapper for workspaces (`aivs.cargo.remap-paths`, `aivs.cargo.reuse`).
    pub cargo: crate::cargowrap::Mode,
}

impl Loc {
    /// FUSE: make sure the daemon serves the mount (true if started now). Reflink: nothing to do.
    pub fn ensure_ready(&self) -> anyhow::Result<bool> {
        match self.backend {
            ops::Backend::Fuse => ops::ensure_daemon(&self.home, &self.mnt, &self.daemon_args),
            ops::Backend::Reflink => Ok(false),
        }
    }

    pub fn new_ws(&self, wsn: &str, base: &str) -> anyhow::Result<std::time::Duration> {
        match self.backend {
            ops::Backend::Fuse => ops::new_ws(&self.mnt, wsn, base),
            ops::Backend::Reflink => {
                let t = ops::reflink_new_ws(&self.home, &self.mnt, wsn, base)?;
                self.install_cargo_config();
                Ok(t)
            }
        }
    }

    /// Reflink: (re)write `<mnt>/.cargo/` (path-independent builds); a failure is only a warning.
    pub fn install_cargo_config(&self) {
        if self.backend != ops::Backend::Reflink {
            return;
        }
        let r = std::env::current_exe().and_then(std::fs::canonicalize).and_then(|exe| crate::cargowrap::install(&self.mnt, &self.home, self.cargo, &exe));
        if let Err(e) = r {
            eprintln!("Warning: cargo path remapping for aivs workspaces not set up: {e}");
            return;
        }
        // Once per command (`workspace add --count` installs for each workspace).
        static WARNED: std::sync::Once = std::sync::Once::new();
        if self.cargo.remap {
            WARNED.call_once(|| {
                let trees: Vec<(PathBuf, Option<PathBuf>)> = base::list_bases(&self.home)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|b| {
                        let src = base::read_header(&self.home, &b).ok().map(|h| PathBuf::from(h.source_dir)).filter(|p| p.is_absolute());
                        (ops::base_tree_dir(&self.home, &b), src)
                    })
                    .collect();
                for w in crate::cargowrap::wrapper_conflicts(&self.mnt, &trees) {
                    eprintln!("Warning: {w}");
                }
            });
        }
    }

    pub fn rm_ws(&self, wsn: &str) -> anyhow::Result<()> {
        match self.backend {
            ops::Backend::Fuse => ops::rm_ws(&self.mnt, wsn),
            ops::Backend::Reflink => ops::reflink_rm_ws(&self.home, &self.mnt, wsn),
        }
    }

    pub fn snapshot(&self, wsn: &str, bname: &str, jj: Option<ops::JjMeta>) -> anyhow::Result<std::time::Duration> {
        match self.backend {
            ops::Backend::Fuse => ops::snapshot(&self.home, &self.mnt, wsn, bname, jj),
            ops::Backend::Reflink => ops::reflink_snapshot(&self.home, &self.mnt, wsn, bname, jj),
        }
    }

    /// `trusted`: `dir` is the user's own checkout, not an agent workspace (base.rs).
    pub fn import(&self, bname: &str, dir: &Path, consume: bool, jj: Option<ops::JjMeta>, trusted: bool) -> anyhow::Result<()> {
        match self.backend {
            ops::Backend::Fuse => ops::import(&self.home, bname, dir, consume, jj, false, trusted),
            ops::Backend::Reflink if consume => {
                anyhow::bail!("--move is for the FUSE store; the reflink backend clones the checkout (no second copy on disk)")
            }
            ops::Backend::Reflink => ops::reflink_import(&self.home, bname, dir, jj, false, trusted),
        }
    }

    /// `aivs.json` of a new workspace `name` from base `base`.
    pub fn meta(&self, name: &str, base: &str) -> wc::Meta {
        wc::Meta {
            name: name.to_string(),
            home: self.home.clone(),
            mnt: self.mnt.clone(),
            base: base.to_string(),
            backend: match self.backend {
                ops::Backend::Fuse => String::new(),
                b => b.name().to_string(),
            },
        }
    }

    /// Git index for a new worktree at `wsdir` (`wsn`). FUSE: the base's shared index (the mount
    /// reports the same stat data in every workspace). Reflink: one built from this clone's own
    /// files (each clone has its own inodes and ctimes), in a temporary file that `gitwt::create`
    /// hard-links; remove it afterwards with `drop_worktree_index`.
    pub fn worktree_index(&self, base: &str, git_repo: &gix::Repository, rev: &str, wsn: &str) -> anyhow::Result<(PathBuf, gitwt::IndexStats)> {
        let wsdir = self.mnt.join(wsn);
        match self.backend {
            ops::Backend::Fuse => gitwt::ensure_base_index(&self.home, base, git_repo, rev, &wsdir),
            ops::Backend::Reflink => {
                let (bytes, mut st) = gitwt::build_index(git_repo, rev, &wsdir)?;
                let dir = self.home.join("tmp");
                std::fs::create_dir_all(&dir)?;
                let p = dir.join(format!("git-index-{}-{wsn}", std::process::id()));
                std::fs::write(&p, &bytes)?;
                st.bytes = bytes.len();
                st.generated = true;
                Ok((p, st))
            }
        }
    }

    pub fn drop_worktree_index(&self, p: Option<&Path>) {
        if let (ops::Backend::Reflink, Some(p)) = (self.backend, p) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Error for a FUSE-only command run on a reflink repo.
    fn fuse_only(&self, what: &str) -> Result<(), CommandError> {
        if self.backend == ops::Backend::Reflink {
            return Err(user_error(format!("`{what}` does not apply to the reflink backend (no FUSE mount, no store)")).hinted(
                "The maintenance daemon (dedup, warm) follows settings: `jj config set --repo aivs.auto.dedup false` and \
                 `jj config set --repo aivs.auto.warm false`; the next jj command in the repository then stops it.",
            ));
        }
        Ok(())
    }
}

pub(crate) fn repo_path(helper: &CommandHelper) -> Option<PathBuf> {
    helper.workspace_loader().ok().map(|l| l.repo_path().to_path_buf())
}

/// The user's own checkout: the jj workspace that holds the repository (`<checkout>/.jj/repo`),
/// unless it is an aivs workspace. Every aivs workspace's `.jj/repo` points there.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // the maintenance daemon is macOS-only
pub(crate) fn checkout_of(helper: &CommandHelper) -> Option<PathBuf> {
    let repo = repo_path(helper)?;
    let c = repo.parent()?.parent()?.to_path_buf();
    let wc = c.join(".jj/working_copy");
    if !wc.is_dir() || std::fs::read_to_string(wc.join("type")).is_ok_and(|t| t.trim() == wc::NAME) {
        return None;
    }
    Some(c)
}

pub(crate) fn enabled(helper: &CommandHelper) -> bool {
    helper.settings().get_bool("aivs.enabled").unwrap_or(false)
}

/// `jj aivs init` ran in this repository (it records `aivs.backend`), whether or not
/// `aivs.enabled` is still true: its workspaces must still be released by `forget`/`remove`.
pub(crate) fn set_up(helper: &CommandHelper) -> bool {
    enabled(helper) || helper.settings().get_string("aivs.backend").is_ok()
}

pub(crate) fn loc(helper: &CommandHelper, a: &LocArgs) -> Result<Loc, CommandError> {
    let backend = match helper.settings().get_string("aivs.backend") {
        Ok(b) => ops::Backend::parse(&b).ok_or_else(|| user_error(format!("aivs.backend = {b:?}: expected \"fuse\" or \"reflink\"")))?,
        Err(_) => ops::Backend::default_for_build(),
    };
    loc_for(helper, a, backend)
}

pub(crate) fn loc_for(helper: &CommandHelper, a: &LocArgs, backend: ops::Backend) -> Result<Loc, CommandError> {
    if backend == ops::Backend::Fuse && !ops::fuse_built() {
        return Err(user_error("This repository uses the aivs FUSE backend, but this aivs binary was built without FUSE")
            .hinted("macOS: install macFUSE and rebuild with `cargo build --release --features macfuse`."));
    }
    let s = helper.settings();
    let repo = repo_path(helper);
    let repo_default = repo.as_ref().and_then(|r| default_home_for(r, backend, s.get_string("aivs.home-layout").ok().as_deref()));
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
        .unwrap_or_else(|| home.join(match backend {
            ops::Backend::Fuse => "mnt",
            ops::Backend::Reflink => "workspaces",
        }));
    let mnt = std::fs::canonicalize(&mnt).unwrap_or(mnt);
    Ok(Loc {
        home,
        mnt,
        stable_name: s.get_string("aivs.stable-name").unwrap_or_else(|_| "ws".into()),
        daemon_args: s.get::<Vec<String>>("aivs.daemon-args").unwrap_or_default(),
        backend,
        cargo: {
            let remap = s.get_bool("aivs.cargo.remap-paths").unwrap_or(true);
            let reuse = remap && s.get_bool("aivs.cargo.reuse").unwrap_or(true);
            let from_workspaces = reuse && s.get_bool("aivs.cargo.reuse-from-workspaces").unwrap_or(false);
            crate::cargowrap::Mode { remap, reuse, from_workspaces }
        },
    })
}

/// `aivs.home-layout` values. `sibling` (the reflink default since the field fixes):
/// `<repo-parent>/<repo-name>.aivs`, outside the checkout, so no path of a workspace has a `.jj` or
/// `.git` component (tools such as Tailwind's scanner stop honouring `.gitignore` below one).
/// `jj`: `<repo>/.jj/aivs`, the layout before (and FUSE's).
pub(crate) const LAYOUT_SIBLING: &str = "sibling";
pub(crate) const LAYOUT_JJ: &str = "jj";
/// A file in every reflink aivs home made by `jj aivs init`.
pub(crate) const HOME_MARK: &str = ".aivs-home";

/// The sibling home of the checkout that holds `<checkout>/.jj/repo`: `<parent>/<name>.aivs`.
pub(crate) fn sibling_home(repo: &Path) -> Option<PathBuf> {
    let checkout = repo.parent()?.parent()?;
    let checkout = std::fs::canonicalize(checkout).unwrap_or_else(|_| checkout.to_path_buf());
    let name = checkout.file_name()?;
    let mut n = name.to_os_string();
    n.push(".aivs");
    Some(checkout.parent()?.join(n))
}

/// The default aivs home of repository `repo` (`<checkout>/.jj/repo`), when neither `--home`,
/// `aivs.home` nor `$AIVS_HOME` names one. FUSE: `<checkout>/.jj/aivs`. Reflink: what
/// `aivs.home-layout` says (`jj aivs init` records `sibling`); without the setting (a repository
/// set up before it existed, or not set up yet) `<checkout>/.jj/aivs` if that exists (never
/// moved silently), else the sibling.
pub(crate) fn default_home_for(repo: &Path, backend: ops::Backend, layout: Option<&str>) -> Option<PathBuf> {
    let jj_home = repo.parent()?.join("aivs");
    if backend == ops::Backend::Fuse {
        return Some(jj_home);
    }
    match layout {
        Some(LAYOUT_JJ) => Some(jj_home),
        Some(_) => sibling_home(repo),
        None if jj_home.is_dir() => Some(jj_home),
        None => sibling_home(repo),
    }
}

/// `jj aivs init`: the home must be on the checkout's volume (clones can't cross volumes) and
/// writable. Creates it.
fn check_home_volume(home: &Path, checkout: &Path, explicit: bool) -> Result<(), CommandError> {
    use std::os::unix::fs::MetadataExt as _;
    let hint = |what: &str| {
        format!(
            "{what} Name a directory on the same volume as {} with `jj aivs init --home <dir>` \
             (or `--home {}/.jj/aivs`, the layout before: workspaces inside `.jj`, where tools such as \
             Tailwind's scanner ignore `.gitignore`).",
            checkout.display(),
            checkout.display()
        )
    };
    let parent = home.parent().unwrap_or(home);
    let existing = home.ancestors().find(|a| a.exists()).unwrap_or(parent);
    let cdev = std::fs::metadata(checkout).map(|m| m.dev()).ok();
    let hdev = std::fs::metadata(existing).map(|m| m.dev()).ok();
    if cdev.is_some() && hdev.is_some() && cdev != hdev {
        return Err(user_error(format!(
            "The aivs home {} is on another volume than the checkout {}: APFS clones can't cross volumes",
            home.display(),
            checkout.display()
        ))
        .hinted(hint(if explicit { "" } else { "The default home is next to the repository, which is on another volume here." })));
    }
    if let Err(e) = std::fs::create_dir_all(home) {
        return Err(user_error(format!("Cannot create the aivs home {}: {e}", home.display()))
            .hinted(hint(if explicit { "" } else { "The default home is next to the repository." })));
    }
    if let (Some(c), Ok(m)) = (cdev, std::fs::metadata(home)) {
        if m.dev() != c {
            return Err(user_error(format!("The aivs home {} is on another volume than the checkout {}", home.display(), checkout.display())).hinted(hint("")));
        }
    }
    Ok(())
}

/// The aivs directory name of jj workspace `name`, if it is an aivs workspace of `loc`.
pub(crate) fn aivs_name_of(repo: &jj_lib::repo::ReadonlyRepo, loc: &Loc, name: &WorkspaceName) -> Option<String> {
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
pub(crate) fn release(ui: &Ui, loc: &Loc, aname: &str, git_admin: Option<PathBuf>) -> Result<(), CommandError> {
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
    loc.rm_ws(aname).map_err(ae)?;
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
    agent::on_dispatch(ui, helper)?;
    let mut r = Box::pin(dispatch(ui, helper, Some(old))).await;
    if let Err(e) = &r {
        if is_stale_error(e) && auto_update_stale(helper) {
            match Box::pin(recover_stale(ui, helper)).await {
                Ok(()) => r = Box::pin(dispatch(ui, helper, None)).await,
                Err(e2) => {
                    writeln!(ui.warning_default(), "Automatic recovery of the stale working copy failed: {}", e2.error)?;
                }
            }
        }
    }
    if r.is_ok() && enabled(helper) {
        auto_prune(ui, helper).await;
    }
    // Also with `aivs.enabled = false`: then it stops the daemon (and never starts one).
    auto_maint(ui, helper);
    match r {
        Err(e) if agent::json_errors() => Err(agent::report_error(e, helper)),
        r => r,
    }
}

/// The dispatch that comes after ours: upstream's (or `jj aivs`/`jj land`) for the first run;
/// `None` when a command is run again after a stale-working-copy recovery.
pub(crate) async fn fallback(ui: &mut Ui, helper: &CommandHelper, old: Option<BoxedAsyncCliDispatch<'_>>) -> Result<(), CommandError> {
    match old {
        Some(o) => o.call(ui, helper).await,
        None => match Top::from_arg_matches(helper.matches()) {
            Ok(top) => Box::pin(aivs_command(ui, helper, top)).await,
            Err(_) => Box::pin(jj_cli::commands::run_command(ui, helper)).await,
        },
    }
}

pub(crate) fn is_stale_error(e: &CommandError) -> bool {
    let t = e.error.to_string();
    t.contains("working copy is stale") || t.contains("sibling of the working copy's operation") || t.contains("Could not read working copy's operation")
}

/// `aivs.auto-update-stale` (default: on in agent mode).
fn auto_update_stale(helper: &CommandHelper) -> bool {
    let g = helper.global_args();
    if g.ignore_working_copy || g.at_operation.is_some() {
        return false;
    }
    if let Some(("workspace", m)) = helper.matches().subcommand() {
        if matches!(m.subcommand(), Some(("update-stale", _))) {
            return false;
        }
    }
    helper.settings().get_bool("aivs.auto-update-stale").unwrap_or_else(|_| agent::agent())
}

/// Bring a stale working copy up to date without losing anything: upstream's `jj workspace
/// update-stale` (which snapshots at the stale operation first), then the changes that were not
/// yet snapshotted are re-applied on top of the fresh working-copy commit (upstream leaves them
/// in a divergent copy of the commit and resets the files).
pub(crate) async fn recover_stale(ui: &mut Ui, helper: &CommandHelper) -> Result<(), CommandError> {
    use jj_lib::merge::Merge;
    use jj_lib::merged_tree::MergedTree;
    let t0 = Instant::now();
    // 1. What the files look like now, and the commit they were checked out from.
    let mut workspace = helper.load_workspace()?;
    let ws_name = workspace.workspace_name().to_owned();
    let stale_op_id = workspace.working_copy().operation_id().clone();
    let loader = workspace.repo_loader().clone();
    let old_wc: Option<jj_lib::commit::Commit> = match loader.load_operation(&stale_op_id).await {
        Ok(op) => {
            let old_repo = loader.load_at(&op).await?;
            match old_repo.view().get_wc_commit_id(&ws_name) {
                Some(id) => Some(old_repo.store().get_commit_async(id).await?),
                None => None,
            }
        }
        Err(_) => None,
    };
    let mut files_tree: Option<MergedTree> = None;
    if old_wc.is_some() {
        let wch = helper.workspace_helper_no_snapshot(ui).await?;
        let matcher = wch.env().auto_tracking_matcher(ui)?;
        let options = wch.snapshot_options_with_start_tracking_matcher(matcher.as_ref())?;
        let mut locked = workspace
            .start_working_copy_mutation()
            .await
            .map_err(|e| internal_error_with_message("Failed to lock the working copy", e))?;
        let (tree, _stats) = locked
            .locked_wc()
            .snapshot(&options)
            .await
            .map_err(|e| internal_error_with_message("Failed to snapshot the stale working copy", e))?;
        drop(locked); // not finished: the working copy's state is unchanged
        files_tree = Some(tree);
    }
    drop(workspace);
    // 2. Upstream's recovery.
    let (mut wch, _stats) = helper.recover_stale_working_copy(ui).await?;
    let fresh = wch.get_wc_commit().await?.ok_or_else(|| user_error("the workspace has no working-copy commit"))?;
    let mut kept = 0usize;
    // 3. Re-apply the unsnapshotted changes: fresh + (files - old).
    if let (Some(old), Some(files)) = (&old_wc, &files_tree) {
        if files.tree_ids() != old.tree().tree_ids() {
            let merged = MergedTree::merge(Merge::from_vec(vec![
                (fresh.tree(), "fresh working-copy commit".to_string()),
                (old.tree(), "stale working-copy commit".to_string()),
                (files.clone(), "working-copy files".to_string()),
            ]))
            .await?;
            {
                let mut d = old.tree().diff(files, &jj_lib::matchers::EverythingMatcher);
                use futures::StreamExt as _;
                while d.next().await.is_some() {
                    kept += 1;
                }
            }
            if merged.tree_ids() != fresh.tree().tree_ids() {
                let repo = wch.repo().clone();
                let mut tx = wch.start_transaction();
                // The snapshot upstream took at the stale operation became a divergent copy of the
                // old commit holding exactly these files: they move into the fresh commit.
                if let Ok(Some(targets)) = repo.resolve_change_id(old.change_id()).await {
                    for id in targets.visible_with_offsets().map(|(_, id)| id.clone()).collect::<Vec<_>>() {
                        if &id == fresh.id() {
                            continue;
                        }
                        let c = repo.store().get_commit_async(&id).await?;
                        if c.tree().tree_ids() == files.tree_ids() && c.change_id() == old.change_id() {
                            tx.repo_mut().record_abandoned_commit(&c);
                        }
                    }
                }
                tx.repo_mut().rewrite_commit(&fresh).await.set_tree(merged).write().await?;
                tx.repo_mut().rebase_descendants().await?;
                tx.finish(ui, "keep working-copy changes after updating a stale working copy").await?;
            }
        }
    }
    writeln!(
        ui.status(),
        "Note: the working copy was stale (its commit was rewritten by another workspace or agent); updated it automatically{}.",
        if kept > 0 { format!(", keeping {kept} unsnapshotted changed path(s)") } else { String::new() }
    )?;
    agent::set_stale_recovered(serde_json::json!({
        "workspace": ws_name.as_str(),
        "stale_operation": stale_op_id.hex(),
        "kept_unsnapshotted_paths": kept,
        "ms": t0.elapsed().as_millis() as u64,
    }));
    Ok(())
}

/// Reflink (macOS): the maintenance daemon's settings (`aivs.auto.*`, `aivs.dedup.*`, maint.rs).
#[cfg(target_os = "macos")]
pub(crate) fn maint_config(helper: &CommandHelper, loc: &Loc) -> crate::maint::Config {
    let s = helper.settings();
    let quiet = s
        .get::<f64>("aivs.dedup.quiet-period")
        .ok()
        .or_else(|| s.get_int("aivs.dedup.quiet-period").ok().map(|v| v as f64))
        .filter(|q| *q >= 0.0 && q.is_finite())
        .map_or(crate::dedup::DEFAULT_QUIET, std::time::Duration::from_secs_f64);
    let min_size = s
        .get_string("aivs.dedup.min-size")
        .ok()
        .and_then(|m| oplog::parse_size(&m))
        .or_else(|| s.get_int("aivs.dedup.min-size").ok().map(|v| v.max(1) as u64))
        .unwrap_or(crate::dedup::DEFAULT_MIN_SIZE)
        .max(1);
    let rescan = s.get_int("aivs.auto.rescan-interval").ok().map_or(3600, |v| v.max(60) as u64);
    let grace = dedup_grace(s);
    crate::maint::Config {
        dedup: s.get_bool("aivs.auto.dedup").unwrap_or(true),
        warm: loc.cargo.reuse && s.get_bool("aivs.auto.warm").unwrap_or(true),
        quiet,
        min_size,
        rescan: std::time::Duration::from_secs(rescan),
        grace,
        disabled: false,
    }
}

/// What the daemon does now: nothing with `aivs.enabled = false` (the next command stops it).
#[cfg(target_os = "macos")]
pub(crate) fn maint_config_now(helper: &CommandHelper, loc: &Loc) -> crate::maint::Config {
    let mut c = maint_config(helper, loc);
    if !enabled(helper) {
        c.dedup = false;
        c.warm = false;
        c.disabled = true;
    }
    c
}

/// `aivs.dedup.grace` (seconds), else 600.
#[cfg(target_os = "macos")]
fn dedup_grace(s: &jj_lib::settings::UserSettings) -> std::time::Duration {
    s.get::<f64>("aivs.dedup.grace")
        .ok()
        .or_else(|| s.get_int("aivs.dedup.grace").ok().map(|v| v as f64))
        .filter(|q| *q >= 0.0 && q.is_finite())
        .map_or(crate::quarantine::DEFAULT_GRACE, std::time::Duration::from_secs_f64)
}

/// After any command in a reflink repository: make sure its maintenance daemon runs (or is
/// stopped, if `aivs.auto.*` turned it off or `aivs.enabled` is false). Costs one `flock`
/// attempt when it runs. Repositories `jj aivs init` never set up (no `aivs.backend`) are not
/// looked at.
fn auto_maint(ui: &Ui, helper: &CommandHelper) {
    if helper.settings().get_string("aivs.backend").ok().as_deref() != Some("reflink") {
        return;
    }
    // `jj config set` (also run by `jj aivs init` while it sets the repository up; its settings
    // here are those from before the change).
    if helper.matches().subcommand_name() == Some("config") {
        return;
    }
    if let Ok(loc) = loc(helper, &LocArgs::default()) {
        if enabled(helper) {
            ensure_maint(ui, helper, &loc);
        } else {
            stop_maint(helper, &loc);
        }
    }
}

/// `aivs.enabled = false`: stop the daemon if one runs (nothing is started).
fn stop_maint(helper: &CommandHelper, loc: &Loc) {
    #[cfg(target_os = "macos")]
    {
        if loc.backend != ops::Backend::Reflink || !crate::maint::running(&loc.home) {
            return;
        }
        let _ = helper;
        let _ = crate::maint::stop(&loc.home);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (helper, loc);
}

/// Start (or restart, or stop) the maintenance daemon for `loc` as the settings say. Failures are
/// warnings: they never fail the command.
pub(crate) fn ensure_maint(ui: &Ui, helper: &CommandHelper, loc: &Loc) {
    #[cfg(target_os = "macos")]
    {
        if loc.backend != ops::Backend::Reflink {
            return;
        }
        let Some(repo) = repo_path(helper) else { return };
        let checkout = checkout_of(helper);
        let cfg = maint_config(helper, loc);
        let p = crate::maint::Paths { home: &loc.home, mnt: &loc.mnt, repo: &repo, checkout: checkout.as_deref() };
        match crate::maint::ensure(&p, &cfg) {
            Ok(crate::maint::Ensured::Started(pid) | crate::maint::Ensured::Restarted(pid)) if !agent::agent() => {
                let what: Vec<&str> = [(cfg.dedup, "dedup"), (cfg.warm, "warm")].iter().filter(|x| x.0).map(|x| x.1).collect();
                let _ = writeln!(
                    ui.status(),
                    "Started the aivs maintenance daemon (pid {pid}: {}, background priority; log {})",
                    what.join(" + "),
                    loc.home.join(crate::maint::LOG).display()
                );
            }
            Ok(_) => {}
            Err(e) => {
                let _ = writeln!(ui.warning_default(), "aivs maintenance daemon: {e:#}");
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (ui, helper, loc);
}

/// Size policy of the operation log (`aivs.op-log.*`, see oplog.rs).
fn op_log_policy(helper: &CommandHelper) -> oplog::Policy {
    let s = helper.settings();
    let mut p = oplog::Policy::default();
    if let Ok(v) = s.get_int("aivs.op-log.max-size") {
        p.max_size = v.max(0) as u64;
    } else if let Some(v) = s.get_string("aivs.op-log.max-size").ok().and_then(|v| oplog::parse_size(&v)) {
        p.max_size = v;
    }
    if let Ok(v) = s.get_int("aivs.op-log.min-ops") {
        p.min_ops = v.max(1) as usize;
    }
    if let Ok(v) = s.get_int("aivs.op-log.gc-grace") {
        p.grace = std::time::Duration::from_secs(v.max(0) as u64);
    }
    p
}

/// After every successful command in an aivs repo: bound the operation log (cheap when there is
/// nothing to do: reads the operations created since the previous command).
async fn auto_prune(ui: &mut Ui, helper: &CommandHelper) {
    let g = helper.global_args();
    if g.ignore_working_copy || g.at_operation.is_some() || g.no_integrate_operation {
        return;
    }
    let policy = op_log_policy(helper);
    if policy.max_size == 0 {
        return;
    }
    let Ok(ws) = helper.load_workspace() else { return };
    match oplog::maybe_prune(ws.repo_loader(), ws.repo_path(), &policy).await {
        Ok(Some(st)) => {
            let _ = writeln!(
                ui.status(),
                "Pruned the operation log to its newest {} operations ({} KiB of views; aivs.op-log.max-size) and remapped {} workspaces ({} operations pinned for them) in {} ms",
                st.kept,
                st.kept_bytes >> 10,
                st.workspaces_remapped,
                st.pinned,
                st.ms
            );
        }
        Ok(None) => {}
        Err(e) => {
            let _ = writeln!(ui.warning_default(), "Operation log not pruned: {e:#}");
        }
    }
}

async fn dispatch(ui: &mut Ui, helper: &CommandHelper, old: Option<BoxedAsyncCliDispatch<'_>>) -> Result<(), CommandError> {
    if agent::json() {
        if let Some(r) = Box::pin(jsonout::dispatch_json(ui, helper)).await {
            return r;
        }
        if !jsonout::has_own_json(helper.matches()) {
            return Box::pin(jsonout::generic(ui, helper, old)).await;
        }
    }
    match helper.matches().subcommand() {
        Some(("workspace", m)) => match m.subcommand() {
            Some(("add", am)) => {
                let wants = am.get_one::<String>("aivs_base").is_some() || am.get_one::<String>("aivs_from").is_some();
                if !am.get_flag("aivs_plain") && (enabled(helper) || wants) {
                    if !enabled(helper) {
                        return Err(user_error("aivs is not enabled for this repository").hinted("Run `jj aivs init` first."));
                    }
                    return workspace_add(ui, helper, am).await;
                }
            }
            Some(("run", rm)) => {
                let a = RunArgs::from_arg_matches(rm).map_err(|e| user_error(e.to_string()))?;
                return workspace_run(ui, helper, a).await;
            }
            Some(("shell", rm)) => {
                let a = ShellArgs::from_arg_matches(rm).map_err(|e| user_error(e.to_string()))?;
                return workspace_run(ui, helper, a.into()).await;
            }
            // By aivs's records (the working copy's `aivs.json` under `<mnt>`), not by
            // `aivs.enabled`: a workspace aivs made is released also after aivs was disabled.
            Some(("forget", fm)) if set_up(helper) => return workspace_forget(ui, helper, fm, old).await,
            Some(("remove", rm)) if set_up(helper) => return workspace_remove(ui, helper, rm, old).await,
            Some(("list", lm)) if lm.get_flag("aivs_list") => return workspace_list_aivs(ui, helper).await,
            _ => {}
        },
        Some(("status", _)) if overlap::warning_enabled(helper) => {
            fallback(ui, helper, old).await?;
            overlap::status_warning(ui, helper).await;
            return Ok(());
        }
        _ => {}
    }
    fallback(ui, helper, old).await
}

/// Upstream's `builtin_log()` (jj-cli 0.48 config/revsets.toml) minus other workspaces' working-copy
/// commits that are still empty, undescribed leaves (agents that haven't done anything yet).
pub const BUILTIN_LOG_AIVS: &str = "(present(@) | ancestors(immutable_heads().., 2) | trunk()) ~ ((working_copies() ~ present(@)) & empty() & description(exact:\"\") & visible_heads())";

// ---------------------------------------------------------------- jj workspace add

async fn workspace_add(ui: &mut Ui, helper: &CommandHelper, am: &ArgMatches) -> Result<(), CommandError> {
    if helper.global_args().ignore_working_copy || helper.global_args().no_integrate_operation {
        return Err(user_error("This command must be able to update the working copy."));
    }
    if let Some(&count) = am.get_one::<u32>("aivs_count") {
        return workspace_add_batch(ui, helper, am, count).await;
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
    let started = loc.ensure_ready().map_err(ae)?;
    let old_wc = current_workspace_for_add(ui, helper).await?;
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
        vec![default_parent(&repo, &loc, &base_name, &base_commit_id).await]
    } else {
        old_wc.resolve_some_revsets(ui, &revisions).await?.into_iter().collect()
    };
    let parents = try_join_all(parent_ids.iter().map(|id| repo.store().get_commit_async(id))).await?;

    // The aivs workspace: O(1), the base's files are visible immediately
    let t_ws = Instant::now();
    loc.new_ws(&aname, &base_name).map_err(ae)?;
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
        match loc.worktree_index(&base_name, &gb.git_repo(), &rev, &aname) {
            Ok((p, st)) => {
                if st.generated && loc.backend == ops::Backend::Fuse {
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
                loc.drop_worktree_index(git_index.as_deref());
                let _ = loc.rm_ws(&aname);
                ae(e.context("create the git worktree"))
            })?;
        }
    }
    let t_git = t_git.elapsed();

    let t_jj = Instant::now();
    *wc::PENDING.lock().unwrap() = Some(wc::Pending {
        template_tree_state: template,
        meta: loc.meta(&aname, &base_name),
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
            let _ = loc.rm_ws(&aname);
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
        let r = gitwt::create(gb.git_repo_path(), &wsdir, &aname, &parent_ids_first.hex(), git_index.as_deref());
        loc.drop_worktree_index(git_index.as_deref());
        r.map_err(|e| ae(e.context("create the git worktree")))?;
    }
    loc.drop_worktree_index(git_index.as_deref());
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

/// The current workspace, snapshotted as before any jj command, but without the warnings about files
/// the snapshot left out ("Refused to snapshot some files", with a hint to change the config): they
/// are in the current checkout, and next to "Created aivs workspace" they read as a problem of the
/// new one. The next `jj st` in the checkout shows them.
async fn current_workspace_for_add(ui: &Ui, helper: &CommandHelper) -> Result<WorkspaceCommandHelper, CommandError> {
    Ok(helper.workspace_helper_with_stats(ui).await?.0)
}

/// Where a new workspace of base `base` starts without `-r`: the base's commit, or, for a base
/// imported from a working-copy commit with changes, that commit's parent (base.rs `fork_path`),
/// so the main checkout's uncommitted changes don't flow into the workspaces.
async fn default_parent(repo: &std::sync::Arc<jj_lib::repo::ReadonlyRepo>, loc: &Loc, base: &str, base_commit: &CommitId) -> CommitId {
    if let Some(id) = base::read_fork(&loc.home, base).and_then(|f| CommitId::try_from_hex(&f)) {
        if repo.store().get_commit_async(&id).await.is_ok() {
            return id;
        }
    }
    base_commit.clone()
}

/// `jj workspace add PREFIX --count N [--start K]`: N aivs workspaces PREFIX<K>.. in one jj
/// operation (one view, instead of two per workspace), each on a new empty commit on the base.
async fn workspace_add_batch(ui: &mut Ui, helper: &CommandHelper, am: &ArgMatches, count: u32) -> Result<(), CommandError> {
    let t0 = Instant::now();
    let loc = loc(helper, &LocArgs::default())?;
    let prefix: String = match am.try_get_one::<WorkspaceNameBuf>("name").ok().flatten() {
        Some(n) => n.as_str().to_string(),
        None => am.get_one::<String>("destination").cloned().unwrap_or_default(),
    };
    if prefix.contains('/') {
        return Err(user_error("With --count, DESTINATION is a name prefix, not a path"));
    }
    let revs_given = am.try_get_many::<RevisionArg>("revisions").ok().flatten().is_some_and(|mut v| v.next().is_some());
    if revs_given {
        return Err(user_error("--count creates the workspaces on the base commit; -r is not supported with --count"));
    }
    if am.value_source("sparse_patterns") == Some(clap::parser::ValueSource::CommandLine) {
        return Err(user_error("--sparse-patterns is not supported for aivs workspaces (they inherit the base's)"));
    }
    let start = am.get_one::<u32>("aivs_start").copied().unwrap_or(1);
    let names: Vec<String> = (start..start.saturating_add(count)).map(|i| format!("{prefix}{i}")).collect();
    if let Some(bad) = names.iter().find(|n| !ops::valid_ws_name(n, &loc.stable_name)) {
        return Err(user_error(format!("Invalid aivs workspace name {bad:?}")));
    }
    let started = loc.ensure_ready().map_err(ae)?;
    let mut old_wc = current_workspace_for_add(ui, helper).await?;
    let repo = old_wc.repo().clone();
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
    for n in &names {
        let wn: WorkspaceNameBuf = n.as_str().into();
        if repo.view().get_wc_commit_id(&wn).is_some() {
            return Err(user_error(format!("Workspace named '{}' already exists", wn.as_symbol())));
        }
        if loc.mnt.join(n).exists() {
            return Err(user_error(format!("{} already exists", loc.mnt.join(n).display())));
        }
    }
    let base_name = if let Some(from) = am.get_one::<String>("aivs_from") {
        snapshot_jj_ws(ui, helper, &loc, from, None).await?
    } else {
        am.get_one::<String>("aivs_base")
            .cloned()
            .or_else(|| helper.settings().get_string("aivs.default-base").ok())
            .unwrap_or_else(|| "main".into())
    };
    let bh = base::read_header(&loc.home, &base_name)
        .map_err(|e| user_error(format!("No aivs base '{base_name}' in {}: {e}", loc.home.display())))?;
    let rev = bh.jj_rev.clone().ok_or_else(|| user_error(format!("Base '{base_name}' was not imported from a jj workspace")))?;
    let template = base::tree_state_path(&loc.home, &base_name);
    if !template.exists() {
        return Err(user_error(format!("Base '{base_name}' has no jj tree_state ({})", template.display())));
    }
    let base_commit_id = CommitId::try_from_hex(&rev).ok_or_else(|| user_error(format!("bad commit id {rev}")))?;
    let base_commit = repo
        .store()
        .get_commit_async(&base_commit_id)
        .await
        .map_err(|e| user_error(format!("The commit of base '{base_name}' ({rev}) is not in this repository: {e}")))?;

    // aivs workspaces (O(1) each); undone if anything below fails before the jj operation.
    let t_ws = Instant::now();
    let mut created: Vec<String> = vec![];
    let undo = |created: &[String]| {
        for n in created {
            let _ = loc.rm_ws(n);
        }
    };
    for n in &names {
        if let Err(e) = loc.new_ws(n, &base_name) {
            undo(&created);
            return Err(ae(e));
        }
        created.push(n.clone());
    }
    let t_ws = t_ws.elapsed();
    let t_git0 = Instant::now();
    let mut git_index: Option<PathBuf> = None;
    if let Some(gb) = git_backend.as_ref().filter(|_| loc.backend == ops::Backend::Fuse) {
        match loc.worktree_index(&base_name, &gb.git_repo(), &rev, &names[0]) {
            Ok((p, _)) => git_index = Some(p),
            Err(e) => writeln!(ui.warning_default(), "Could not prepare the base's git index ({e:#}); git will rebuild it")?,
        }
    }
    let t_git0 = t_git0.elapsed();

    // jj working copies, all at the current operation; checked out after the one transaction.
    let t_jj = Instant::now();
    let repo_dir = std::fs::canonicalize(old_wc.repo_path())?;
    let mut workspaces: Vec<Workspace> = Vec::with_capacity(names.len());
    let init_one = |n: &str| -> Result<Workspace, CommandError> {
        let wsdir = loc.mnt.join(n);
        let jj_dir = wsdir.join(".jj");
        std::fs::create_dir(&jj_dir)?;
        std::fs::write(jj_dir.join("repo"), repo_dir.as_os_str().as_encoded_bytes())?;
        let state = jj_dir.join("working_copy");
        std::fs::create_dir(&state)?;
        *wc::PENDING.lock().unwrap() = Some(wc::Pending {
            template_tree_state: template.clone(),
            meta: loc.meta(n, &base_name),
        });
        let wcopy = jj_lib::working_copy::WorkingCopyFactory::init_working_copy(
            &wc::AivsWorkingCopyFactory,
            repo.store().clone(),
            wsdir.clone(),
            state.clone(),
            repo.op_id().clone(),
            n.into(),
            repo.settings(),
        );
        wc::PENDING.lock().unwrap().take();
        let wcopy = wcopy.map_err(|e| internal_error_with_message("Failed to initialize the working copy", e))?;
        std::fs::write(state.join("type"), wcopy.name())?;
        let w = Workspace::new(&wsdir, repo_dir.clone(), wcopy, repo.loader().clone())
            .map_err(|e| internal_error_with_message("Failed to load the new workspace", e))?;
        Ok(w)
    };
    for n in &names {
        match init_one(n) {
            Ok(w) => workspaces.push(w),
            Err(e) => {
                let ns: Vec<&WorkspaceName> = workspaces.iter().map(|w| w.workspace_name()).collect();
                let _ = repo.loader().workspace_store().forget(&ns);
                undo(&created);
                return Err(e);
            }
        }
    }
    // Register them all at once (upstream's `add` rewrites the whole store per workspace).
    let entries: Vec<(String, PathBuf)> =
        workspaces.iter().map(|w| (w.workspace_name().as_str().to_string(), w.workspace_root().to_path_buf())).collect();
    let registered = oplog::add_workspaces(old_wc.repo_path(), &entries).map_err(ae).and_then(|done| {
        if !done {
            for w in &workspaces {
                repo.loader()
                    .workspace_store()
                    .add(w.workspace_name(), w.workspace_root())
                    .map_err(|e| internal_error_with_message("Failed to register the workspace", e))?;
            }
        }
        Ok(())
    });
    if let Err(e) = registered {
        let ns: Vec<&WorkspaceName> = workspaces.iter().map(|w| w.workspace_name()).collect();
        let _ = repo.loader().workspace_store().forget(&ns);
        undo(&created);
        return Err(e);
    }
    let paragraphs: Vec<String> =
        am.try_get_many::<String>("message_paragraphs").ok().flatten().map(|v| v.cloned().collect()).unwrap_or_default();
    let description = join_message_paragraphs(&paragraphs);
    let mut tx = old_wc.start_transaction();
    let fork_id = default_parent(&repo, &loc, &base_name, &base_commit_id).await;
    let parent_commit = if fork_id == base_commit_id { base_commit.clone() } else { repo.store().get_commit_async(&fork_id).await? };
    let tree = parent_commit.tree();
    let head_rev = fork_id.hex();
    let mut commits = Vec::with_capacity(names.len());
    for n in &names {
        let wn: WorkspaceNameBuf = n.as_str().into();
        let mut builder = tx.repo_mut().new_commit(vec![fork_id.clone()], tree.clone()).detach();
        if !description.is_empty() {
            builder.set_description(&description);
            let d = add_trailers(ui, &tx, &builder).await?;
            builder.set_description(d);
        }
        let c = builder.write(tx.repo_mut()).await?;
        tx.repo_mut().edit(wn.clone(), &c).await?;
        if git_backend.is_some() {
            tx.repo_mut().set_git_head_target(&wn, RefTarget::normal(fork_id.clone()));
        }
        commits.push(c);
    }
    let (first, last) = (names.first().unwrap(), names.last().unwrap());
    tx.finish(ui, format!("add {} aivs workspaces {first}..{last}", names.len())).await?;
    let op_id = old_wc.repo().op_id().clone();
    for (w, c) in workspaces.iter_mut().zip(&commits) {
        w.check_out(op_id.clone(), None, c)
            .await
            .map_err(|e| internal_error_with_message(format!("Failed to check out {}", w.workspace_name().as_symbol()), e))?;
    }
    let t_jj = t_jj.elapsed();
    let t_git = Instant::now();
    if let Some(gb) = &git_backend {
        for n in &names {
            let wsdir = loc.mnt.join(n);
            if loc.backend == ops::Backend::Reflink {
                // Per clone (own inodes and ctimes), see Loc::worktree_index.
                // After the checkout: the files are the parent's (`@-` of a dirty base).
                let own = match loc.worktree_index(&base_name, &gb.git_repo(), &head_rev, n) {
                    Ok((p, _)) => Some(p),
                    Err(e) => {
                        writeln!(ui.warning_default(), "Could not prepare the git index of {n} ({e:#}); git will rebuild it")?;
                        None
                    }
                };
                let r = gitwt::create(gb.git_repo_path(), &wsdir, n, &head_rev, own.as_deref());
                loc.drop_worktree_index(own.as_deref());
                r.map_err(|e| ae(e.context("create the git worktree")))?;
            } else {
                gitwt::create(gb.git_repo_path(), &wsdir, n, &rev, git_index.as_deref()).map_err(|e| ae(e.context("create the git worktree")))?;
            }
            std::fs::write(wsdir.join(".jj/.gitignore"), "/*\n")?;
        }
    }
    let t_git = t_git.elapsed() + t_git0;
    writeln!(
        ui.status(),
        "Created {} aivs workspaces {first}..{last} in {} from base {base_name} in {:.0?} (aivs {:.1?}, jj {:.0?}{}{})",
        names.len(),
        loc.mnt.display(),
        t0.elapsed(),
        t_ws,
        t_jj,
        if git_backend.is_some() { format!(", git {:.1?}", t_git) } else { String::new() },
        if started { ", daemon started" } else { "" },
    )?;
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
    loc.snapshot(from, &bname, Some(ops::JjMeta { rev, tree_state })).map_err(ae)?;
    if base_name.is_none() {
        ops::set_base_auto(&loc.home, &bname).map_err(ae)?;
    }
    Ok(bname)
}

/// Snapshot the jj working copy at `path` (any workspace of any repo); returns its working-copy
/// commit and tree_state path (now up to date).
pub(crate) async fn snapshot_workspace_at(ui: &mut Ui, helper: &CommandHelper, path: &Path, for_base: bool) -> Result<(String, PathBuf), CommandError> {
    let ws = helper.load_workspace_at(path, helper.settings())?;
    let repo = ws.repo_loader().load_at_head(Some(ws.workspace_name())).await?;
    let mut h: WorkspaceCommandHelper = helper.for_workable_repo(ui, ws, repo)?;
    h.maybe_snapshot(ui).await?;
    let id = h.get_wc_commit_id().ok_or_else(|| user_error("workspace has no working-copy commit"))?.clone();
    let rev = if for_base { base_commit_for(ui, h.repo(), &id).await?.0 } else { id.hex() };
    Ok((rev, h.workspace_root().join(".jj/working_copy/tree_state")))
}

/// The commit a base of working-copy commit `id` is recorded at: its parent when `@` has no
/// changes (same tree), so new workspaces don't build on another workspace's mutable `@`.
async fn base_commit_for(ui: &Ui, repo: &std::sync::Arc<jj_lib::repo::ReadonlyRepo>, id: &CommitId) -> Result<(String, Option<String>), CommandError> {
    let c = repo.store().get_commit_async(id).await?;
    if let [p] = c.parent_ids() {
        let pc = repo.store().get_commit_async(p).await?;
        if pc.tree_ids() == c.tree_ids() {
            return Ok((p.hex(), None));
        }
        writeln!(
            ui.warning_default(),
            "The working-copy commit {} has uncommitted changes; new workspaces start from its parent {} \
             (they don't get these changes; `jj workspace add -r {}` starts one on top of them).",
            &id.hex()[..12],
            &p.hex()[..12],
            &id.hex()[..12]
        )?;
        return Ok((id.hex(), Some(p.hex())));
    }
    writeln!(
        ui.warning_default(),
        "The working-copy commit {} has changes and is a merge; new workspaces will be created on top of it.",
        &id.hex()[..12]
    )?;
    writeln!(ui.hint_default(), "Commit them first (`jj commit`) to start workspaces from an immutable point.")?;
    Ok((id.hex(), None))
}

// ---------------------------------------------------------------- run / shell

async fn workspace_run(ui: &mut Ui, helper: &CommandHelper, a: RunArgs) -> Result<(), CommandError> {
    let loc = loc(helper, &a.loc)?;
    let mode = a.mode.clone().or_else(|| std::env::var("AIVS_RUN_MODE").ok()).unwrap_or_else(|| "auto".into());
    let aivs_dir = loc.mnt.join(&a.name);
    let fuse = loc.backend == ops::Backend::Fuse;
    if fuse && !ops::is_mounted(&loc.mnt) && enabled(helper) {
        loc.ensure_ready().map_err(ae)?;
    }
    if fuse && ops::is_mounted(&loc.mnt) && aivs_dir.is_dir() {
        ui.finalize_pager();
        agent::restore_env_for_exec();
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
    agent::restore_child_env(&mut c);
    Err(user_error(format!("exec {}: {}", cmdv[0], c.exec())))
}

// ---------------------------------------------------------------- forget / remove / list

fn names_arg(m: &ArgMatches) -> Vec<WorkspaceNameBuf> {
    m.try_get_many::<WorkspaceNameBuf>("workspaces").ok().flatten().map(|v| v.cloned().collect()).unwrap_or_default()
}

/// The aivs location for `forget`/`remove`. With aivs disabled, a setting it can't use (e.g. the
/// FUSE backend in a build without it) means: upstream's command, as before.
fn forget_loc(helper: &CommandHelper) -> Result<Option<Loc>, CommandError> {
    match loc(helper, &LocArgs::default()) {
        Ok(l) => Ok(Some(l)),
        Err(_) if !enabled(helper) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn workspace_forget(ui: &mut Ui, helper: &CommandHelper, fm: &ArgMatches, old: Option<BoxedAsyncCliDispatch<'_>>) -> Result<(), CommandError> {
    let Some(loc) = forget_loc(helper)? else { return fallback(ui, helper, old).await };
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
        loc.ensure_ready().map_err(ae)?;
    }
    let aivs: Vec<(String, Option<PathBuf>)> = aivs.into_iter().map(|a| { let g = gitwt::admin_of(&loc.mnt.join(&a)); (a, g) }).collect();
    fallback(ui, helper, old).await?;
    for (a, g) in aivs {
        release(ui, &loc, &a, g)?;
    }
    Ok(())
}

async fn workspace_remove(ui: &mut Ui, helper: &CommandHelper, rm: &ArgMatches, old: Option<BoxedAsyncCliDispatch<'_>>) -> Result<(), CommandError> {
    let Some(loc) = forget_loc(helper)? else { return fallback(ui, helper, old).await };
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
        return fallback(ui, helper, old).await;
    }
    if targets.len() != names.len() {
        return Err(user_error("Remove aivs workspaces and regular workspaces in separate commands"));
    }
    if targets.iter().any(|(n, _)| AsRef::<WorkspaceName>::as_ref(n) == wsc.workspace_name()) {
        return Err(user_error("Cannot remove the current workspace; run this from another workspace"));
    }
    loc.ensure_ready().map_err(ae)?;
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
    #[cfg(target_os = "macos")]
    let m = Some(maint_config_now(helper, &loc));
    #[cfg(not(target_os = "macos"))]
    let m: Option<MaintCfg> = None;
    print_status(ui, &loc, wsc.as_ref(), m.as_ref())
}

#[cfg(target_os = "macos")]
type MaintCfg = crate::maint::Config;
#[cfg(not(target_os = "macos"))]
type MaintCfg = ();

fn print_status(ui: &mut Ui, loc: &Loc, wsc: Option<&WorkspaceCommandHelper>, maint: Option<&MaintCfg>) -> Result<(), CommandError> {
    #[cfg(not(target_os = "macos"))]
    let _ = maint;
    let mut out = ui.stdout();
    writeln!(out, "home:   {}", loc.home.display())?;
    if loc.backend == ops::Backend::Reflink {
        writeln!(out, "backend: reflink; workspaces in {}", loc.mnt.display())?;
        #[cfg(target_os = "macos")]
        if let Some(c) = maint {
            writeln!(out, "daemon: {}", crate::maint::describe(&loc.home, c))?;
        }
        #[cfg(target_os = "macos")]
        if let Some(d) = crate::quarantine::describe(&loc.home) {
            writeln!(out, "dedup quarantine: {d}")?;
        }
    }
    let (mounted, daemon) = match loc.backend {
        ops::Backend::Fuse => (ops::is_mounted(&loc.mnt), ctl::ping(&loc.home)),
        ops::Backend::Reflink => (false, None),
    };
    if loc.backend == ops::Backend::Fuse {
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
    }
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

/// `jj aivs verify` for the reflink backend: every base has its files and tree_state, every
/// workspace header its directory and base.
fn reflink_verify(ui: &mut Ui, loc: &Loc) -> Result<(), CommandError> {
    let mut bad = vec![];
    let bases = base::list_bases(&loc.home).unwrap_or_default();
    for b in &bases {
        if !ops::base_tree_dir(&loc.home, b).is_dir() {
            bad.push(format!("base {b}: no files at {}", ops::base_tree_dir(&loc.home, b).display()));
        }
        if !base::tree_state_path(&loc.home, b).is_file() {
            bad.push(format!("base {b}: no jj tree_state"));
        }
    }
    let wss = ws::list_ws_headers(&loc.home).unwrap_or_default();
    for w in &wss {
        if !loc.mnt.join(&w.name).is_dir() {
            bad.push(format!("workspace {}: no directory {}", w.name, loc.mnt.join(&w.name).display()));
        }
        if let Some(b) = &w.base {
            if !bases.contains(b) {
                bad.push(format!("workspace {}: base {b} is missing", w.name));
            }
        }
    }
    for l in &bad {
        writeln!(ui.warning_default(), "{l}")?;
    }
    writeln!(ui.stdout(), "reflink: {} bases, {} workspaces, {} problems", bases.len(), wss.len(), bad.len())?;
    if bad.is_empty() { Ok(()) } else { Err(user_error("verify found problems")) }
}

// ---------------------------------------------------------------- jj aivs ...

async fn aivs_command(ui: &mut Ui, helper: &CommandHelper, cmd: Top) -> Result<(), CommandError> {
    let cmd = match cmd {
        Top::Aivs(c) => c,
        Top::Land(a) => return Box::pin(land::cmd_land(ui, helper, a)).await,
    };
    match cmd {
        AivsCmd::Overlap(a) => return Box::pin(overlap::cmd_overlap(ui, helper, a)).await,
        AivsCmd::Land(a) => return Box::pin(land::cmd_land(ui, helper, a)).await,
        AivsCmd::Warm { base: b, tests, trust, cargo_args, loc: la } => {
            let loc = loc(helper, &la)?;
            warm_cmd(ui, helper, &loc, b, tests, trust, &cargo_args)?;
        }
        AivsCmd::Init { base: bname, consume, no_base, backend, warm, loc: la } => {
            let mut wsc = helper.workspace_helper(ui).await?;
            if wsc.working_copy().name() == wc::NAME {
                return Err(user_error("Run `jj aivs init` in a regular workspace (e.g. the main one)"));
            }
            let configured = helper.settings().get_string("aivs.backend").ok().and_then(|b| ops::Backend::parse(&b));
            // Where the reflink home would be (FUSE keeps `.jj/aivs`); on Linux `auto` is FUSE.
            let probe_backend = match (backend.as_str(), configured) {
                ("auto", Some(b)) => b,
                ("auto", None) if !cfg!(target_os = "macos") && ops::fuse_built() => ops::Backend::Fuse,
                ("auto", None) => ops::Backend::Reflink,
                (b, _) => ops::Backend::parse(b).unwrap(),
            };
            let explicit_home = la.home.is_some() || helper.settings().get_string("aivs.home").is_ok() || std::env::var_os("AIVS_HOME").is_some();
            let home = loc_for(helper, &la, probe_backend)?.home;
            let sibling_default = !explicit_home
                && probe_backend == ops::Backend::Reflink
                && repo_path(helper).and_then(|r| sibling_home(&r)).is_some_and(|s| s == home);
            let checkout_root = wsc.workspace_root().to_path_buf();
            if probe_backend == ops::Backend::Reflink {
                check_home_volume(&home, &checkout_root, explicit_home)?;
            } else {
                std::fs::create_dir_all(&home)?;
            }
            let backend = match (backend.as_str(), configured) {
                ("auto", Some(b)) => b,
                ("auto", None) if probe_backend == ops::Backend::Fuse => ops::Backend::Fuse,
                ("auto", None) => {
                    let reflink_ok = cfg!(target_os = "macos") && crate::reflink::probe(&home).is_ok();
                    if reflink_ok || !ops::fuse_built() { ops::Backend::Reflink } else { ops::Backend::Fuse }
                }
                (b, configured) => {
                    let b = ops::Backend::parse(b).unwrap();
                    if configured.is_some_and(|c| c != b) {
                        return Err(user_error(format!(
                            "aivs is already set up with the {} backend for this repo",
                            configured.unwrap().name()
                        )));
                    }
                    b
                }
            };
            if backend == ops::Backend::Fuse && sibling_default {
                let _ = std::fs::remove_dir(&home); // created for the probe; FUSE keeps `.jj/aivs`
            }
            if backend == ops::Backend::Reflink {
                crate::reflink::probe(&home).map_err(|e| {
                    user_error(format!("The filesystem of {} does not support reflinks ({e})", home.display()))
                        .hinted("Use `--backend fuse` (Linux, or macOS with macFUSE and a `--features macfuse` build).")
                })?;
            }
            let loc = loc_for(helper, &la, backend)?;
            std::fs::create_dir_all(&loc.home)?;
            if !no_base {
                if base::base_path(&loc.home, &bname).exists() {
                    writeln!(ui.status(), "Base {bname} already exists; not re-importing")?;
                } else {
                    let id = wsc.get_wc_commit_id().ok_or_else(|| user_error("no working-copy commit"))?.clone();
                    let (rev, fork) = base_commit_for(ui, wsc.repo(), &id).await?;
                    let root = wsc.workspace_root().to_path_buf();
                    let meta = ops::JjMeta { rev, tree_state: root.join(".jj/working_copy/tree_state") };
                    // The checkout `jj aivs init` runs in (never an aivs workspace): the user's own.
                    let owned = base::aivs_owned(&root, &[&loc.mnt, &loc.home]);
                    if let Some(why) = &owned {
                        writeln!(ui.warning_default(), "Base {bname} is untrusted: {why}")?;
                    }
                    loc.import(&bname, &root, consume, Some(meta), owned.is_none()).map_err(ae)?;
                    if let Some(f) = &fork {
                        std::fs::write(base::fork_path(&loc.home, &bname), format!("{f}\n"))?;
                    }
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
            set("aivs.backend", backend.name())?;
            // Default `jj log`: not every agent's untouched working-copy commit (see §10).
            set("revset-aliases.'builtin_log()'", BUILTIN_LOG_AIVS)?;
            if la.home.is_some() {
                set("aivs.home", &loc.home.to_string_lossy())?;
            } else if sibling_default && backend == ops::Backend::Reflink {
                // Relative to the repository (it may move): `<repo-parent>/<repo-name>.aivs`.
                set("aivs.home-layout", LAYOUT_SIBLING)?;
            }
            if backend == ops::Backend::Reflink {
                // Marks the directory as an aivs home (base.rs `aivs_owned`, the trust check).
                let _ = std::fs::write(loc.home.join(HOME_MARK), format!("aivs home of {}\n", checkout_root.display()));
            }
            if la.mnt.is_some() {
                set("aivs.mnt", &loc.mnt.to_string_lossy())?;
            }
            if bname != "main" {
                set("aivs.default-base", &bname)?;
            }
            loc.install_cargo_config();
            match backend {
                ops::Backend::Fuse => writeln!(ui.status(), "aivs enabled (fuse): home {}, mount {}", loc.home.display(), loc.mnt.display())?,
                ops::Backend::Reflink => writeln!(
                    ui.status(),
                    "aivs enabled (reflink): home {}, workspaces in {}",
                    loc.home.display(),
                    loc.mnt.display()
                )?,
            }
            if warm && !no_base {
                if backend == ops::Backend::Reflink {
                    warm_cmd(ui, helper, &loc, Some(bname.clone()), false, false, &[])?;
                } else {
                    writeln!(ui.warning_default(), "--warm applies to the reflink backend only")?;
                }
            }
            // Reflink: dedup and warm from now on, in the background (maint.rs).
            ensure_maint(ui, helper, &loc);
            writeln!(ui.hint_default(), "Create agent workspaces with `jj workspace add <name>`.")?;
        }
        AivsCmd::Import { base: bname, dir, consume, no_jj, trust, jj: _, loc: la } => {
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
            // Trusted only on request (`--trust`), and never for a directory in an aivs workspace
            // or home (compared by device and inode: aliases don't hide it).
            let owned = base::aivs_owned(&dir, &[&loc.mnt, &loc.home]);
            if let (true, Some(why)) = (trust, &owned) {
                return Err(user_error(format!("Not trusting {}: {why}", dir.display()))
                    .hinted("Agents write aivs workspaces: a base made from one is never trusted. Import it without --trust."));
            }
            let trusted = trust && owned.is_none();
            loc.import(&bname, &dir, consume, meta, trusted).map_err(ae)?;
            if !trusted {
                writeln!(
                    ui.status(),
                    "Base {bname} is untrusted: workspaces don't reuse its dependency builds{}",
                    if owned.is_some() { " (made from an aivs workspace)" } else { "; pass --trust if it is your own checkout" }
                )?;
            }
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
            loc.fuse_only("jj aivs mount")?;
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
            loc.fuse_only("jj aivs umount")?;
            ops::umount(&loc.mnt).map_err(ae)?;
            writeln!(ui.status(), "Unmounted {}", loc.mnt.display())?;
        }
        AivsCmd::Status { loc: la } => {
            let loc = loc(helper, &la)?;
            let wsc = helper.workspace_helper_no_snapshot(ui).await.ok();
            #[cfg(target_os = "macos")]
            let m = Some(maint_config_now(helper, &loc));
            #[cfg(not(target_os = "macos"))]
            let m: Option<MaintCfg> = None;
            print_status(ui, &loc, wsc.as_ref(), m.as_ref())?;
        }
        AivsCmd::New { ws: w, base: b, loc: la } => {
            let loc = loc(helper, &la)?;
            let t = loc.new_ws(&w, &b).map_err(ae)?;
            writeln!(ui.status(), "created {w} in {t:.1?}")?;
        }
        AivsCmd::Rm { ws: w, loc: la } => {
            let loc = loc(helper, &la)?;
            loc.rm_ws(&w).map_err(ae)?;
            writeln!(ui.status(), "removed {w}")?;
        }
        AivsCmd::Run(a) => return workspace_run(ui, helper, a).await,
        AivsCmd::Shell(a) => return workspace_run(ui, helper, a.into()).await,
        AivsCmd::Snapshot { ws: w, base: b, loc: la } => {
            let loc = loc(helper, &la)?;
            let t = Instant::now();
            if loc.mnt.join(&w).join(".jj/working_copy").is_dir() {
                snapshot_jj_ws(ui, helper, &loc, &w, Some(&b)).await?;
            } else {
                loc.snapshot(&w, &b, None).map_err(ae)?;
            }
            writeln!(ui.stdout(), "snapshot {w} -> base {b} in {:.1?}", t.elapsed())?;
        }
        AivsCmd::Gc { full, no_dedup, loc: la } => {
            let loc = loc(helper, &la)?;
            if loc.backend == ops::Backend::Reflink {
                writeln!(
                    ui.status(),
                    "Nothing to collect (reflink backend): removed workspaces and bases are deleted at once, \
                     and the filesystem frees blocks no other clone shares"
                )?;
                if !no_dedup {
                    let a = DedupArgs { loc: la, ..Default::default() };
                    return dedup_cmd(ui, helper, &loc, &a, true);
                }
                return Ok(());
            }
            let mnt = ops::is_mounted(&loc.mnt).then_some(loc.mnt.as_path());
            ops::gc(&loc.home, mnt, full).map_err(ae)?;
        }
        AivsCmd::OpPrune { max_size, min_ops, dry_run } => {
            let mut policy = op_log_policy(helper);
            if let Some(m) = max_size {
                policy.max_size = oplog::parse_size(&m).ok_or_else(|| user_error(format!("bad size {m:?}")))?;
            }
            if let Some(n) = min_ops {
                policy.min_ops = n.max(1);
            }
            if policy.max_size == 0 {
                return Err(user_error("max-size is 0 (pruning disabled)"));
            }
            let ws = helper.load_workspace()?;
            let st = oplog::prune(ws.repo_loader(), ws.repo_path(), &policy, dry_run).await.map_err(ae)?;
            writeln!(
                ui.status(),
                "{} the newest {} of {}+ operations ({} KiB of views), {} pinned; remapped {} workspaces, {} index links, {} ms",
                if dry_run { "Would keep" } else { "Kept" },
                st.kept,
                st.ops_walked,
                st.kept_bytes >> 10,
                st.pinned,
                st.workspaces_remapped,
                st.index_links,
                st.ms
            )?;
        }
        AivsCmd::Dedup(a) => {
            let loc = loc(helper, &a.loc)?;
            return dedup_cmd(ui, helper, &loc, &a, false);
        }
        AivsCmd::Verify { loc: la } => {
            let loc = loc(helper, &la)?;
            if loc.backend == ops::Backend::Reflink {
                return reflink_verify(ui, &loc);
            }
            if ops::is_mounted(&loc.mnt) {
                ops::flush(&loc.home, &loc.mnt).map_err(ae)?;
            }
            ops::verify(&loc.home, true, None).map_err(ae)?;
        }
        AivsCmd::Du { paths, loc: la } => {
            let loc = loc(helper, &la)?;
            if loc.backend == ops::Backend::Reflink {
                writeln!(
                    ui.status(),
                    "Not available for the reflink backend: clones share blocks invisibly to du; \
                     compare `df` before and after creating workspaces"
                )?;
                let _ = paths;
                return Ok(());
            }
            if ops::is_mounted(&loc.mnt) {
                ops::flush(&loc.home, &loc.mnt).map_err(ae)?;
            }
            ops::verify(&loc.home, false, paths.as_deref()).map_err(ae)?;
        }
        AivsCmd::Base(BaseCmd::List { loc: la }) => {
            let loc = loc(helper, &la)?;
            for b in base::list_bases(&loc.home).unwrap_or_default() {
                let h = base::read_header(&loc.home, &b).map_err(|e| user_error(e.to_string()))?;
                let warm = crate::cargowrap::warm_dir(&loc.home, &b).is_dir();
                writeln!(
                    ui.stdout(),
                    "{b}\tcommit {}\tfrom {}{}{}{}",
                    h.jj_rev.unwrap_or("-".into()),
                    h.source_dir,
                    if h.auto { "\tauto" } else { "" },
                    if h.trusted { "\ttrusted" } else { "" },
                    if warm { "\twarm" } else { "" }
                )?;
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

// ---------------------------------------------------------------- warm (reflink)

/// `jj aivs warm`: the trusted dependency builds of a base (cargowrap.rs `warm`).
fn warm_cmd(ui: &mut Ui, helper: &CommandHelper, loc: &Loc, base: Option<String>, tests: bool, trust: bool, cargo_args: &[String]) -> Result<(), CommandError> {
    if loc.backend != ops::Backend::Reflink {
        return Err(user_error("`jj aivs warm` applies to the reflink backend (FUSE workspaces share one stable path)"));
    }
    if !loc.cargo.reuse {
        return Err(user_error("Dependency reuse is off (aivs.cargo.reuse / aivs.cargo.remap-paths): nothing would use a warm base"));
    }
    let b = base.unwrap_or_else(|| helper.settings().get_string("aivs.default-base").unwrap_or_else(|_| "main".into()));
    let mut h = base::read_header(&loc.home, &b).map_err(|e| user_error(format!("No base {b}: {e}")))?;
    let tree = ops::base_tree_dir(&loc.home, &b);
    if !tree.is_dir() {
        return Err(user_error(format!("Base {b} has no files at {}", tree.display())));
    }
    if !h.trusted {
        if !trust {
            return Err(user_error(format!(
                "Base {b} is not trusted: it was not imported from your own checkout (a snapshot of an agent workspace, \
                 `workspace add --from`, or a base made by an older aivs)"
            ))
            .hinted(
                "Warming runs the base's build scripts and proc macros as you, and every workspace then reuses what it built. \
                 If you vouch for its files, run `jj aivs warm --trust`.",
            ));
        }
        h.trusted = true;
        base::write_header(&loc.home, &h)?;
        writeln!(ui.status(), "Base {b} is now trusted")?;
    }
    // The wrapper must see this repository's settings (e.g. an updated wrapper script) too.
    loc.install_cargo_config();
    let exe = std::env::current_exe().and_then(std::fs::canonicalize)?;
    writeln!(ui.status(), "Building base {b}'s dependencies (cargo build{}) through the aivs wrapper...", if tests { ", cargo test --no-run" } else { "" })?;
    let state = crate::cargowrap::WarmState {
        inputs: crate::cargowrap::warm_inputs(&loc.home, &b, &tree, None),
        tests,
        cargo_args: cargo_args.to_vec(),
    };
    let state = serde_json::to_string(&state).map_err(|e| user_error(e.to_string()))?;
    let w = crate::cargowrap::Warm {
        home: &loc.home,
        base: &b,
        tree: &tree,
        exe: &exe,
        tests,
        cargo_args,
        background: false,
        log: None,
        state: Some(&state),
    };
    let _lock = match crate::cargowrap::warm_lock(&loc.home, false)? {
        Some(l) => l,
        None => {
            writeln!(ui.status(), "Waiting for another warm build of this repository (maybe the aivs daemon's) to finish...")?;
            crate::cargowrap::warm_lock(&loc.home, true)?.expect("blocking lock")
        }
    };
    let (n, t) = crate::cargowrap::warm_locked(&w).map_err(|e| user_error(format!("warm {b}: {e}")))?;
    writeln!(
        ui.status(),
        "Warmed base {b}: {n} dependency units in {} ({t:.1?}); new workspaces reuse them",
        crate::cargowrap::warm_dir(&loc.home, &b).display()
    )?;
    Ok(())
}

// ---------------------------------------------------------------- dedup (reflink)

#[cfg(target_os = "macos")]
fn dedup_opts(helper: &CommandHelper, a: &DedupArgs) -> Result<crate::dedup::Opts, CommandError> {
    let s = helper.settings();
    let mut o = crate::dedup::Opts { dry_run: a.dry_run, include_busy: a.include_busy, ..Default::default() };
    let min = a.min_size.clone().or_else(|| s.get_string("aivs.dedup.min-size").ok()).or_else(|| s.get_int("aivs.dedup.min-size").ok().map(|v| v.to_string()));
    if let Some(m) = min {
        o.min_size = oplog::parse_size(&m).ok_or_else(|| user_error(format!("bad size {m:?} (e.g. 16K, 1M)")))?.max(1);
    }
    let quiet = a.quiet_period.or_else(|| s.get::<f64>("aivs.dedup.quiet-period").ok()).or_else(|| s.get_int("aivs.dedup.quiet-period").ok().map(|v| v as f64));
    if let Some(q) = quiet {
        if !(q >= 0.0 && q.is_finite()) {
            return Err(user_error(format!("bad quiet period {q}")));
        }
        o.quiet = std::time::Duration::from_secs_f64(q);
    }
    o.grace = match a.grace {
        Some(g) if g >= 0.0 && g.is_finite() => std::time::Duration::from_secs_f64(g),
        Some(g) => return Err(user_error(format!("bad grace period {g}"))),
        None => dedup_grace(s),
    };
    Ok(o)
}

/// `jj aivs dedup` (and the dedup step of `jj aivs gc`) for reflink repos.
fn dedup_cmd(ui: &mut Ui, helper: &CommandHelper, loc: &Loc, a: &DedupArgs, from_gc: bool) -> Result<(), CommandError> {
    if loc.backend != ops::Backend::Reflink {
        return Err(user_error("`jj aivs dedup` is for the reflink backend; the FUSE store already deduplicates by content (`jj aivs gc`, `jj aivs verify`)"));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (ui, helper, a, from_gc);
        Err(user_error("`jj aivs dedup` is implemented for APFS (macOS) only")
            .hinted("On btrfs/XFS, a FIDEDUPERANGE tool such as duperemove does the same for <home>/bases and <home>/workspaces."))
    }
    #[cfg(target_os = "macos")]
    {
        let opts = dedup_opts(helper, a)?;
        if a.recover {
            return recover_cmd(ui, helper, loc, a);
        }
        crate::dedup::install_signal_handlers();
        if a.watch {
            if a.dry_run {
                return Err(user_error("--watch and --dry-run don't go together"));
            }
            ui.finalize_pager();
            return crate::dedupwatch::watch(&loc.home, &loc.mnt, checkout_of(helper).as_deref(), &opts).map_err(ae);
        }
        let r = crate::dedup::run(&loc.home, &loc.mnt, checkout_of(helper).as_deref(), &opts).map_err(ae)?;
        if agent::json() && !from_gc {
            let mut v = serde_json::to_value(&r).map_err(|e| user_error(e.to_string()))?;
            v["min_size"] = opts.min_size.into();
            v["quiet_period"] = opts.quiet.as_secs_f64().into();
            v["grace"] = opts.grace.as_secs_f64().into();
            return agent::print_json(ui, &v);
        }
        print_dedup_report(ui, &r, &opts, a.all)?;
        Ok(())
    }
}

/// `jj aivs dedup --recover [--restore ID]... [--discard ID]...`
#[cfg(target_os = "macos")]
fn recover_cmd(ui: &mut Ui, helper: &CommandHelper, loc: &Loc, a: &DedupArgs) -> Result<(), CommandError> {
    let _l = crate::dedup::lock(&loc.home).map_err(ae)?;
    let checkout = checkout_of(helper);
    let roots = crate::dedup::roots(&loc.home, &loc.mnt, checkout.as_deref());
    let mut q = crate::quarantine::Quarantine::open(&loc.home).map_err(ae)?;
    let ctx = crate::quarantine::Ctx { home: &loc.home, mnt: &loc.mnt, roots: &roots };
    let mut done = vec![];
    for id in &a.restore {
        done.push(q.restore_cmd(id, &ctx).map_err(ae)?);
    }
    for id in &a.discard {
        done.push(q.discard(id).map_err(ae)?);
    }
    let entries: Vec<&crate::quarantine::Entry> = q.entries.values().collect();
    if agent::json() {
        let v = serde_json::json!({
            "done": done,
            "entries": entries.iter().map(|e| serde_json::json!({
                "id": e.id, "path": e.dst, "quarantined": q.path(&e.id), "state": e.state, "size": e.q.meta.size,
                "since_ms": e.since_ms, "note": e.note,
            })).collect::<Vec<_>>(),
            "orphans": q.orphans.iter().map(|o| q.path(o)).collect::<Vec<_>>(),
            "summary": q.summary(),
        });
        return agent::print_json(ui, &v);
    }
    let mut out = ui.stdout();
    for d in &done {
        writeln!(out, "{d}")?;
    }
    if entries.is_empty() && q.orphans.is_empty() {
        writeln!(out, "The dedup quarantine ({}) is empty.", q.dir.display())?;
        return Ok(());
    }
    let now = crate::quarantine::now_ms();
    for e in &entries {
        writeln!(
            out,
            "{} {:<8} {} ({}, {} s ago){}",
            e.id,
            e.state,
            e.dst.display(),
            ops::human(e.q.meta.size),
            now.saturating_sub(e.since_ms) / 1000,
            if e.note.is_empty() { String::new() } else { format!(": {}", e.note) }
        )?;
    }
    for o in &q.orphans {
        writeln!(out, "{o} orphan   {} (no journal record: origin unknown)", q.path(o).display())?;
    }
    writeln!(out, "Quarantined files are in {}. `--restore ID` puts one back at its path (what is there takes its place), `--discard ID` deletes it.", q.dir.display())?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn print_dedup_report(ui: &mut Ui, r: &crate::dedup::Report, o: &crate::dedup::Opts, all: bool) -> std::io::Result<()> {
    let h = ops::human;
    let mut out = ui.stdout();
    writeln!(
        out,
        "Scanned {} bases and {} workspaces: {} files ({}), {} of at least {}",
        r.bases,
        r.workspaces,
        r.files_scanned,
        h(r.bytes_scanned),
        r.candidates,
        h(o.min_size)
    )?;
    writeln!(out, "Duplicates (identical, not sharing blocks): {}; already sharing blocks: {}", r.duplicates, r.already_shared)?;
    let n = if all { r.groups.len() } else { 20 };
    let mut gs: Vec<&crate::dedup::GroupReport> = r.groups.iter().collect();
    gs.sort_by_key(|g| std::cmp::Reverse(g.size * g.replace.len() as u64));
    for g in gs.iter().take(n) {
        writeln!(out, "  {} x{}  {}", h(g.size), g.replace.len(), g.source.display())?;
        for p in &g.replace {
            writeln!(out, "      <- {}", p.display())?;
        }
    }
    if gs.len() > n {
        writeln!(out, "  ... {} more groups (--all)", gs.len() - n)?;
    }
    if r.dry_run {
        writeln!(out, "Dry run: would replace {} files, reclaiming about {}", r.groups.iter().map(|g| g.replace.len()).sum::<usize>(), h(r.bytes_reclaimed))?;
    } else {
        writeln!(out, "Replaced {} files, reclaimed about {} (estimated)", r.replaced, h(r.bytes_reclaimed))?;
    }
    if !r.skipped.is_empty() {
        let s: Vec<String> = r.skipped.iter().map(|(k, v)| format!("{k} {v}")).collect();
        writeln!(out, "Skipped {}: {}", r.skipped_total(), s.join(", "))?;
    }
    if !r.busy_workspaces.is_empty() {
        writeln!(
            out,
            "Busy (a process has its working directory there){}: {}",
            if o.include_busy { "" } else { "; their files were used as sources only (--include-busy)" },
            r.busy_workspaces.join(", ")
        )?;
    }
    if r.swapped_back > 0 {
        writeln!(out, "Put back right after the swap (changed, or open for writing): {}", r.swapped_back)?;
    }
    for l in &r.log {
        writeln!(out, "Quarantine: {l}")?;
    }
    let q = &r.quarantine;
    if q.files > 0 || !q.orphans.is_empty() {
        writeln!(
            out,
            "Quarantine: {} replaced files ({}) kept for the grace period ({:.0} s){}",
            q.files,
            h(q.bytes),
            o.grace.as_secs_f64(),
            if q.conflicts > 0 { format!("; {} CONFLICTS: `jj aivs dedup --recover`", q.conflicts) } else { String::new() }
        )?;
    }
    writeln!(
        out,
        "Hashed {} files ({}), {} from cache, in {:.1} s",
        r.hashed_files,
        h(r.hashed_bytes),
        r.hash_cache_hits,
        r.ms as f64 / 1000.0
    )?;
    Ok(())
}
