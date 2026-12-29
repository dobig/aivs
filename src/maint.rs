//! The maintenance daemon of a reflink repository (docs/jj-dist.md §12).
//!
//! With the reflink backend nothing serves the workspaces, so nothing would share the blocks of
//! files written after a workspace was created, or build the base's dependencies for every
//! workspace to reuse. This daemon does both in the background, with no command to run:
//!
//! * **Start.** Every aivs-aware jj command in a reflink repository calls `ensure` (one `flock`
//!   attempt and a small read when the daemon runs). It starts the daemon if none holds
//!   `<home>/maint.lock`: starters serialize on `<home>/maint-start.lock` and check again, and the
//!   daemon exits at once if another one holds the lock, so a home never has two (as for the FUSE
//!   daemon, ops.rs `ensure_daemon`). A daemon whose settings or binary differ from the command's
//!   is stopped and replaced; with `aivs.auto.dedup` and `aivs.auto.warm` both false it is stopped.
//!   After a crash or a reboot, the next command starts it again. launchd runs it as a transient job
//!   (launchd.rs), outside the command's process tree and environment; if launchd can't, the command
//!   spawns it itself, with the same environment, and says so in the log.
//! * **Priority.** The process puts itself in the Darwin background band (`sys::background_self`:
//!   low CPU priority, efficiency cores, throttled disk I/O), and so do the cargo builds it runs.
//! * **Dedup** (`aivs.auto.dedup`, default on): the FSEvents watcher of `jj aivs dedup --watch`
//!   (dedupwatch.rs) over the bases, warm builds, workspaces and the user's checkout, with all of
//!   dedup's safety checks: a full pass at the start, then each changed file once it has been quiet,
//!   a full rescan when FSEvents drops events and every `aivs.auto.rescan-interval` (1 h). Busy
//!   workspaces (a process has its working directory there) are left alone only while files in them
//!   change.
//! * **Warm** (`aivs.auto.warm`, default on, needs `aivs.cargo.reuse`): every trusted base with a
//!   `Cargo.toml` is warmed (cargowrap.rs `warm_locked`) when its warm build is missing or was made
//!   from other inputs (`cargowrap::warm_inputs`: the base itself, its `Cargo.lock`, toolchain files,
//!   `rustc -vV`). A warm that failed is retried when its inputs change, or after an hour.
//! * **Stop.** SIGTERM/SIGINT; when the aivs home or the repository is gone or being deleted
//!   (`dedup::daemon_may_write`: the home's marker, the daemon's own lock, log and status files,
//!   the workspace directory, the repository's `op_heads`/`op_store`/`store` and the checkout's
//!   `.jj`, checked before every file the daemon creates and twice a second; once one is missing
//!   the daemon writes nothing more, not even its final status, and exits); or, with
//!   `aivs.enabled = false`, at the next jj command in the repository.
//! * **Quarantine.** Replaced files wait in `<home>/.aivs-dedup-quarantine` (quarantine.rs) for
//!   `aivs.dedup.grace` (10 min); the watcher sweeps it every 2 s while it has entries.
//! * **Status.** `<home>/maint.json` (`Status`), shown by `jj aivs status` and
//!   `jj workspace list --aivs`; log in `<home>/maint.log`, cargo output of warms in
//!   `<home>/warm-<base>.log`.

use crate::cargowrap::{self, WarmState};
use crate::dedup;
use crate::dedupwatch::{self, Totals, Watcher};
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const STATUS: &str = "maint.json";
pub const LOG: &str = "maint.log";
const LOCK: &str = "maint.lock";
const START_LOCK: &str = "maint-start.lock";
const LOG_MAX: u64 = 8 << 20;
/// How long a command waits for the daemon it started.
const START_MAX: Duration = Duration::from_secs(10);
/// The warm build resumes after this long without file activity in workspaces or the checkout.
const WARM_RESUME: Duration = Duration::from_secs(5);
/// The longest the warm build stays paused at a time, and how long it then runs at least.
const MAX_PAUSE: Duration = Duration::from_secs(10);
const MIN_RUN: Duration = Duration::from_secs(3);

/// What the daemon does (from the repository's settings).
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub dedup: bool,
    pub warm: bool,
    pub quiet: Duration,
    pub min_size: u64,
    pub rescan: Duration,
    /// Quarantine grace period (`aivs.dedup.grace`).
    pub grace: Duration,
    /// `aivs.enabled = false` (dedup and warm are then off too): for `describe` only.
    pub disabled: bool,
}

impl Config {
    pub fn any(&self) -> bool {
        self.dedup || self.warm
    }
}

/// Where the daemon works.
pub struct Paths<'a> {
    pub home: &'a Path,
    pub mnt: &'a Path,
    /// `<checkout>/.jj/repo`: the daemon stops when it is gone.
    pub repo: &'a Path,
    pub checkout: Option<&'a Path>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct PassInfo {
    pub at_ms: u64,
    pub full: bool,
    pub duplicates: u64,
    pub replaced: u64,
    pub bytes_reclaimed: u64,
    pub ms: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct WarmInfo {
    /// `running`, `done`, `failed`, `no_cargo` (no Cargo project: `cargowrap::cargo_roots`), `untrusted`
    pub state: String,
    #[serde(default)]
    pub inputs: String,
    #[serde(default)]
    pub started_ms: u64,
    #[serde(default)]
    pub finished_ms: u64,
    #[serde(default)]
    pub units: usize,
    #[serde(default)]
    pub secs: f64,
    #[serde(default)]
    pub error: String,
}

/// `<home>/maint.json`.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Status {
    pub pid: u32,
    pub started_ms: u64,
    pub updated_ms: u64,
    /// The settings and binary the daemon runs with (`ensure` replaces a daemon whose differ).
    pub config: String,
    /// `starting`, `scanning` (first full pass), `watching`, `stopped`
    pub state: String,
    pub dedup: bool,
    pub warm: bool,
    pub background: bool,
    /// Nothing known left to do: dedup caught up (below) and no warm running or due.
    pub caught_up: bool,
    #[serde(default)]
    pub caught_up_since_ms: Option<u64>,
    /// No change waiting for its quiet period, no rescan due, and every file left is blocked by
    /// something outside (open in a process, a busy workspace).
    pub dedup_caught_up: bool,
    pub pending: usize,
    pub retry: usize,
    pub blocked: usize,
    pub files_indexed: usize,
    #[serde(default)]
    pub totals: Totals,
    #[serde(default)]
    pub initial_pass: Option<PassInfo>,
    #[serde(default)]
    pub last_pass: Option<PassInfo>,
    #[serde(default)]
    pub last_event_ms: Option<u64>,
    /// The warm state of each base the daemon looked at.
    #[serde(default)]
    pub warms: BTreeMap<String, WarmInfo>,
    /// The warm scheduler has looked at every base at least once.
    pub warm_checked: bool,
    #[serde(default)]
    pub warming: Option<String>,
    /// The warm build is paused (SIGSTOP) while workspaces or the checkout are being written to.
    #[serde(default)]
    pub warm_paused: bool,
    #[serde(default)]
    pub stop_reason: String,
    /// Replaced files waiting in quarantine, and conflicts (quarantine.rs).
    #[serde(default)]
    pub quarantine_files: usize,
    #[serde(default)]
    pub quarantine_bytes: u64,
    #[serde(default)]
    pub quarantine_conflicts: usize,
    /// The pass running now (written every 2 s while it runs; None between passes).
    #[serde(default)]
    pub progress: Option<dedup::Progress>,
    /// Forgotten workspaces and removed bases still being deleted in the background (trash.rs).
    #[serde(default)]
    pub trash_entries: usize,
    /// The launchd job (`user/<uid>/<label>`); None if the jj command spawned the daemon itself.
    #[serde(default)]
    pub launchd: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub fn read_status(home: &Path) -> Option<Status> {
    serde_json::from_slice(&fs::read(home.join(STATUS)).ok()?).ok()
}

/// Never into a home or repository that is (being) deleted (`dedup::daemon_may_write`), and
/// never creating the home: only into an existing directory.
fn write_status(home: &Path, st: &Status) {
    let Ok(b) = serde_json::to_vec_pretty(st) else { return };
    if !home.is_dir() || !dedup::daemon_may_write() {
        return;
    }
    let p = home.join(STATUS);
    let tmp = home.join(format!("{STATUS}.tmp{}", std::process::id()));
    let _ = dedup::write_then_rename(&tmp, &p, |f| io::Write::write_all(f, &b));
}

fn open_lock(p: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new().create(true).truncate(false).write(true).open(p)
}

/// flock(LOCK_EX), blocking or not. Ok(None): held by another process.
fn try_flock(f: &fs::File, wait: bool) -> io::Result<bool> {
    let op = if wait { libc::LOCK_EX } else { libc::LOCK_EX | libc::LOCK_NB };
    // SAFETY: flock on an fd we own.
    if unsafe { libc::flock(f.as_raw_fd(), op) } != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(false);
        }
        return Err(e);
    }
    Ok(true)
}

/// Is a daemon running for `home` (it holds `maint.lock`)?
pub fn running(home: &Path) -> bool {
    let Ok(f) = open_lock(&home.join(LOCK)) else { return false };
    // Getting the lock means nobody holds it; it is released when `f` is closed.
    matches!(try_flock(&f, false), Ok(false))
}

/// The settings and binary identity a daemon runs with.
fn config_id(p: &Paths, c: &Config, exe: &Path) -> String {
    let exe_id = fs::metadata(exe).map(|m| format!("{}:{}", m.len(), m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos()))).unwrap_or_default();
    format!(
        "v2 dedup={} warm={} quiet={} min={} rescan={} grace={} hook={} mnt={} repo={} checkout={} exe={}@{exe_id}",
        c.dedup,
        c.warm,
        c.quiet.as_secs_f64(),
        c.min_size,
        c.rescan.as_secs(),
        c.grace.as_secs_f64(),
        std::env::var("AIVS_DEDUP_TEST_HOOK").unwrap_or_default(),
        p.mnt.display(),
        p.repo.display(),
        p.checkout.map(|c| c.display().to_string()).unwrap_or_default(),
        exe.display()
    )
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ensured {
    Running,
    Started(u32),
    Restarted(u32),
    Stopped,
    Off,
}

/// Make sure exactly the daemon `c` describes runs for `p.home` (none if `c` enables nothing).
pub fn ensure(p: &Paths, c: &Config) -> Result<Ensured> {
    if !p.home.is_dir() {
        return Ok(Ensured::Off);
    }
    let exe = std::env::current_exe().and_then(fs::canonicalize).context("aivs binary")?;
    let id = config_id(p, c, &exe);
    let is_ours = || read_status(p.home).is_some_and(|s| s.config == id && s.state != "stopped");
    // Fast path: running with our settings.
    if running(p.home) && (c.any() && is_ours()) {
        return Ok(Ensured::Running);
    }
    if !c.any() && !running(p.home) {
        return Ok(Ensured::Off);
    }
    let start = open_lock(&p.home.join(START_LOCK))?;
    try_flock(&start, true)?;
    let mut restarted = false;
    if running(p.home) {
        if c.any() && is_ours() {
            return Ok(Ensured::Running);
        }
        stop(p.home)?;
        if !c.any() {
            return Ok(Ensured::Stopped);
        }
        restarted = true;
    }
    if !c.any() {
        return Ok(Ensured::Off);
    }
    let log = p.home.join(LOG);
    if fs::metadata(&log).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = fs::rename(&log, p.home.join(format!("{LOG}.1")));
    }
    let out = fs::OpenOptions::new().create(true).append(true).open(&log)?;
    let text = |p: &Path| p.to_str().map(str::to_string).with_context(|| format!("{} is not UTF-8", p.display()));
    let mut argv = vec![text(&exe)?, "__aivs-maint".into()];
    let mut opt = |k: &str, v: String| argv.extend([format!("--{k}"), v]);
    opt("home", text(p.home)?);
    opt("mnt", text(p.mnt)?);
    opt("repo", text(p.repo)?);
    opt("dedup", if c.dedup { "1" } else { "0" }.into());
    opt("warm", if c.warm { "1" } else { "0" }.into());
    opt("quiet", c.quiet.as_secs_f64().to_string());
    opt("min-size", c.min_size.to_string());
    opt("rescan", c.rescan.as_secs().to_string());
    opt("grace", c.grace.as_secs_f64().to_string());
    opt("config", id.clone());
    if let Some(co) = p.checkout {
        opt("checkout", text(co)?);
    }
    let up = |pid: u32| if restarted { Ensured::Restarted(pid) } else { Ensured::Started(pid) };
    match start_with_launchd(p.home, &argv, &log, &id) {
        Ok(pid) => return Ok(up(pid)),
        Err(e) => {
            use std::io::Write as _;
            let t = now_ms();
            let _ = writeln!(&out, "[{}.{:03}] launchd did not start the maintenance daemon ({e}); starting it from the jj command instead", t / 1000, t % 1000);
        }
    }
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(&argv[1..]).env_clear().envs(crate::launchd::env_for_daemon());
    cmd.current_dir("/").stdin(std::process::Stdio::null()).stdout(out.try_clone()?).stderr(out);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("start the aivs maintenance daemon")?;
    let pid = child.id();
    let t = Instant::now();
    while t.elapsed() < START_MAX {
        // Up once it holds the lock and has written its status.
        if running(p.home) && read_status(p.home).is_some_and(|s| s.pid == pid) {
            // Reap it later: it is in its own session; this process exits long before it.
            std::mem::forget(child);
            return Ok(up(pid));
        }
        if let Ok(Some(st)) = child.try_wait() {
            anyhow::bail!("the aivs maintenance daemon exited at once ({st}); see {}", log.display());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::mem::forget(child);
    anyhow::bail!("the aivs maintenance daemon did not start within 10 s; see {}", log.display())
}

/// Start the daemon as a launchd job and wait until it is up. The caller holds `maint-start.lock`
/// and no daemon runs. After an error no job is left.
fn start_with_launchd(home: &Path, argv: &[String], log: &Path, id: &str) -> io::Result<u32> {
    let key = |s: &Status| (s.pid, s.started_ms);
    let before = read_status(home).as_ref().map(key);
    let label = crate::launchd::label(home);
    let mut argv = argv.to_vec();
    argv.extend(["--label".into(), label.clone()]);
    crate::launchd::start(home, &label, &argv, log)?;
    let t = Instant::now();
    let mut next_look = Duration::from_millis(250);
    loop {
        // Up once it holds the lock and has written its status.
        if running(home) {
            if let Some(s) = read_status(home).filter(|s| Some(key(s)) != before && s.config == id) {
                return Ok(s.pid);
            }
        }
        let err = if t.elapsed() > START_MAX {
            "it was not up within 10 s"
        } else if t.elapsed() > next_look && crate::launchd::dead(&label) {
            "it exited at once"
        } else {
            if t.elapsed() > next_look {
                next_look = t.elapsed() + Duration::from_millis(250);
            }
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        crate::launchd::remove(&label);
        return Err(io::Error::other(err));
    }
}

/// Stop the daemon of `home` (SIGTERM, then SIGKILL after 20 s).
pub fn stop(home: &Path) -> Result<()> {
    let Some(st) = read_status(home) else { return Ok(()) };
    if st.pid == 0 || !running(home) {
        return Ok(());
    }
    // SAFETY: plain kill.
    unsafe { libc::kill(st.pid as i32, libc::SIGTERM) };
    let t = Instant::now();
    while running(home) {
        if t.elapsed() > Duration::from_secs(20) {
            unsafe { libc::kill(st.pid as i32, libc::SIGKILL) };
            std::thread::sleep(Duration::from_millis(200));
            if st.launchd.is_some() {
                crate::launchd::remove(&crate::launchd::label(home)); // it couldn't do that itself
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// One line for `jj aivs status` / `jj workspace list --aivs`.
pub fn describe(home: &Path, c: &Config) -> String {
    let log = home.join(LOG);
    if running(home) && c.disabled {
        return "running, but aivs.enabled = false: the next jj command in this repository stops it".into();
    }
    if !running(home) {
        return if c.any() {
            "not running (the next jj command in this repository starts it)".into()
        } else if c.disabled {
            "off (aivs.enabled = false)".into()
        } else {
            "off (aivs.auto.dedup = false, aivs.auto.warm = false)".into()
        };
    }
    let Some(s) = read_status(home) else { return format!("running; log {}", log.display()) };
    let mut parts = vec![format!("running, pid {}", s.pid)];
    let what: Vec<&str> = [(s.dedup, "dedup"), (s.warm, "warm")].iter().filter(|x| x.0).map(|x| x.1).collect();
    parts.push(what.join(" + "));
    if let Some(p) = s.progress.as_ref().filter(|_| !s.caught_up) {
        let secs = now_ms().saturating_sub(p.started_ms) / 1000;
        let mut v = vec![format!(
            "{} pass running for {secs} s: {}",
            if p.full { if s.state == "scanning" { "first full" } else { "full" } } else { "incremental" },
            if p.paused { "paused while a command clones files".to_string() } else { p.phase.clone() }
        )];
        v.push(format!("{} files scanned", p.files_scanned));
        if p.groups_total > 0 {
            v.push(format!("{}/{} size groups", p.groups_done, p.groups_total));
        }
        v.push(format!("hashed {}, replaced {} files (~{}) so far", crate::ops::human(p.hashed_bytes), p.replaced, crate::ops::human(p.bytes_reclaimed)));
        parts.push(v.join(", "));
    }
    if s.caught_up {
        parts.push("caught up".into());
    } else if s.progress.is_some() {
    } else if s.state == "scanning" {
        parts.push("first full pass".into());
    } else {
        let mut w = vec![];
        if s.pending > 0 {
            w.push(format!("{} changes waiting for their quiet period", s.pending));
        }
        if s.retry > s.blocked {
            w.push(format!("{} files to retry", s.retry - s.blocked));
        }
        if let Some(b) = &s.warming {
            w.push(format!("warming base {b}{}", if s.warm_paused { " (paused while workspaces build)" } else { "" }));
        }
        parts.push(if w.is_empty() { "busy".into() } else { w.join(", ") });
    }
    if s.blocked > 0 {
        parts.push(format!("{} files blocked (open or in a busy workspace)", s.blocked));
    }
    parts.push(format!("replaced {} files, reclaimed ~{} since it started", s.totals.replaced, crate::ops::human(s.totals.bytes_reclaimed)));
    if s.quarantine_files > 0 {
        parts.push(format!("{} replaced files ({}) in quarantine", s.quarantine_files, crate::ops::human(s.quarantine_bytes)));
    }
    if s.trash_entries > 0 {
        parts.push(format!("deleting {} removed workspace(s)/base(s) in the background", s.trash_entries));
    }
    if s.totals.swapped_back + s.totals.quarantine_restored > 0 {
        parts.push(format!("put back {} replaced files that were written to", s.totals.swapped_back + s.totals.quarantine_restored));
    }
    for (b, w) in &s.warms {
        match w.state.as_str() {
            "done" => parts.push(format!("base {b} warm ({} units)", w.units)),
            "failed" => parts.push(format!("warming base {b} failed: {} (see {})", w.error, home.join(format!("warm-{b}.log")).display())),
            _ => {}
        }
    }
    parts.push(format!("log {}", log.display()));
    parts.join("; ")
}

// ---------------------------------------------------------------- the daemon

/// A daemon killed with SIGKILL while its warm build was paused leaves that build stopped: end it
/// (continue it so it can see the SIGTERM). Only if the process group's leader is still cargo.
fn continue_orphaned_warm(home: &Path) {
    let p = home.join(cargowrap::WARM_PGID);
    let Some(g) = fs::read_to_string(&p).ok().and_then(|s| s.trim().parse::<i32>().ok()).filter(|g| *g > 1) else { return };
    let mut name = [0u8; 256];
    // SAFETY: proc_name fills at most the buffer's size.
    let n = unsafe { libc::proc_name(g, name.as_mut_ptr() as *mut _, name.len() as u32) };
    if n > 0 && String::from_utf8_lossy(&name[..n as usize]).contains("cargo") {
        dedupwatch::log(&format!("ending the warm build (process group {g}) of a daemon that was killed"));
        // SAFETY: plain kills.
        unsafe {
            libc::kill(-g, libc::SIGTERM);
            libc::kill(-g, libc::SIGCONT);
        }
    }
    let _ = fs::remove_file(&p);
}

struct Shared {
    st: Mutex<Status>,
}

/// `aivs __aivs-maint --home H --mnt M --repo R [--checkout C] --dedup 0|1 --warm 0|1 --quiet S
/// --min-size N --rescan S --config ID [--label L]` (`--label`: run by launchd as job L)
pub fn daemon_main(fl: &std::collections::HashMap<String, String>) -> Result<()> {
    let get = |k: &str| fl.get(k).cloned().with_context(|| format!("--{k} missing"));
    let home = PathBuf::from(get("home")?);
    let mnt = PathBuf::from(get("mnt")?);
    let repo = PathBuf::from(get("repo")?);
    let checkout = fl.get("checkout").map(PathBuf::from);
    let cfg = Config {
        dedup: get("dedup")? == "1",
        warm: get("warm")? == "1",
        quiet: Duration::from_secs_f64(get("quiet")?.parse().context("--quiet")?),
        min_size: get("min-size")?.parse().context("--min-size")?,
        rescan: Duration::from_secs(get("rescan")?.parse().context("--rescan")?),
        grace: fl.get("grace").and_then(|g| g.parse::<f64>().ok()).filter(|g| g.is_finite() && *g >= 0.0).map_or(crate::quarantine::DEFAULT_GRACE, Duration::from_secs_f64),
        disabled: false,
    };
    let label = fl.get("label").cloned();
    if label.is_some() {
        let _ = fs::remove_file(home.join(crate::launchd::PLIST)); // if the command was killed before it could
        // macOS privacy protection (~/Documents, ~/Desktop, external disks) goes by the process that
        // started a program: launchd's child may be refused what the user's terminal may read. Exit
        // then; the command spawns the daemon itself.
        for d in [Some(&home), Some(&mnt), Some(&repo), checkout.as_ref()].into_iter().flatten() {
            if let Err(e) = fs::read_dir(d).and_then(|mut r| r.next().transpose()) {
                if e.kind() == io::ErrorKind::PermissionDenied {
                    anyhow::bail!("started by launchd, no access to {}: {e}", d.display());
                }
            }
        }
    }
    crate::sys::background_self();
    let _ = std::env::set_current_dir("/");
    let lock = open_lock(&home.join(LOCK))?;
    if !try_flock(&lock, false)? {
        dedupwatch::log("another maintenance daemon runs for this home; exiting");
        return Ok(());
    }
    dedup::install_signal_handlers();
    dedup::set_daemon_home(&home);
    continue_orphaned_warm(&home);
    crate::trash::spawn(&home); // what a crash or reboot left in the trash (only if there is one)
    let shared = Arc::new(Shared {
        st: Mutex::new(Status {
            pid: std::process::id(),
            started_ms: now_ms(),
            updated_ms: now_ms(),
            config: get("config")?,
            state: "starting".into(),
            dedup: cfg.dedup,
            warm: cfg.warm,
            background: true,
            warm_checked: !cfg.warm,
            launchd: label.as_deref().map(crate::launchd::target),
            ..Default::default()
        }),
    });
    write_status(&home, &shared.st.lock().unwrap());
    // From now on these must exist while the daemon runs (`rm -rf` removes some of them early).
    let mut sentinels: Vec<PathBuf> = [crate::jjext::HOME_MARK, LOCK, LOG, STATUS].iter().map(|n| home.join(n)).collect();
    sentinels.extend([home.clone(), mnt.clone(), repo.clone()]);
    sentinels.extend(["op_heads", "op_store", "store"].iter().map(|n| repo.join(n)));
    if let Some(c) = &checkout {
        sentinels.extend([c.join(".jj"), c.join(".jj/working_copy")]);
    }
    dedup::set_daemon_sentinels(sentinels);
    dedupwatch::log(&format!(
        "maintenance daemon {} started for {} (dedup {}, warm {}, quiet {:?}, min size {}, rescan every {:?}, checkout {}, {})",
        std::process::id(),
        home.display(),
        cfg.dedup,
        cfg.warm,
        cfg.quiet,
        crate::ops::human(cfg.min_size),
        cfg.rescan,
        checkout.as_ref().map(|c| c.display().to_string()).unwrap_or_else(|| "-".into()),
        label.as_deref().map_or("no launchd job".into(), |l| format!("launchd job {}", crate::launchd::target(l)))
    ));
    if label.is_some() {
        std::thread::spawn(crate::launchd::sweep);
    }
    let warm_thread = cfg.warm.then(|| {
        let (home, sh) = (home.clone(), shared.clone());
        std::thread::spawn(move || warm_loop(&home, &sh))
    });
    // While a pass runs (minutes for a big tree), the main loop doesn't write the status: this
    // thread does, every 2 s, with the pass's progress.
    let status_thread = {
        let (home, sh) = (home.clone(), shared.clone());
        std::thread::spawn(move || {
            let mut last = Instant::now();
            while !dedup::STOP.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
                if last.elapsed() < Duration::from_secs(2) {
                    continue;
                }
                last = Instant::now();
                let p = dedup::PROGRESS.lock().unwrap().clone();
                let Some(p) = p else { continue };
                if !home.is_dir() {
                    continue;
                }
                let mut st = sh.st.lock().unwrap();
                st.quarantine_files = st.quarantine_files.max(p.quarantine_files as usize);
                st.quarantine_bytes = st.quarantine_bytes.max(p.quarantine_bytes);
                st.progress = Some(p);
                st.caught_up = false;
                st.updated_ms = now_ms();
                write_status(&home, &st);
            }
        })
    };
    let alive = || home.is_dir() && repo.is_dir() && dedup::daemon_may_write();
    let r = dedup_loop(&home, &mnt, checkout.as_deref(), &cfg, &shared, &alive);
    let reason = match &r {
        Err(e) => format!("error: {e:#}"),
        Ok(s) => s.clone(),
    };
    dedup::STOP.store(true, Ordering::Relaxed);
    if let Some(t) = warm_thread {
        // Until it is gone: a warm of several Cargo projects may be between two cargo runs.
        while !t.is_finished() {
            cargowrap::kill_warm_child();
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = t.join();
    }
    let _ = status_thread.join();
    {
        let mut st = shared.st.lock().unwrap();
        st.state = "stopped".into();
        st.caught_up = false;
        st.stop_reason = reason.clone();
        st.updated_ms = now_ms();
        write_status(&home, &st); // not if the home or the repository is being deleted
    }
    dedupwatch::log(&format!("maintenance daemon stopped: {reason}"));
    if let Some(l) = &label {
        // With the lock still held: no successor's job can be loaded yet. launchd answers with a
        // SIGTERM, which changes nothing now, and forgets the job once this process is gone.
        crate::launchd::remove(l);
    }
    drop(lock);
    r.map(|_| ())
}

fn pass_info(r: &dedup::Report, full: bool) -> PassInfo {
    PassInfo { at_ms: now_ms(), full, duplicates: r.duplicates, replaced: r.replaced, bytes_reclaimed: r.bytes_reclaimed, ms: r.ms }
}

fn stop_reason() -> String {
    if dedup::STOP.load(Ordering::Relaxed) { "signal".into() } else { "the aivs home or the repository is gone".into() }
}

/// A stop signal, or the home or the repository is being deleted.
fn stopping() -> bool {
    dedup::STOP.load(Ordering::Relaxed) || dedup::daemon_gone()
}

/// Runs until a stop signal or `alive` fails; returns why it stopped.
fn dedup_loop(home: &Path, mnt: &Path, checkout: Option<&Path>, cfg: &Config, sh: &Shared, alive: &dyn Fn() -> bool) -> Result<String> {
    let opts = dedup::Opts { min_size: cfg.min_size, quiet: cfg.quiet, grace: cfg.grace, dry_run: false, include_busy: false };
    let mut w: Option<Watcher> = None;
    if cfg.dedup {
        sh.st.lock().unwrap().state = "scanning".into();
        write_status(home, &sh.st.lock().unwrap());
        let mut wt = Watcher::new(home, mnt, checkout, &opts)?;
        wt.rescan_every = Some(cfg.rescan);
        wt.idle_busy_ok = true;
        let r = match wt.full_pass() {
            Err(_) if dedup::interrupted() => return Ok(stop_reason()),
            r => r?,
        };
        dedupwatch::log(&format!("initial pass over {} roots: {}", wt.roots().len(), dedupwatch::summary(&r)));
        sh.st.lock().unwrap().initial_pass = Some(pass_info(&r, true));
        w = Some(wt);
    }
    sh.st.lock().unwrap().state = "watching".into();
    let mut last_write = Instant::now() - Duration::from_secs(60);
    let mut last_written = String::new();
    let mut last_build_check = Instant::now() - Duration::from_secs(60);
    let mut paused_since: Option<Instant> = None;
    let mut last_trash = Instant::now();
    let mut run_until: Option<Instant> = None;
    loop {
        if dedup::STOP.load(Ordering::Relaxed) {
            return Ok("signal".into());
        }
        // Every turn (at most 500 ms apart; a dozen `lstat`s).
        if !alive() {
            return Ok("the aivs home or the repository is gone".into());
        }
        if let Some(wt) = w.as_mut() {
            let stepped = match wt.step(Duration::from_millis(500)) {
                Err(_) if dedup::interrupted() => return Ok(stop_reason()),
                r => r?,
            };
            if dedup::interrupted() {
                return Ok(stop_reason());
            }
            if let Some((r, full)) = stepped {
                if std::env::var_os("AIVS_DEDUP_VERBOSE").is_some() {
                    let (p, rt, b) = wt.backlog();
                    dedupwatch::log(&format!("pass: dup {} shared {} cand {} replaced {} skipped {:?} groups {:?}; backlog pending {p} retry {rt} blocked {b} caught_up {}", r.duplicates, r.already_shared, r.candidates, r.replaced, r.skipped_files.iter().map(|s| (s.path.file_name().map(|n| n.to_string_lossy().into_owned()), s.reason.clone())).collect::<Vec<_>>(), r.groups.iter().map(|g| (g.source.file_name().map(|n| n.to_string_lossy().into_owned()), g.replace.len())).collect::<Vec<_>>(), wt.caught_up()));
                }
                if full || r.replaced > 0 || r.duplicates > 0 {
                    dedupwatch::log(&format!("{}{}", if full { "full rescan: " } else { "" }, dedupwatch::summary(&r)));
                }
                sh.st.lock().unwrap().last_pass = Some(pass_info(&r, full));
            }
        } else {
            std::thread::sleep(Duration::from_millis(500));
        }
        // Warm only while nobody builds: pause it while a build tool runs in a workspace or the
        // checkout (checked every 2 s), or files there changed within WARM_RESUME. A pause lasts at
        // most MAX_PAUSE, then the warm build runs for at least MIN_RUN: a paused cargo may hold a
        // lock (the package cache, a build directory) that the very builds it waits for need.
        let mut paused = sh.st.lock().unwrap().warm_paused;
        if sh.st.lock().unwrap().warming.is_some() {
            let files = w.as_ref().is_some_and(|wt| wt.active_within(WARM_RESUME));
            let mut want = None;
            if files {
                want = Some(true);
            } else if last_build_check.elapsed() >= Duration::from_secs(2) {
                last_build_check = Instant::now();
                let dirs = w.as_ref().map(|wt| wt.work_roots()).unwrap_or_else(|| {
                    let mut v: Vec<PathBuf> = fs::read_dir(mnt).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
                    v.extend(checkout.map(Path::to_path_buf));
                    v
                });
                let own = [fs::canonicalize(home.join("tmp")).unwrap_or_else(|_| home.join("tmp"))];
                want = Some(crate::sys::build_running_in(&dirs, &own));
            }
            if paused_since.is_some_and(|t| t.elapsed() >= MAX_PAUSE) {
                run_until = Some(Instant::now() + MIN_RUN);
            }
            if run_until.is_some_and(|t| Instant::now() < t) {
                want = Some(false);
            }
            if let Some(want) = want {
                paused = cargowrap::pause_warm_child(want);
            }
        } else {
            paused = cargowrap::pause_warm_child(false);
        }
        match (paused, paused_since) {
            (true, None) => paused_since = Some(Instant::now()),
            (false, Some(_)) => paused_since = None,
            _ => {}
        }
        let mut st = sh.st.lock().unwrap();
        if paused != st.warm_paused {
            dedupwatch::log(if paused { "warm build paused: a build runs in a workspace or the checkout" } else { "warm build resumed" });
            st.warm_paused = paused;
        }
        st.progress = None;
        if last_trash.elapsed() >= Duration::from_secs(60) {
            last_trash = Instant::now();
            st.trash_entries = crate::trash::pending(home);
            if dedup::daemon_may_write() {
                crate::trash::spawn(home);
            }
        }
        if let Some(wt) = w.as_ref() {
            let (pending, retry, blocked) = wt.backlog();
            st.pending = pending;
            st.retry = retry;
            st.blocked = blocked;
            st.files_indexed = wt.files_indexed().1;
            st.totals = wt.totals.clone();
            st.dedup_caught_up = wt.caught_up();
            st.quarantine_files = wt.quarantine.files;
            st.quarantine_bytes = wt.quarantine.bytes;
            st.quarantine_conflicts = wt.quarantine.conflicts;
            st.last_event_ms = wt.last_event.map(|t| now_ms().saturating_sub(t.elapsed().as_millis() as u64));
        } else {
            st.dedup_caught_up = true;
        }
        // Not at the instant a warm build finishes: its files (a new root, renamed into place) reach
        // the watcher with the FSEvents latency, and only then are they pending.
        let warm_settled = st.warms.values().all(|w| now_ms().saturating_sub(w.finished_ms) >= 1500);
        let caught_up = st.dedup_caught_up && st.warm_checked && st.warming.is_none() && warm_settled;
        if caught_up && !st.caught_up {
            st.caught_up_since_ms = Some(now_ms());
            dedupwatch::log(&format!("caught up (replaced {} files, reclaimed ~{} so far)", st.totals.replaced, crate::ops::human(st.totals.bytes_reclaimed)));
        } else if !caught_up {
            st.caught_up_since_ms = None;
        }
        st.caught_up = caught_up;
        // Write on any change of what a reader waits for, and every 5 s.
        let key = format!(
            "{} {} {} {} {:?} {} {} {} {} {}",
            st.caught_up,
            st.pending,
            st.retry,
            st.state,
            st.warming,
            st.totals.replaced,
            st.warms.len(),
            st.warm_paused,
            st.quarantine_files,
            st.quarantine_conflicts
        );
        if key != last_written || last_write.elapsed() >= Duration::from_secs(5) {
            st.updated_ms = now_ms();
            write_status(home, &st);
            last_written = key;
            last_write = Instant::now();
        }
    }
}

/// The warm scheduler: every 20 s (and at once), warm each trusted base whose warm build is
/// missing or stale.
fn warm_loop(home: &Path, sh: &Shared) {
    let exe = std::env::current_exe().and_then(fs::canonicalize).unwrap_or_else(|_| PathBuf::from("aivs"));
    // `rustc -vV` per base tree, refreshed every 10 min (a toolchain update changes it).
    let mut vv: BTreeMap<String, (Instant, i64, String)> = BTreeMap::new();
    let mut failed: BTreeMap<String, (String, Instant)> = BTreeMap::new();
    loop {
        if stopping() {
            return;
        }
        for b in crate::base::list_bases(home).unwrap_or_default() {
            if stopping() {
                return;
            }
            let set = |info: WarmInfo| {
                sh.st.lock().unwrap().warms.insert(b.clone(), info);
            };
            let Ok(h) = crate::base::read_header(home, &b) else { continue };
            let tree = crate::ops::base_tree_dir(home, &b);
            if !h.trusted {
                set(WarmInfo { state: "untrusted".into(), ..Default::default() });
                continue;
            }
            if cargowrap::cargo_roots(&tree).is_empty() {
                set(WarmInfo { state: "no_cargo".into(), ..Default::default() });
                continue;
            }
            let v = match vv.get(&b) {
                Some((t, created, v)) if t.elapsed() < Duration::from_secs(600) && *created == h.created => v.clone(),
                _ => {
                    let v = cargowrap::rustc_version_in(&tree);
                    vv.insert(b.clone(), (Instant::now(), h.created, v.clone()));
                    v
                }
            };
            let inputs = cargowrap::warm_inputs(home, &b, &tree, Some(&v));
            let cur = cargowrap::read_warm_state(home, &b);
            if cur.as_ref().is_some_and(|c| c.inputs == inputs) {
                let mut st = sh.st.lock().unwrap();
                let e = st.warms.entry(b.clone()).or_default();
                if e.state != "done" {
                    e.state = "done".into();
                    e.inputs = inputs;
                }
                continue;
            }
            if failed.get(&b).is_some_and(|(i, t)| *i == inputs && t.elapsed() < Duration::from_secs(3600)) {
                continue;
            }
            if !dedup::daemon_may_write() {
                return;
            }
            let Ok(Some(_lock)) = cargowrap::warm_lock(home, false) else { continue }; // another warm runs
            let state = WarmState { inputs: inputs.clone(), tests: cur.as_ref().is_some_and(|c| c.tests), cargo_args: cur.map(|c| c.cargo_args).unwrap_or_default() };
            let started = now_ms();
            set(WarmInfo { state: "running".into(), inputs: inputs.clone(), started_ms: started, ..Default::default() });
            sh.st.lock().unwrap().warming = Some(b.clone());
            dedupwatch::log(&format!("warming base {b} (cargo build{} at background priority; log {})", if state.tests { ", cargo test --no-run" } else { "" }, home.join(format!("warm-{b}.log")).display()));
            let log = fs::File::create(home.join(format!("warm-{b}.log")));
            let state_json = serde_json::to_string(&state).unwrap_or_default();
            let r = match &log {
                Ok(log) => cargowrap::warm_locked(&cargowrap::Warm {
                    home,
                    base: &b,
                    tree: &tree,
                    exe: &exe,
                    tests: state.tests,
                    cargo_args: &state.cargo_args,
                    background: true,
                    log: Some(log),
                    state: Some(&state_json),
                }),
                Err(e) => Err(io::Error::other(e.to_string())),
            };
            let finished = now_ms();
            let info = match r {
                Ok((n, t)) => {
                    dedupwatch::log(&format!("warmed base {b}: {n} dependency units in {t:.1?}"));
                    failed.remove(&b);
                    WarmInfo { state: "done".into(), inputs, started_ms: started, finished_ms: finished, units: n, secs: t.as_secs_f64(), error: String::new() }
                }
                Err(e) if stopping() => {
                    dedupwatch::log(&format!("warming base {b} interrupted: {e}"));
                    return;
                }
                Err(e) => {
                    dedupwatch::log(&format!("warming base {b} failed: {e}"));
                    failed.insert(b.clone(), (inputs.clone(), Instant::now()));
                    WarmInfo { state: "failed".into(), inputs, started_ms: started, finished_ms: finished, error: e.to_string(), ..Default::default() }
                }
            };
            set(info);
            sh.st.lock().unwrap().warming = None;
        }
        sh.st.lock().unwrap().warm_checked = true;
        for _ in 0..40 {
            if stopping() {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}
