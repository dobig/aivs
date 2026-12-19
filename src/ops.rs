//! aivs operations (store, daemon, workspaces), independent of the jj CLI.

use crate::store::{self, Hash, Place, Store};
use crate::fsopts as fs;
use crate::{base, nsrun, reflink, tree, ws};
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn default_home() -> PathBuf {
    std::env::var_os("AIVS_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".aivs"))
}

pub fn setxattr(path: &Path, name: &str, val: &str) -> std::io::Result<()> {
    crate::sys::setxattr(path, name, val.as_bytes())
}

/// How aivs workspaces are materialized (`aivs.backend` in the repo config, chosen at `jj aivs init`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// FUSE daemon over a content-addressed store: O(1) creation, dirty set, stable path.
    Fuse,
    /// Plain directories cloned with reflinks (APFS clonefile, FICLONE): no daemon, O(files)
    /// creation, space shared copy-on-write by the filesystem.
    Reflink,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Fuse => "fuse",
            Backend::Reflink => "reflink",
        }
    }

    pub fn parse(s: &str) -> Option<Backend> {
        match s {
            "fuse" => Some(Backend::Fuse),
            "reflink" => Some(Backend::Reflink),
            _ => None,
        }
    }

    /// For repos without `aivs.backend` (all repos from before the setting existed): FUSE where
    /// this binary has it, else reflink.
    pub fn default_for_build() -> Backend {
        if fuse_built() { Backend::Fuse } else { Backend::Reflink }
    }
}

/// Whether this binary has the FUSE daemon (Linux, or macOS with `--features macfuse`).
pub fn fuse_built() -> bool {
    cfg!(aivs_fuse)
}

/// Reflink backend: the base's files, a CoW clone of the imported checkout.
pub fn base_tree_dir(home: &Path, name: &str) -> PathBuf {
    home.join("bases").join(format!("{name}.tree"))
}

/// Reflink backend: import `dir` (minus .jj/.git) as base `name` by cloning it. `trusted`: `dir` is
/// the user's own checkout (base.rs `BaseHeader::trusted`).
pub fn reflink_import(home: &Path, name: &str, dir: &Path, jj: Option<JjMeta>, auto: bool, trusted: bool) -> Result<()> {
    let dir = std::fs::canonicalize(dir)?;
    std::fs::create_dir_all(home.join("bases"))?;
    let dst = base_tree_dir(home, name);
    if dst.exists() {
        bail!("{} already exists", dst.display());
    }
    // Warm builds of an earlier base of this name (removed without `base rm`) are not this base's.
    let warm = crate::cargowrap::warm_dir(home, name);
    if warm.exists() {
        reflink::remove_tree(&warm).with_context(|| format!("remove {}", warm.display()))?;
    }
    let t = Instant::now();
    let _fg = crate::trash::fg_hold(home);
    if let Err(e) = reflink::clone_tree_fast(&dir, &dst, &[".jj", ".git"]) {
        let _ = std::fs::remove_dir_all(&dst);
        return Err(e).with_context(|| format!("reflink-clone {} (does this filesystem support reflinks? `jj aivs reflink-probe`)", dir.display()));
    }
    let t_clone = t.elapsed();
    // Hard links inside the checkout (pnpm `file:` packages) are one file in each workspace too.
    let groups = reflink::hardlink_groups(&dir, &[".jj", ".git"]);
    let links = base::links_path(home, name);
    if groups.is_empty() {
        let _ = std::fs::remove_file(&links);
    } else {
        std::fs::write(&links, serde_json::to_vec(&groups)?).context("write the base's hard-link groups")?;
    }
    let t_links = t.elapsed() - t_clone;
    if let Some(m) = &jj {
        std::fs::copy(&m.tree_state, base::tree_state_path(home, name)).context("copy jj tree_state")?;
    }
    base::write_header(
        home,
        &base::BaseHeader {
            name: name.to_string(),
            root: String::new(),
            source_dir: dir.to_string_lossy().to_string(),
            jj_rev: jj.map(|m| m.rev),
            created: ws::now_ts().0,
            auto,
            trusted,
        },
    )?;
    println!(
        "imported base '{name}' (reflink clone at {}) in {:.2?} (clone {:.2?}, hard-link scan {:.2?}{})",
        dst.display(),
        t.elapsed(),
        t_clone,
        t_links,
        if groups.is_empty() { String::new() } else { format!(": {} groups kept in workspaces", groups.len()) }
    );
    Ok(())
}

/// Reflink backend: workspace `<mnt>/<wsn>` = a clone of base `basename`'s files.
pub fn reflink_new_ws(home: &Path, mnt: &Path, wsn: &str, basename: &str) -> Result<Duration> {
    let t = Instant::now();
    let src = base_tree_dir(home, basename);
    if !src.is_dir() {
        bail!("base {basename} has no files at {} (not a reflink base?)", src.display());
    }
    std::fs::create_dir_all(mnt)?;
    let dst = mnt.join(wsn);
    let _fg = crate::trash::fg_hold(home); // the maintenance daemon pauses its scans meanwhile
    if let Err(e) = reflink::clone_dir(&src, &dst) {
        let _ = std::fs::remove_dir_all(&dst);
        return Err(e).with_context(|| format!("clone base {basename} to {}", dst.display()));
    }
    if let Some(groups) = std::fs::read(base::links_path(home, basename)).ok().and_then(|b| serde_json::from_slice::<Vec<Vec<String>>>(&b).ok()) {
        let (_, failed) = reflink::relink(&dst, &groups);
        if failed > 0 {
            eprintln!("Warning: {failed} hard link(s) of the base could not be recreated in {}", dst.display());
        }
    }
    std::fs::create_dir_all(home.join("ws"))?;
    ws::write_ws_header(home, &ws::WsHeader { name: wsn.to_string(), base: Some(basename.to_string()), root: String::new(), saved: ws::now_ts().0 })?;
    Ok(t.elapsed())
}

/// Reflink backend: delete workspace `<mnt>/<wsn>` (blocks shared with no other clone are freed).
pub fn reflink_rm_ws(home: &Path, mnt: &Path, wsn: &str) -> Result<()> {
    let dir = mnt.join(wsn);
    if dir.exists() {
        // Into `<home>/trash` (one rename) and deleted in the background (trash.rs).
        crate::trash::remove(home, &dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    let _ = std::fs::remove_file(ws::ws_header_path(home, wsn));
    // Replaced files of that workspace waiting in the dedup quarantine go with it.
    #[cfg(target_os = "macos")]
    crate::quarantine::discard_root(home, &format!("ws:{wsn}"));
    Ok(())
}

/// Reflink backend: freeze workspace `wsn` into base `bname` (a clone of its files, minus .jj/.git).
pub fn reflink_snapshot(home: &Path, mnt: &Path, wsn: &str, bname: &str, jj: Option<JjMeta>) -> Result<Duration> {
    let t = Instant::now();
    let src = mnt.join(wsn);
    if !src.is_dir() {
        bail!("no workspace {wsn} at {}", src.display());
    }
    reflink_import(home, bname, &src, jj, false, false)?; // an agent workspace: untrusted
    Ok(t.elapsed())
}

/// Metadata of a jj checkout that a base is imported from.
pub struct JjMeta {
    /// Working-copy commit whose tree equals the imported files.
    pub rev: String,
    /// Its `.jj/working_copy/tree_state` (copied as the template for new workspaces).
    pub tree_state: PathBuf,
}

/// Import `dir` (minus .jj/.git) into the store as base `name`.
pub fn import(home: &Path, name: &str, dir: &Path, consume: bool, jj: Option<JjMeta>, auto: bool, trusted: bool) -> Result<()> {
    let dir = std::fs::canonicalize(dir)?;
    let store = Store::open(&home.join("store"))?;
    let _lock = fs::import_lock(&store, true)?;
    std::fs::create_dir_all(home.join("bases"))?;
    if let Some(m) = &jj {
        std::fs::copy(&m.tree_state, base::tree_state_path(home, name)).context("copy jj tree_state")?;
    }
    let t = Instant::now();
    let (root, s) = base::import(&store, &dir, &[".jj", ".git"], consume)?;
    base::write_header(
        home,
        &base::BaseHeader {
            name: name.to_string(),
            root: store::hex(&root),
            source_dir: dir.to_string_lossy().to_string(),
            jj_rev: jj.map(|m| m.rev),
            created: ws::now_ts().0,
            auto,
            trusted,
        },
    )?;
    println!(
        "imported base '{name}': {} files, {} dirs, {} bytes logical; {} new objects ({} bytes), {} new trees{} in {:.2?}",
        s.files, s.dirs, s.bytes, s.new_objects, s.new_bytes, s.trees,
        if consume { ", native copy removed" } else { "" }, t.elapsed()
    );
    Ok(())
}

/// Run the FUSE daemon in the foreground until unmounted.
pub fn mount(home: &Path, mnt: &Path, opts: fs::Opts) -> Result<()> {
    std::fs::create_dir_all(home)?;
    // One daemon per home: a second one would mount over the first.
    let _running = flock(&home.join("daemon.lock"), false)?
        .with_context(|| format!("another aivs daemon is already running for {}", home.display()))?;
    eprintln!("aivs: mounting {} with {opts:?}", mnt.display());
    #[cfg(aivs_fuse)]
    crate::fs::mount(home, mnt, opts)?;
    #[cfg(not(aivs_fuse))]
    bail!("this aivs binary was built without FUSE support (macOS: rebuild with `--features macfuse`; {opts:?})");
    #[allow(unreachable_code)]
    Ok(())
}

/// `--dir-cache auto` (the default): `full` if this binary can use the namespace mode (then
/// workspaces are entered in ns mode and the pid-mode stable path is not needed), else `perws`.
fn auto_dir_cache() -> fs::DirCache {
    let d = std::env::temp_dir().join(format!("aivs-dircache-probe-{}", std::process::id()));
    let (a, b) = (d.join("a"), d.join("b"));
    let ok = std::fs::create_dir_all(&a).is_ok() && std::fs::create_dir_all(&b).is_ok() && nsrun::probe(&a, &b).is_ok();
    let _ = std::fs::remove_dir_all(&d);
    if ok { fs::DirCache::Full } else { fs::DirCache::PerWs }
}

/// Daemon options from `--flag value` pairs (the `aivs mount` flags).
pub fn mount_opts(flags: &HashMap<String, String>) -> fs::Opts {
    let num = |k: &str, d: u64| flags.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
    fs::Opts {
        ttl: Duration::from_secs_f64(flags.get("ttl").and_then(|v| v.parse().ok()).unwrap_or(60.0)),
        threads: num("threads", 2) as usize,
        hash_threads: num("hash-threads", 8) as usize,
        passthrough: flags.contains_key("passthrough"),
        writeback: !flags.contains_key("no-writeback"),
        gc_interval: Duration::from_secs(num("gc-interval", 30)),
        stable_name: flags.get("stable-name").cloned().unwrap_or_else(|| "ws".into()),
        stable_dir_ttl: Duration::from_secs_f64(flags.get("stable-dir-ttl").and_then(|v| v.parse().ok()).unwrap_or(0.0)),
        dir_cache: match flags.get("dir-cache").map(|s| s.as_str()).unwrap_or("auto") {
            "0" | "off" => fs::DirCache::Off,
            "1" | "perws" => fs::DirCache::PerWs,
            "full" => fs::DirCache::Full,
            _ => auto_dir_cache(),
        },
        neg_ttl: Duration::from_secs_f64(flags.get("neg-ttl").and_then(|v| v.parse().ok()).unwrap_or(60.0)),
    }
}

/// Is `mnt` an aivs FUSE mount (in this mount namespace)?
pub fn is_mounted(mnt: &Path) -> bool {
    crate::sys::is_aivs_mount(mnt)
}

/// Make sure a daemon serves `home` at `mnt`, starting one in the background if needed.
/// Returns true if it was started now.
pub fn ensure_daemon(home: &Path, mnt: &Path, extra: &[String]) -> Result<bool> {
    if is_mounted(mnt) {
        return Ok(false);
    }
    if std::env::var("AIVS_MODE").as_deref() == Ok("ns") {
        bail!(
            "the aivs daemon for {} is not running, and it cannot be started from inside a workspace \
             namespace (its mount would only be visible here). Start it outside: `jj aivs mount`",
            mnt.display()
        );
    }
    std::fs::create_dir_all(home)?;
    std::fs::create_dir_all(mnt)?;
    // Many commands may find the daemon missing at the same time (agents adding workspaces in
    // parallel): one starts it, the others wait for it.
    let _starting = flock(&home.join("daemon-start.lock"), true)?;
    if is_mounted(mnt) && crate::ctl::ping(home).is_some() {
        return Ok(false);
    }
    let log = home.join("daemon.log");
    let out = std::fs::OpenOptions::new().create(true).append(true).open(&log)?;
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("__aivs-daemon").arg(home).arg(mnt).args(extra);
    cmd.stdin(std::process::Stdio::null()).stdout(out.try_clone()?).stderr(out);
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("start the aivs daemon")?;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        if is_mounted(mnt) && crate::ctl::ping(home).is_some() {
            return Ok(true);
        }
        if let Ok(Some(st)) = child.try_wait() {
            let tail = std::fs::read_to_string(&log).unwrap_or_default();
            let tail: Vec<&str> = tail.lines().rev().take(10).collect();
            bail!("the aivs daemon exited ({st}):\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    bail!("the aivs daemon did not come up within 20 s (see {})", log.display())
}

/// An exclusive flock on `path` (created if needed), held while the returned file is open.
/// `wait`: block until it is free; else `None` if another process holds it.
fn flock(path: &Path, wait: bool) -> Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd as _;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).with_context(|| format!("open {}", path.display()))?;
    let op = if wait { libc::LOCK_EX } else { libc::LOCK_EX | libc::LOCK_NB };
    // SAFETY: flock on an fd we own.
    if unsafe { libc::flock(f.as_raw_fd(), op) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        return Err(e).with_context(|| format!("lock {}", path.display()));
    }
    Ok(Some(f))
}

pub fn umount(mnt: &Path) -> Result<()> {
    crate::sys::fuse_umount(mnt)
}

/// Create a (raw) aivs workspace `<mnt>/<ws>` bound to base `base`.
pub fn new_ws(mnt: &Path, wsn: &str, basename: &str) -> Result<Duration> {
    let t = Instant::now();
    let wsdir = mnt.join(wsn);
    std::fs::create_dir(&wsdir).with_context(|| format!("mkdir {wsdir:?}"))?;
    setxattr(&wsdir, "user.aivs.bind", basename).with_context(|| format!("bind base {basename}"))?;
    Ok(t.elapsed())
}

/// Delete an aivs workspace (its exclusive objects become garbage).
pub fn rm_ws(mnt: &Path, wsn: &str) -> Result<()> {
    if !mnt.join(wsn).is_dir() {
        bail!("no aivs workspace {wsn} under {}", mnt.display());
    }
    setxattr(mnt, "user.aivs.rmws", wsn).with_context(|| format!("remove aivs workspace {wsn}"))?;
    let t = Instant::now();
    while mnt.join(wsn).exists() && t.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

pub fn valid_ws_name(name: &str, stable: &str) -> bool {
    !name.is_empty()
        && name != stable
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | '+'))
}

/// How `run`/`shell` enter a workspace.
pub struct Enter {
    pub mnt: PathBuf,
    pub ws: String,
    pub mode: String,
    pub stable_name: String,
    pub cd: Option<String>,
    pub no_cd: bool,
    pub cmd: Vec<String>,
}

/// Enter workspace `e.ws` at the stable path `<mnt>/ws` and exec the command. Must be called
/// while the process is single-threaded (the namespace mode needs `unshare(CLONE_NEWUSER)`).
pub fn enter_exec(e: Enter) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let mut cmdv = e.cmd.clone();
    if cmdv.is_empty() {
        cmdv = vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())];
    }
    let wsn = &e.ws;
    let mut cmd = std::process::Command::new(&cmdv[0]);
    cmd.args(&cmdv[1..]).env("AIVS_WORKSPACE", wsn);
    let mnt = std::fs::canonicalize(&e.mnt).with_context(|| format!("mount point {}", e.mnt.display()))?;
    cmd.env("AIVS_MNT", &mnt);
    let stable = mnt.join(&e.stable_name);
    let src = mnt.join(wsn);
    if wsn.is_empty() || wsn.contains('/') || *wsn == e.stable_name {
        bail!("invalid workspace name {wsn:?}");
    }
    if !src.is_dir() {
        bail!("no workspace {wsn} under {}", mnt.display());
    }
    let want = e.mode.as_str();
    let quiet = std::env::var_os("AIVS_QUIET").is_some();
    let mode = match want {
        "pid" => "pid",
        // No namespaces outside Linux: pid mode is the mode there, not a fallback worth a warning.
        "auto" if !cfg!(target_os = "linux") => "pid",
        "ns" | "auto" => match nsrun::enter(&src, &stable) {
            Ok(()) => "ns",
            Err(err) if want == "ns" => bail!("namespace mode failed: {err}. {}", nsrun::hint(&err)),
            Err(err) => {
                if !quiet {
                    eprintln!(
                        "aivs: namespace mode unavailable ({err}); falling back to pid mode \
                         (correct, but path lookups under {} are slower). {}",
                        stable.display(),
                        nsrun::hint(&err)
                    );
                }
                "pid"
            }
        },
        m => bail!("unknown --mode {m} (auto|ns|pid)"),
    };
    if std::env::var_os("AIVS_VERBOSE").is_some() {
        eprintln!("aivs: running in {mode} mode: {} is workspace {wsn}", stable.display());
    }
    cmd.env("AIVS_MODE", mode);
    if mode == "pid" {
        // Register this pid (it stays the same across exec) as a session root, so that
        // descendants that drop the environment are still resolved via their ppid chain.
        if let Err(err) = setxattr(&mnt, "user.aivs.session", &format!("{} {wsn}", std::process::id())) {
            if err.raw_os_error() == Some(libc::EOPNOTSUPP) {
                bail!(
                    "pid mode is unavailable: the aivs daemon for {} lets the kernel cache every directory \
                     listing (--dir-cache full, its default when namespace mode works), which the shared \
                     pid-mode stable path cannot use. Use ns mode, or restart the daemon with \
                     `--dir-cache perws` (e.g. `jj config set --repo aivs.daemon-args '[\"--dir-cache\", \"perws\"]'`)",
                    mnt.display()
                );
            }
            return Err(err).with_context(|| format!("register session for workspace {wsn}"));
        }
    }
    let mut dir = stable.clone();
    if let Some(sub) = &e.cd {
        dir = dir.join(sub);
    }
    if !e.no_cd {
        cmd.current_dir(&dir);
        cmd.env("PWD", &dir);
    }
    Err(cmd.exec().into())
}

/// Re-exec this binary as `__aivs-enter` (a fresh single-threaded process, same pid) to enter.
pub fn reexec_enter(e: Enter) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe()?;
    let mut c = std::process::Command::new(exe);
    c.arg("__aivs-enter").arg(&e.mode).arg(&e.mnt).arg(&e.ws).arg(&e.stable_name);
    c.arg(e.cd.as_deref().unwrap_or("")).arg(if e.no_cd { "1" } else { "0" }).arg("--").args(&e.cmd);
    Err(c.exec().into())
}

/// `__aivs-enter <mode> <mnt> <ws> <stable> <cd> <no-cd> -- cmd..`
pub fn enter_from_argv(a: &[String]) -> Result<()> {
    let [mode, mnt, wsn, stable, cd, no_cd, dash, cmd @ ..] = a else { bail!("bad __aivs-enter arguments") };
    if dash != "--" {
        bail!("bad __aivs-enter arguments");
    }
    enter_exec(Enter {
        mnt: PathBuf::from(mnt),
        ws: wsn.clone(),
        mode: mode.clone(),
        stable_name: stable.clone(),
        cd: if cd.is_empty() { None } else { Some(cd.clone()) },
        no_cd: no_cd == "1",
        cmd: cmd.to_vec(),
    })
}

/// Freeze workspace `wsn` into base `bname` (zero copy). `jj`: the commit the view matches.
pub fn snapshot(home: &Path, mnt: &Path, wsn: &str, bname: &str, jj: Option<JjMeta>) -> Result<Duration> {
    let t = Instant::now();
    let rev = jj.as_ref().map(|m| format!(" {}", m.rev)).unwrap_or_default();
    if let Some(m) = &jj {
        std::fs::copy(&m.tree_state, base::tree_state_path(home, bname)).context("copy jj tree_state")?;
    }
    setxattr(mnt, "user.aivs.snapshot", &format!("{wsn} {bname}{rev}")).context("snapshot")?;
    Ok(t.elapsed())
}

/// Mark that a base was created implicitly (removed with the last workspace using it).
pub fn set_base_auto(home: &Path, name: &str) -> Result<()> {
    let mut h = base::read_header(home, name)?;
    h.auto = true;
    base::write_header(home, &h)?;
    Ok(())
}

pub fn remove_base(home: &Path, name: &str) -> Result<()> {
    let users: Vec<String> =
        ws::list_ws_headers(home)?.into_iter().filter(|w| w.base.as_deref() == Some(name)).map(|w| w.name).collect();
    if !users.is_empty() {
        bail!("base {name} is used by workspace(s) {}", users.join(", "));
    }
    std::fs::remove_file(base::base_path(home, name)).with_context(|| format!("no base {name}"))?;
    let tree = base_tree_dir(home, name);
    if tree.exists() {
        crate::trash::remove(home, &tree).with_context(|| format!("remove {}", tree.display()))?;
    }
    let _ = std::fs::remove_file(base::tree_state_path(home, name));
    let _ = std::fs::remove_file(base::fork_path(home, name));
    let _ = std::fs::remove_file(base::links_path(home, name));
    let _ = std::fs::remove_file(crate::gitwt::index_sidecar(home, name));
    let warm = crate::cargowrap::warm_dir(home, name);
    if warm.exists() {
        crate::trash::remove(home, &warm).with_context(|| format!("remove {}", warm.display()))?;
    }
    #[cfg(target_os = "macos")]
    {
        crate::quarantine::discard_root(home, &format!("base:{name}"));
        if let Some(w) = warm.file_name() {
            crate::quarantine::discard_root(home, &format!("base:{}", w.to_string_lossy()));
        }
    }
    Ok(())
}

pub fn gc(home: &Path, mnt: Option<&Path>, full: bool) -> Result<()> {
    let ratio = if full { 0.0 } else { 0.25 };
    if let Some(mnt) = mnt {
        // The control socket of the daemon serving `mnt` (synchronous; the mount root's xattr
        // only starts a gc in the background).
        match crate::ctl::gc(home, ratio) {
            Ok(j) => println!("{j}"),
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => bail!("gc: {e}"),
            Err(e) => {
                // No control socket for this home (e.g. a daemon started with another home):
                // ask through the mount (the gc then runs in the background).
                eprintln!("aivs: control socket unavailable ({e}); gc started in the background via {}", mnt.display());
                setxattr(mnt, "user.aivs.gc", &ratio.to_string())?;
            }
        }
    } else {
        let store = Store::open(&home.join("store"))?;
        let mut live = HashSet::new();
        for b in base::list_bases(home)? {
            let bh = base::read_header(home, &b)?;
            base::reachable(&store, &store::unhex(&bh.root).unwrap(), &mut live)?;
        }
        live.extend(crate::gitwt::all_base_index_hashes(home));
        for w in ws::list_ws_headers(home)? {
            base::reachable(&store, &store::unhex(&w.root).unwrap(), &mut live)?;
        }
        let (n, b) = store.sweep(&live, ratio, &HashSet::new())?;
        println!("{{\"objects\":{n},\"bytes\":{b}}}");
    }
    Ok(())
}

pub fn flush(home: &Path, mnt: &Path) -> Result<()> {
    if crate::ctl::flush(home).is_ok() {
        return Ok(());
    }
    setxattr(mnt, "user.aivs.flush", "1").context("flush daemon")?;
    Ok(())
}

pub fn reflink_probe(dir: &Path) {
    match reflink::probe(dir) {
        Ok(()) => println!("reflink: supported"),
        Err(e) => println!("reflink: NOT supported ({e}) -> use the FUSE backend"),
    }
}

pub fn reflink_clone(src: &Path, dst: &Path) -> Result<()> {
    let t = Instant::now();
    let n = reflink::clone_tree(src, dst, &[".jj", ".git"])?;
    println!("cloned {n} files in {:.2?}", t.elapsed());
    Ok(())
}

/// RUSTC_WRAPPER (phase 0): `aivs rustc-wrapper <rustc> <args...>` remaps cwd to a constant.
/// Superseded by the stable path (`aivs run`), kept for comparison.
pub fn rustc_wrapper(args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let (rustc, rest) = args.split_first().context("usage: aivs rustc-wrapper <rustc> ...")?;
    let root = std::env::var("AIVS_WS_ROOT").map(PathBuf::from).or_else(|_| std::env::current_dir())?;
    let mut cmd = std::process::Command::new(rustc);
    cmd.arg(format!("--remap-path-prefix={}=/aivs/ws", root.display()));
    cmd.args(rest);
    Err(cmd.exec().into())
}

pub fn human(b: u64) -> String {
    let f = b as f64;
    if f >= 1e9 { format!("{:.2} GB", f / 1e9) } else if f >= 1e6 { format!("{:.1} MB", f / 1e6) } else { format!("{:.1} KB", f / 1e3) }
}

/// Reachability over the Merkle DAG with a cache of decoded trees.
struct Graph<'a> {
    store: &'a Store,
    trees: HashMap<Hash, Vec<tree::Entry>>,
    bad_trees: u64,
    dangling: HashSet<Hash>,
}

impl<'a> Graph<'a> {
    fn entries(&mut self, h: &Hash) -> Option<&Vec<tree::Entry>> {
        if !self.trees.contains_key(h) {
            match self.store.read(h) {
                Ok(b) => match tree::decode(&b) {
                    Ok(e) => {
                        self.trees.insert(*h, e);
                    }
                    Err(_) => {
                        self.bad_trees += 1;
                        return None;
                    }
                },
                Err(_) => {
                    self.dangling.insert(*h);
                    return None;
                }
            }
        }
        self.trees.get(h)
    }

    /// Objects reachable from `root` (trees marked true, blobs false).
    fn reach(&mut self, root: &Hash) -> HashMap<Hash, bool> {
        let mut out = HashMap::new();
        let mut stack = vec![*root];
        while let Some(t) = stack.pop() {
            if out.insert(t, true).is_some() {
                continue;
            }
            let Some(es) = self.entries(&t).cloned() else { continue };
            for e in es {
                if let tree::Target::Hash(h) = e.target {
                    if e.kind == tree::KIND_DIR {
                        stack.push(h);
                    } else {
                        if !self.store.has(&h) {
                            self.dangling.insert(h);
                        }
                        out.insert(h, false);
                    }
                }
            }
        }
        out
    }

    fn logical(&mut self, root: &Hash, memo: &mut HashMap<Hash, u64>) -> u64 {
        if let Some(&v) = memo.get(root) {
            return v;
        }
        let es = self.entries(root).cloned().unwrap_or_default();
        let mut s = 0;
        for e in es {
            match (e.kind, &e.target) {
                (tree::KIND_DIR, tree::Target::Hash(h)) => s += self.logical(h, memo),
                (tree::KIND_FILE, _) => s += e.size,
                _ => {}
            }
        }
        memo.insert(*root, s);
        s
    }

    /// (path, object, is_tree) for every object in a workspace view.
    fn paths(&mut self, root: &Hash, prefix: &str, out: &mut Vec<(String, Hash, bool)>) {
        out.push((format!("{prefix}/"), *root, true));
        let es = self.entries(root).cloned().unwrap_or_default();
        for e in es {
            let p = format!("{prefix}/{}", e.name);
            if let tree::Target::Hash(h) = e.target {
                if e.kind == tree::KIND_DIR {
                    self.paths(&h, &p, out);
                } else {
                    out.push((p, h, false));
                }
            }
        }
    }
}

/// Prove the store invariant and report logical vs physical usage.
pub fn verify(h: &Path, full: bool, paths_for: Option<&str>) -> Result<()> {
    let store = Store::open(&h.join("store"))?;
    let objs = store.list_objects()?;
    let t = Instant::now();
    let (mut mismatches, mut phys_alloc, mut phys_len) = (0u64, 0u64, 0u64);
    let mut n_loose = 0u64;
    let mut by_hash: HashMap<Hash, (u64, u64)> = HashMap::new();
    let mut dups = store.dup_records();
    for o in &objs {
        phys_alloc += o.alloc;
        phys_len += o.len;
        if matches!(o.place, Place::Loose(_)) {
            n_loose += 1;
        }
        if by_hash.insert(o.hash, (o.len, o.alloc)).is_some() {
            dups += 1; // same hash loose and packed
        }
    }
    let mut dup_content = 0u64;
    if full {
        // Re-hash every object in parallel: name must equal content hash, and no content twice.
        use std::sync::Mutex;
        let results = Mutex::new(Vec::new());
        let chunks: Vec<_> = objs.chunks(objs.len().div_ceil(32).max(1)).collect();
        std::thread::scope(|s| {
            for c in chunks {
                let results = &results;
                let store = &store;
                s.spawn(move || {
                    let mut out = vec![];
                    for o in c {
                        let real = match &o.place {
                            Place::Loose(p) => Store::hash_file(p).map(|x| x.0).unwrap_or([0; 32]),
                            Place::Packed(_) => store.read(&o.hash).map(|b| store::hash_bytes(&b)).unwrap_or([0; 32]),
                        };
                        out.push((o.hash, real));
                    }
                    results.lock().unwrap().extend(out);
                });
            }
        });
        let mut seen = HashSet::new();
        for (name_h, real) in results.into_inner().unwrap() {
            if name_h != real {
                mismatches += 1;
            }
            if !seen.insert(real) {
                dup_content += 1;
            }
        }
    }
    let mut g = Graph { store: &store, trees: HashMap::new(), bad_trees: 0, dangling: HashSet::new() };
    let mut memo = HashMap::new();
    let mut base_live: HashSet<Hash> = HashSet::new();
    let mut base_logical = 0u64;
    let bases = base::list_bases(h)?;
    for b in &bases {
        let bh = base::read_header(h, b)?;
        let r = store::unhex(&bh.root).context("bad base root")?;
        base_live.extend(g.reach(&r).into_keys());
        base_logical += g.logical(&r, &mut memo);
    }
    base_live.extend(crate::gitwt::all_base_index_hashes(h));
    let wss = ws::list_ws_headers(h)?;
    let mut ws_reach: Vec<(String, Hash, HashMap<Hash, bool>)> = vec![];
    let mut ws_logical = 0u64;
    for w in &wss {
        let r = store::unhex(&w.root).context("bad ws root")?;
        ws_logical += g.logical(&r, &mut memo);
        ws_reach.push((w.name.clone(), r, g.reach(&r)));
    }
    let mut refcount: HashMap<Hash, u32> = HashMap::new();
    for (_, _, m) in &ws_reach {
        for k in m.keys() {
            *refcount.entry(*k).or_default() += 1;
        }
    }
    let live: HashSet<Hash> = base_live.iter().chain(refcount.keys()).copied().collect();
    let garbage: u64 = by_hash.iter().filter(|(k, _)| !live.contains(*k)).map(|(_, v)| v.1).sum();
    let garbage_n = by_hash.keys().filter(|k| !live.contains(*k)).count();
    let (mut tmp_n, mut tmp_b) = (0u64, 0u64);
    for e in std::fs::read_dir(store.tmp_dir())? {
        let md = e?.metadata()?;
        tmp_n += 1;
        tmp_b += md.len();
    }
    let packs = store.pack_stats();
    let pack_alloc: u64 = packs.iter().map(|p| p.alloc).sum();
    let pack_size: u64 = packs.iter().map(|p| p.size).sum();
    let mut meta_b = 0u64;
    for d in ["ws", "bases"] {
        if let Ok(rd) = std::fs::read_dir(h.join(d)) {
            for e in rd {
                meta_b += e?.metadata()?.len();
            }
        }
    }
    let loose_alloc: u64 = objs.iter().filter(|o| matches!(o.place, Place::Loose(_))).map(|o| o.alloc).sum();
    let n_trees = g.trees.len();
    let tree_bytes: u64 = g.trees.keys().filter_map(|k| by_hash.get(k)).map(|v| v.0).sum();
    println!("== aivs store report ({}) ==", h.display());
    println!("objects:               {} ({} loose, {} packed in {} packs); content {}", objs.len(), n_loose, objs.len() as u64 - n_loose, packs.len(), human(phys_len));
    println!("object bytes allocated: {} (loose blocks + packed record bytes)", human(phys_alloc));
    println!("on disk:               loose {} allocated, packs {} ({} allocated incl. dead records)", human(loose_alloc), human(pack_size), human(pack_alloc));
    println!("tree objects:          {} reachable ({})", n_trees, human(tree_bytes));
    if full {
        println!("re-hashed all objects in {:.2?}: hash!=content mismatches = {mismatches}, duplicate contents = {dup_content}", t.elapsed());
    }
    println!("duplicate index records / loose+packed twins: {dups}");
    println!("corrupt trees:         {}", g.bad_trees);
    println!("dangling refs:         {}", g.dangling.len());
    println!("unreferenced (garbage) {} objects, {}", garbage_n, human(garbage));
    println!("uncommitted upper files {tmp_n} ({})", human(tmp_b));
    println!("headers (ws+bases):    {}", human(meta_b));
    println!("bases:                 {} (logical {})", bases.len(), human(base_logical));
    println!("workspaces:            {} (logical sum {})", wss.len(), human(ws_logical));
    let logical = base_logical + ws_logical;
    let physical = loose_alloc + pack_alloc + tmp_b + meta_b;
    println!("TOTAL logical {} vs physical {}  => {:.1}x", human(logical), human(physical), logical as f64 / physical.max(1) as f64);
    let mut excl_total = 0u64;
    println!("{:<24} {:>12} {:>14} {:>14} {:>12}", "workspace", "objects", "exclusive", "of it trees", "excl objs");
    for (name, _, m) in &ws_reach {
        let (mut eb, mut et, mut en) = (0u64, 0u64, 0u64);
        for (k, is_tree) in m {
            if !base_live.contains(k) && refcount.get(k) == Some(&1) {
                let a = by_hash.get(k).map(|v| v.1).unwrap_or(0);
                eb += a;
                en += 1;
                if *is_tree {
                    et += a;
                }
            }
        }
        excl_total += eb;
        println!("{:<24} {:>12} {:>14} {:>14} {:>12}", name, m.len(), human(eb), human(et), en);
    }
    println!("workspace-exclusive bytes (sum): {}", human(excl_total));
    if let Some(wn) = paths_for {
        let (_, root, _) = ws_reach.iter().find(|x| x.0 == wn).context("no such workspace")?.clone();
        let mut ps = vec![];
        g.paths(&root, "", &mut ps);
        let mut seen = HashSet::new();
        println!("## exclusive objects of {wn}: path\tkind\tlen\talloc");
        for (p, k, is_tree) in ps {
            if !base_live.contains(&k) && refcount.get(&k) == Some(&1) && seen.insert(k) {
                let (l, a) = by_hash.get(&k).copied().unwrap_or((0, 0));
                println!("{p}\t{}\t{l}\t{a}", if is_tree { "tree" } else { "blob" });
            }
        }
    }
    if full {
        if mismatches == 0 && dup_content == 0 && dups == 0 && g.dangling.is_empty() && g.bad_trees == 0 {
            println!("INVARIANT OK: every object is unique content, every reference resolves");
        } else {
            bail!("INVARIANT VIOLATED");
        }
    }
    Ok(())
}
