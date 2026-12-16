//! The `aivs` working-copy type: jj's own `LocalWorkingCopy` (same on-disk state, same checkout
//! and snapshot code), plus two things:
//!
//! * **incremental snapshots.** Before each snapshot it asks the aivs daemon which paths of this
//!   workspace changed since the previous snapshot (`ctl::dirty`) and hands that list to jj's
//!   snapshot as a filesystem-monitor answer (`FsmonitorSettings::Test`, the same hook jj uses for
//!   Watchman). jj then only stats/reads those paths instead of walking the tree. If the daemon
//!   cannot answer (first snapshot, daemon restarted, too many changes, no daemon), it scans
//!   everything, exactly like `local`.
//! * **instant creation.** `jj workspace add` creates the workspace on the aivs mount with the
//!   base's files already present and initializes the working copy from the base's `tree_state`
//!   (see `PENDING`), so nothing is written or hashed.
//!
//! Reflink workspaces (`backend: "reflink"` in `aivs.json`) have no daemon: snapshots are jj's own
//! (a full scan, or Watchman if `fsmonitor.backend` is configured); creation still adopts the base's
//! `tree_state` (the clone has the base's files with their mtimes and sizes).
//!
//! State files in `.jj/working_copy/`: `type` = `aivs`, `checkout` and `tree_state` (as `local`),
//! `aivs.json` (which aivs workspace this is) and `aivs-dirty-token` (daemon run + sequence number
//! the tree_state is known to be up to date with).

use crate::ctl;
use async_trait::async_trait;
use jj_lib::commit::Commit;
use jj_lib::fsmonitor::FsmonitorSettings;
use jj_lib::local_working_copy::{LocalWorkingCopy, LockedLocalWorkingCopy};
use jj_lib::merged_tree::MergedTree;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::working_copy::{
    CheckoutError, CheckoutStats, LockedWorkingCopy, ResetError, SnapshotError, SnapshotOptions, SnapshotStats,
    WorkingCopy, WorkingCopyFactory, WorkingCopyStateError,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const NAME: &str = "aivs";
const META: &str = "aivs.json";
const TOKEN: &str = "aivs-dirty-token";
/// Daemon position after which changed paths are the user's own edits, not yet in the working-copy
/// commit (written after every snapshot or checkout; read by `jj aivs overlap`).
pub const OVERLAP_TOKEN: &str = "aivs-overlap-token";

/// Which aivs workspace a jj workspace is.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Meta {
    /// Directory name under the mount (`<mnt>/<name>`).
    pub name: String,
    pub home: PathBuf,
    pub mnt: PathBuf,
    #[serde(default)]
    pub base: String,
    /// `"reflink"`, or empty for the FUSE backend (all workspaces made before backends existed).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend: String,
}

impl Meta {
    /// Served by the FUSE daemon (which keeps a dirty set), not a reflink clone.
    pub fn on_fuse(&self) -> bool {
        self.backend.is_empty() || self.backend == "fuse"
    }
}

pub fn read_meta(state_path: &Path) -> Option<Meta> {
    serde_json::from_slice(&std::fs::read(state_path.join(META)).ok()?).ok()
}

/// Set by `jj workspace add` right before it initializes the new working copy.
pub struct Pending {
    pub template_tree_state: PathBuf,
    pub meta: Meta,
}
pub static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

fn wc_err(message: &str, err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> WorkingCopyStateError {
    WorkingCopyStateError { message: message.to_string(), err: err.into() }
}

/// Counters for `AIVS_VERBOSE` and the tests.
fn note(msg: impl FnOnce() -> String) {
    if std::env::var_os("AIVS_VERBOSE").is_some() {
        eprintln!("aivs-wc: {}", msg());
    }
}

pub struct AivsWorkingCopy {
    inner: Box<dyn WorkingCopy>,
    wc_path: PathBuf,
    state_path: PathBuf,
    meta: Option<Meta>,
    use_dirty: bool,
    settings: UserSettings,
    /// Base tree_state to adopt at the first checkout (new workspace).
    template: Mutex<Option<PathBuf>>,
}

impl AivsWorkingCopy {
    fn new(inner: LocalWorkingCopy, wc_path: PathBuf, state_path: PathBuf, settings: &UserSettings, template: Option<PathBuf>) -> Self {
        let meta = read_meta(&state_path);
        AivsWorkingCopy {
            inner: Box::new(inner),
            wc_path,
            state_path,
            meta,
            use_dirty: settings.get_bool("aivs.dirty-set").unwrap_or(true),
            settings: settings.clone(),
            template: Mutex::new(template),
        }
    }
}

#[async_trait(?Send)]
impl WorkingCopy for AivsWorkingCopy {
    fn name(&self) -> &str {
        NAME
    }

    fn workspace_name(&self) -> &WorkspaceName {
        self.inner.workspace_name()
    }

    fn operation_id(&self) -> &OperationId {
        self.inner.operation_id()
    }

    fn tree(&self) -> Result<&MergedTree, WorkingCopyStateError> {
        self.inner.tree()
    }

    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        self.inner.sparse_patterns()
    }

    async fn start_mutation(&self) -> Result<Box<dyn LockedWorkingCopy>, WorkingCopyStateError> {
        let inner = self.inner.start_mutation().await?;
        Ok(Box::new(LockedAivsWorkingCopy {
            inner: Some(inner),
            wc_path: self.wc_path.clone(),
            state_path: self.state_path.clone(),
            meta: self.meta.clone(),
            use_dirty: self.use_dirty,
            settings: self.settings.clone(),
            template: self.template.lock().unwrap().take(),
            new_token: None,
            invalidate: false,
        }))
    }
}

pub struct AivsWorkingCopyFactory;

impl WorkingCopyFactory for AivsWorkingCopyFactory {
    fn init_working_copy(
        &self,
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        operation_id: OperationId,
        workspace_name: WorkspaceNameBuf,
        settings: &UserSettings,
    ) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        let pending = PENDING.lock().unwrap().take();
        let inner = LocalWorkingCopy::init(
            store,
            working_copy_path.clone(),
            state_path.clone(),
            operation_id,
            workspace_name,
            settings,
        )?;
        let mut template = None;
        if let Some(p) = pending {
            std::fs::write(state_path.join(META), serde_json::to_vec_pretty(&p.meta).unwrap())
                .map_err(|e| wc_err("Failed to write aivs.json", e))?;
            template = Some(p.template_tree_state);
        }
        Ok(Box::new(AivsWorkingCopy::new(inner, working_copy_path, state_path, settings, template)))
    }

    fn load_working_copy(
        &self,
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        settings: &UserSettings,
    ) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        let inner = LocalWorkingCopy::load(store, working_copy_path.clone(), state_path.clone(), settings)?;
        Ok(Box::new(AivsWorkingCopy::new(inner, working_copy_path, state_path, settings, None)))
    }
}

pub struct LockedAivsWorkingCopy {
    /// Always Some, except briefly while the first checkout swaps in the base's tree_state.
    inner: Option<Box<dyn LockedWorkingCopy>>,
    wc_path: PathBuf,
    state_path: PathBuf,
    meta: Option<Meta>,
    use_dirty: bool,
    settings: UserSettings,
    template: Option<PathBuf>,
    /// Token to persist in finish() (the snapshot is then known to cover everything up to it).
    new_token: Option<String>,
    /// The tree_state changed without a snapshot (reset/recover/sparse/adoption): next snapshot scans all.
    invalidate: bool,
}

pub fn parse_token(s: &str) -> Option<(u64, u64)> {
    let mut it = s.split_whitespace();
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

/// Make the kernel send cached writes (writeback cache) to the daemon before asking it.
fn syncfs(dir: &Path) {
    use std::os::fd::AsRawFd;
    if let Ok(f) = std::fs::File::open(dir) {
        crate::sys::syncfs(f.as_raw_fd());
    }
}

impl LockedAivsWorkingCopy {
    fn inner(&self) -> &dyn LockedWorkingCopy {
        self.inner.as_deref().unwrap()
    }

    fn inner_mut(&mut self) -> &mut dyn LockedWorkingCopy {
        self.inner.as_deref_mut().unwrap()
    }

    fn local(&mut self) -> &mut LockedLocalWorkingCopy {
        self.inner_mut().downcast_mut::<LockedLocalWorkingCopy>().expect("aivs wraps the local working copy")
    }

    /// Ask the daemon; returns the fsmonitor setting to use and the token to save afterwards.
    fn plan(&self) -> (FsmonitorSettings, Option<String>) {
        let Some(meta) = &self.meta else { return (FsmonitorSettings::None, None) };
        if !self.use_dirty || !meta.on_fuse() {
            return (FsmonitorSettings::None, None);
        }
        let t = std::time::Instant::now();
        if std::env::var_os("AIVS_NO_SYNCFS").is_none() {
            syncfs(&self.wc_path);
        }
        let token = std::fs::read_to_string(self.state_path.join(TOKEN)).ok().and_then(|s| parse_token(&s));
        match ctl::dirty(&meta.home, &meta.name, token) {
            Ok(d) => {
                let tok = Some(format!("{} {}\n", d.instance, d.seq));
                match d.paths {
                    Some(p) => {
                        note(|| format!("dirty set: {} paths in {:.1?}", p.len(), t.elapsed()));
                        (FsmonitorSettings::Test { changed_files: p.into_iter().map(PathBuf::from).collect() }, tok)
                    }
                    None => {
                        note(|| format!("dirty set: full scan (token {token:?}) in {:.1?}", t.elapsed()));
                        (FsmonitorSettings::None, tok)
                    }
                }
            }
            Err(e) => {
                note(|| format!("dirty set unavailable ({e}): full scan"));
                (FsmonitorSettings::None, None)
            }
        }
    }

    /// First checkout of a new aivs workspace: adopt the base's tree_state, whose tree is the
    /// base commit's tree and whose stat cache matches the files the mount already presents.
    /// The checkout then only writes what differs between the base commit and `commit`.
    fn adopt_template(&mut self, template: &Path, commit: &Commit) -> Result<(), CheckoutError> {
        let other = |message: &str, err: Box<dyn std::error::Error + Send + Sync>| CheckoutError::Other { message: message.to_string(), err };
        // Release the lock (and the loaded empty state) before re-locking with the new state.
        self.inner = None;
        std::fs::copy(template, self.state_path.join("tree_state")).map_err(|e| other("Failed to adopt the base's tree_state", e.into()))?;
        let wc = LocalWorkingCopy::load(commit.store().clone(), self.wc_path.clone(), self.state_path.clone(), &self.settings)
            .map_err(|e| other("Failed to load the adopted tree_state", e.into()))?;
        let locked = futures::executor::block_on(wc.start_mutation()).map_err(|e| other("Failed to lock the working copy", e.into()))?;
        self.inner = Some(locked);
        self.invalidate = true;
        note(|| format!("adopted base tree_state {}", template.display()));
        Ok(())
    }
}

#[async_trait]
impl LockedWorkingCopy for LockedAivsWorkingCopy {
    fn old_operation_id(&self) -> &OperationId {
        self.inner().old_operation_id()
    }

    fn old_tree(&self) -> &MergedTree {
        self.inner().old_tree()
    }

    async fn snapshot(&mut self, options: &SnapshotOptions) -> Result<(MergedTree, SnapshotStats), SnapshotError> {
        let (fsmon, token) = self.plan();
        if self.meta.as_ref().is_some_and(|m| m.on_fuse()) {
            self.local().replace_fsmonitor_settings(fsmon);
        }
        let (tree, stats) = self.inner_mut().snapshot(options).await?;
        // Like jj's Watchman support: untracked paths are not remembered in the tree_state, so
        // keep the old token and look at them again next time.
        if stats.untracked_paths.is_empty() && stats.invalid_utf8_paths.is_empty() {
            self.new_token = token;
        }
        Ok((tree, stats))
    }

    async fn check_out(&mut self, commit: &Commit) -> Result<CheckoutStats, CheckoutError> {
        if let Some(t) = self.template.take() {
            self.adopt_template(&t, commit)?;
        }
        // Files written by the checkout go through the mount and are marked dirty themselves.
        self.inner_mut().check_out(commit).await
    }

    fn rename_workspace(&mut self, new_name: WorkspaceNameBuf) {
        self.inner_mut().rename_workspace(new_name);
    }

    async fn reset(&mut self, commit: &Commit) -> Result<(), ResetError> {
        self.invalidate = true;
        self.inner_mut().reset(commit).await
    }

    async fn recover(&mut self, commit: &Commit) -> Result<(), ResetError> {
        self.invalidate = true;
        self.inner_mut().recover(commit).await
    }

    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        self.inner().sparse_patterns()
    }

    async fn set_sparse_patterns(&mut self, new_sparse_patterns: Vec<RepoPathBuf>) -> Result<CheckoutStats, CheckoutError> {
        self.invalidate = true;
        self.inner_mut().set_sparse_patterns(new_sparse_patterns).await
    }

    async fn finish(self: Box<Self>, operation_id: OperationId) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        let mut this = *self;
        let inner = this.inner.take().unwrap().finish(operation_id).await?;
        let tok_path = this.state_path.join(TOKEN);
        // Overlap token: the snapshot's own token, or (after a checkout/reset) where the daemon is
        // now, so the files the checkout wrote don't count as the workspace's edits.
        let overlap_tok = if this.invalidate {
            this.meta.as_ref().filter(|m| m.on_fuse()).and_then(|m| ctl::dirty_position(&m.home, &m.name).ok()).map(|(i, q)| format!("{i} {q}\n"))
        } else {
            this.new_token.clone()
        };
        if let Some(t) = overlap_tok {
            let p = this.state_path.join(OVERLAP_TOKEN);
            let tmp = this.state_path.join(format!("{OVERLAP_TOKEN}.tmp"));
            let _ = std::fs::write(&tmp, t).and_then(|_| std::fs::rename(&tmp, &p));
        }
        if this.invalidate {
            let _ = std::fs::remove_file(&tok_path);
        } else if let Some(t) = &this.new_token {
            if std::fs::read_to_string(&tok_path).ok().as_deref() != Some(t.as_str()) {
                let tmp = this.state_path.join(format!("{TOKEN}.tmp"));
                std::fs::write(&tmp, t)
                    .and_then(|_| std::fs::rename(&tmp, &tok_path))
                    .map_err(|e| wc_err("Failed to save the aivs dirty-set token", e))?;
            }
        }
        Ok(Box::new(AivsWorkingCopy {
            inner,
            wc_path: this.wc_path,
            state_path: this.state_path,
            meta: this.meta,
            use_dirty: this.use_dirty,
            settings: this.settings,
            template: Mutex::new(this.template),
        }))
    }
}
