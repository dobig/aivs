//! Agent mode: jj for non-interactive callers (AI agents, scripts, CI). See docs/agent.md.
//!
//! * **Detection.** Agent mode is on when stdin or stdout is not a terminal, or `AIVS_AGENT=1`;
//!   `AIVS_AGENT=0` turns it off.
//! * **Never block.** In agent mode the text editor (`JJ_EDITOR`, which overrides every config
//!   file), the diff editor and the merge editor (`ui.diff-editor` / `ui.merge-editor`, a default
//!   config layer; a config file that sets them is overridden by re-executing once with `--config`)
//!   are a stub (`<exe> __aivs-agent-stub`) that exits at once with [`STUB_EXIT`], and the pager is
//!   off. The resulting jj error is mapped to `interaction_required` with a concrete command to
//!   use instead (`-m <message>`, file arguments, `--tool`).
//! * **Errors as JSON.** With `--json`, or in agent mode, a failing command prints exactly one
//!   JSON object on stderr, `{"error":{"code","message","hint","suggested_command",...}}`, and
//!   exits with a fixed code per category ([`ExitCategory`]). Errors raised before a command runs
//!   (argument parsing, config) are caught by capturing stderr until the command is dispatched.
//! * **Stale working copies** are recovered automatically (`aivs.auto-update-stale`, default: on
//!   in agent mode) without losing unsnapshotted changes (`jjext::recover_stale`).

use jj_cli::command_error::{CommandError, CommandErrorKind, ErrorHint};
use jj_cli::formatter::PlainTextFormatter;
use jj_lib::config::{ConfigLayer, ConfigSource, ConfigValue};
use serde_json::{json, Value};
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::os::fd::{FromRawFd as _, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Exit status of the editor stub; jj reports it as "exited with exit status: 86".
pub const STUB_EXIT: i32 = 86;
/// Name of the diff/merge tool that stands for "no interactive tool in agent mode".
pub const BLOCKED_TOOL: &str = "aivs-agent-blocked";
const REEXEC_ENV: &str = "AIVS_AGENT_REEXEC";
/// Original `JJ_EDITOR` (restored for commands run by `jj workspace run`).
const ORIG_EDITOR_ENV: &str = "AIVS_ORIG_JJ_EDITOR";
const INJECTED_ENV: &str = "AIVS_INJECTED_JJ_EDITOR";

static AGENT: AtomicBool = AtomicBool::new(false);
static JSON: AtomicBool = AtomicBool::new(false);
static DISPATCHED: AtomicBool = AtomicBool::new(false);
/// This process is the result of the one re-exec (never re-exec again).
static REEXECED: AtomicBool = AtomicBool::new(false);
static EXIT_OVERRIDE: AtomicI32 = AtomicI32::new(-1);
static STALE: Mutex<Option<Value>> = Mutex::new(None);

pub fn agent() -> bool {
    AGENT.load(Ordering::Relaxed)
}

/// `--json` was given.
pub fn json() -> bool {
    JSON.load(Ordering::Relaxed)
}

/// Errors are printed as JSON (agent mode or `--json`).
pub fn json_errors() -> bool {
    agent() || json()
}

fn env_flag(name: &str) -> Option<bool> {
    match std::env::var(name).ok()?.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn detect() -> bool {
    env_flag("AIVS_AGENT").unwrap_or_else(|| !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal())
}

fn exe() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "jj".into())
}

/// `--json` anywhere before a `--` separator (the exact value comes from the parsed arguments).
fn json_in_args() -> bool {
    std::env::args_os().skip(1).take_while(|a| a != "--").any(|a| a == "--json")
}

/// Called once before the jj CLI starts. Returns the extra default config layer for agent mode.
pub fn init() -> Option<ConfigLayer> {
    if std::env::var_os(REEXEC_ENV).is_some() {
        REEXECED.store(true, Ordering::Relaxed);
        // SAFETY: single-threaded (start of main).
        unsafe { std::env::remove_var(REEXEC_ENV) };
    }
    let agent = detect();
    AGENT.store(agent, Ordering::Relaxed);
    JSON.store(json_in_args(), Ordering::Relaxed);
    if json_errors() {
        capture_stderr();
    }
    if !agent {
        return None;
    }
    let exe = exe();
    if std::env::var_os(INJECTED_ENV).is_none() {
        // SAFETY: single-threaded (start of main).
        unsafe {
            if let Some(orig) = std::env::var_os("JJ_EDITOR") {
                std::env::set_var(ORIG_EDITOR_ENV, orig);
            }
            std::env::set_var("JJ_EDITOR", format!("{exe} __aivs-agent-stub editor"));
            std::env::set_var(INJECTED_ENV, "1");
        }
    }
    let mut layer = ConfigLayer::empty(ConfigSource::Default);
    let set = |l: &mut ConfigLayer, k: &[&str], v: ConfigValue| l.set_value(k, v).expect("valid agent config");
    set(&mut layer, &["ui", "diff-editor"], BLOCKED_TOOL.into());
    set(&mut layer, &["ui", "merge-editor"], BLOCKED_TOOL.into());
    set(&mut layer, &["ui", "paginate"], "never".into());
    set(&mut layer, &["merge-tools", BLOCKED_TOOL, "program"], exe.as_str().into());
    set(&mut layer, &["merge-tools", BLOCKED_TOOL, "edit-args"], ConfigValue::from_iter(["__aivs-agent-stub", "diff-editor", "$left", "$right"]));
    set(&mut layer, &["merge-tools", BLOCKED_TOOL, "merge-args"], ConfigValue::from_iter(["__aivs-agent-stub", "merge-editor", "$output"]));
    Some(layer)
}

/// Undo the agent-mode environment for a command started by `jj workspace run`.
pub fn restore_child_env(c: &mut std::process::Command) {
    if std::env::var_os(INJECTED_ENV).is_some() {
        c.env_remove(INJECTED_ENV);
        match std::env::var_os(ORIG_EDITOR_ENV) {
            Some(v) => c.env("JJ_EDITOR", v).env_remove(ORIG_EDITOR_ENV),
            None => c.env_remove("JJ_EDITOR"),
        };
    }
}

/// Same, for the current process before it execs a user command.
pub fn restore_env_for_exec() {
    if std::env::var_os(INJECTED_ENV).is_some() {
        // SAFETY: called right before exec.
        unsafe {
            std::env::remove_var(INJECTED_ENV);
            match std::env::var_os(ORIG_EDITOR_ENV) {
                Some(v) => {
                    std::env::set_var("JJ_EDITOR", v);
                    std::env::remove_var(ORIG_EDITOR_ENV);
                }
                None => std::env::remove_var("JJ_EDITOR"),
            }
        }
    }
}

/// `__aivs-agent-stub <kind> ...`: stands in for an interactive editor; never reads stdin.
pub fn stub() -> std::process::ExitCode {
    std::process::ExitCode::from(STUB_EXIT as u8)
}

// ---------------------------------------------------------------- stderr capture

struct Capture {
    saved: RawFd,
    buf: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
}

static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);

/// Until the command is dispatched, stderr goes to a buffer: if the CLI fails before that
/// (bad arguments, bad config), the text becomes a JSON error.
fn capture_stderr() {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: plain fd syscalls on fds we own.
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return;
        }
        let saved = libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3);
        if saved < 0 || libc::dup2(fds[1], 2) < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            if saved >= 0 {
                libc::close(saved);
            }
            return;
        }
        libc::close(fds[1]);
        let mut rd = std::fs::File::from_raw_fd(fds[0]);
        let buf = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let (b, d) = (buf.clone(), done.clone());
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match rd.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => b.lock().unwrap().extend_from_slice(&chunk[..n]),
                }
            }
            d.store(true, Ordering::SeqCst);
        });
        *CAPTURE.lock().unwrap() = Some(Capture { saved, buf, done });
    }
}

/// Restore stderr; returns what was written meanwhile.
fn release_stderr() -> Option<Vec<u8>> {
    let c = CAPTURE.lock().unwrap().take()?;
    let _ = std::io::stderr().flush();
    // SAFETY: restoring the fd we saved.
    unsafe {
        libc::dup2(c.saved, 2);
        libc::close(c.saved);
    }
    // The pipe has no writer left (unless a child inherited it): wait for EOF briefly.
    let t = Instant::now();
    while !c.done.load(Ordering::SeqCst) && t.elapsed() < Duration::from_millis(200) {
        std::thread::sleep(Duration::from_micros(200));
    }
    let v = std::mem::take(&mut *c.buf.lock().unwrap());
    Some(v)
}

/// Capture fd 1 and fd 2 while `f` runs (`--json` on a command without its own JSON output).
pub struct Captured {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub struct FdCapture {
    saved: [RawFd; 2],
    bufs: [Arc<Mutex<Vec<u8>>>; 2],
    done: [Arc<AtomicBool>; 2],
}

pub fn capture_fds() -> Option<FdCapture> {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let mut saved = [-1; 2];
    let mut bufs: Vec<Arc<Mutex<Vec<u8>>>> = vec![];
    let mut done: Vec<Arc<AtomicBool>> = vec![];
    for (i, fd) in [1, 2].into_iter().enumerate() {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: plain fd syscalls on fds we own.
        unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
                return None;
            }
            saved[i] = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
            libc::dup2(fds[1], fd);
            libc::close(fds[1]);
            let mut rd = std::fs::File::from_raw_fd(fds[0]);
            let b = Arc::new(Mutex::new(Vec::new()));
            let d = Arc::new(AtomicBool::new(false));
            let (b2, d2) = (b.clone(), d.clone());
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                loop {
                    match rd.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => b2.lock().unwrap().extend_from_slice(&chunk[..n]),
                    }
                }
                d2.store(true, Ordering::SeqCst);
            });
            bufs.push(b);
            done.push(d);
        }
    }
    Some(FdCapture { saved, bufs: [bufs[0].clone(), bufs[1].clone()], done: [done[0].clone(), done[1].clone()] })
}

impl FdCapture {
    pub fn finish(self) -> Captured {
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        for (i, fd) in [1, 2].into_iter().enumerate() {
            // SAFETY: restoring the fds we saved.
            unsafe {
                libc::dup2(self.saved[i], fd);
                libc::close(self.saved[i]);
            }
        }
        let t = Instant::now();
        while !(self.done[0].load(Ordering::SeqCst) && self.done[1].load(Ordering::SeqCst)) && t.elapsed() < Duration::from_millis(500) {
            std::thread::sleep(Duration::from_micros(200));
        }
        Captured {
            stdout: std::mem::take(&mut *self.bufs[0].lock().unwrap()),
            stderr: std::mem::take(&mut *self.bufs[1].lock().unwrap()),
        }
    }
}

// ---------------------------------------------------------------- dispatch-time setup

/// Top config layer that defines `key`.
fn top_source(cfg: &jj_lib::config::StackedConfig, key: &'static str) -> Option<ConfigSource> {
    cfg.layers().iter().rev().find(|l| matches!(l.look_up_item(key), Ok(Some(_)))).map(|l| l.source)
}

/// Called when the command is dispatched: replays early stderr, sets `--json`, and in agent mode
/// makes sure no config file brings back an interactive tool or the pager.
pub fn on_dispatch(ui: &mut jj_cli::ui::Ui, helper: &jj_cli::cli_util::CommandHelper) -> Result<(), CommandError> {
    DISPATCHED.store(true, Ordering::SeqCst);
    if let Some(early) = release_stderr() {
        let _ = std::io::stderr().write_all(&early);
    }
    JSON.store(json_flag(helper.matches()), Ordering::Relaxed);
    if !agent() {
        return Ok(());
    }
    let cfg = helper.settings().config();
    // A diff/merge editor set in a config file (user, repo, workspace) would win over our default
    // layer: re-execute once with `--config` (command-line config still wins: it comes later).
    let from_file = |k: &'static str| matches!(top_source(cfg, k), Some(ConfigSource::User | ConfigSource::Repo | ConfigSource::Workspace | ConfigSource::System | ConfigSource::EnvBase));
    // Only commands that can open a diff or merge editor need it.
    let may_open_tool = matches!(
        helper.matches().subcommand_name(),
        Some("split" | "squash" | "commit" | "restore" | "diffedit" | "resolve" | "absorb")
    );
    if may_open_tool && (from_file("ui.diff-editor") || from_file("ui.merge-editor")) && !REEXECED.load(Ordering::Relaxed) {
        reexec_with_blocked_tools();
    }
    if top_source(cfg, "ui.paginate") != Some(ConfigSource::CommandArg) {
        let mut c = cfg.clone();
        let mut l = ConfigLayer::empty(ConfigSource::CommandArg);
        l.set_value("ui.paginate", "never").expect("valid");
        c.add_layer(l);
        ui.reset(&c)?;
    }
    Ok(())
}

fn reexec_with_blocked_tools() {
    use std::os::unix::process::CommandExt as _;
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let argv0 = args.remove(0);
    // At the end (before a `--`): a `--config` given after the subcommand replaces the ones given
    // before it, so ours must come last to survive.
    let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
    args.splice(at..at, [format!("--config=ui.diff-editor={BLOCKED_TOOL}").into(), format!("--config=ui.merge-editor={BLOCKED_TOOL}").into()]);
    let mut c = std::process::Command::new("/proc/self/exe");
    c.arg0(argv0).args(args).env(REEXEC_ENV, "1");
    let e = c.exec();
    eprintln!("aivs: re-exec failed ({e}); continuing");
}

fn json_flag(m: &clap::ArgMatches) -> bool {
    let mut m = m;
    loop {
        if matches!(m.try_get_one::<bool>("aivs_json"), Ok(Some(true))) {
            return true;
        }
        match m.subcommand() {
            Some((_, sm)) => m = sm,
            None => return false,
        }
    }
}

// ---------------------------------------------------------------- stale recovery record

pub fn set_stale_recovered(v: Value) {
    *STALE.lock().unwrap() = Some(v);
}

/// `null`, or what the automatic stale-working-copy recovery did during this command.
pub fn stale_recovered() -> Value {
    STALE.lock().unwrap().clone().unwrap_or(Value::Null)
}

// ---------------------------------------------------------------- errors

/// Error categories and their exit codes (stable; see docs/agent.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCategory {
    User = 1,
    Usage = 2,
    Interaction = 4,
    Conflict = 5,
    Concurrency = 6,
    NotFound = 7,
    Aivs = 8,
    Git = 9,
    Internal = 255,
}

impl ExitCategory {
    /// Stable snake_case name, the `category` field of the JSON error.
    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Usage => "usage",
            Self::Interaction => "interaction",
            Self::Conflict => "conflict",
            Self::Concurrency => "concurrency",
            Self::NotFound => "not_found",
            Self::Aivs => "aivs",
            Self::Git => "git",
            Self::Internal => "internal",
        }
    }
}

/// An error with a stable code, raised by aivs' own commands.
#[derive(Debug)]
pub struct AgentError {
    pub code: &'static str,
    pub category: ExitCategory,
    pub message: String,
    pub hint: Option<String>,
    pub suggested: Option<String>,
    pub details: Option<Value>,
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AgentError {}

pub fn coded(code: &'static str, category: ExitCategory, message: impl Into<String>) -> AgentError {
    AgentError { code, category, message: message.into(), hint: None, suggested: None, details: None }
}

impl AgentError {
    pub fn hint(mut self, h: impl Into<String>) -> Self {
        self.hint = Some(h.into());
        self
    }
    pub fn suggest(mut self, s: impl Into<String>) -> Self {
        self.suggested = Some(s.into());
        self
    }
    pub fn details(mut self, d: Value) -> Self {
        self.details = Some(d);
        self
    }
    pub fn into_cmd(self) -> CommandError {
        let hint = self.hint.clone();
        let e = jj_cli::command_error::user_error(self);
        match hint {
            Some(h) => e.hinted(h),
            None => e,
        }
    }
}

fn hint_text(h: &ErrorHint) -> String {
    match h {
        ErrorHint::PlainText(s) => s.clone(),
        ErrorHint::Formatted(r) => {
            let mut v = vec![];
            let _ = r.replay(&mut PlainTextFormatter::new(&mut v));
            String::from_utf8_lossy(&v).trim_end().to_string()
        }
    }
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:@=+,%^".contains(&b)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// The command line as typed, with `jj` as the program name, minus `drop` arguments.
fn command_line(args: &[String], drop: &[&str]) -> String {
    let mut out = vec!["jj".to_string()];
    let mut skip_next = false;
    for a in args.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if drop.contains(&a.as_str()) {
            continue;
        }
        if a == "--tool" {
            skip_next = true;
            continue;
        }
        if a.starts_with("--tool=") || (a.starts_with("--config=ui.") && a.ends_with(BLOCKED_TOOL)) {
            continue;
        }
        out.push(shell_quote(a));
    }
    out.join(" ")
}

/// Subcommand path, e.g. ["workspace", "add"].
fn subcommand_path(m: &clap::ArgMatches) -> Vec<String> {
    let mut v = vec![];
    let mut m = m;
    while let Some((n, sm)) = m.subcommand() {
        v.push(n.to_string());
        m = sm;
    }
    v
}

struct Mapped {
    code: &'static str,
    category: ExitCategory,
    hint: Option<String>,
    suggested: Option<String>,
}

fn interaction(args: &[String], sub: &[String], what: &str) -> Mapped {
    let top = sub.first().map(String::as_str).unwrap_or("");
    let interactive = ["-i", "--interactive"];
    let (hint, suggested) = match (what, top) {
        ("editor", "describe" | "commit" | "split" | "squash" | "new" | "metaedit" | "duplicate") => (
            format!("jj would open an editor for the commit message; there is no terminal (agent mode). Pass the message with -m{}.", if top == "squash" { " (or --use-destination-message)" } else { "" }),
            format!("{} -m \"<message>\"", command_line(args, &interactive)),
        ),
        ("editor", "config") => (
            "jj would open an editor on the config file; set values directly.".into(),
            format!("jj config set {} <name> <value>", if args.iter().any(|a| a == "--user") { "--user" } else { "--repo" }),
        ),
        ("editor", _) => ("jj would open a text editor; there is no terminal (agent mode).".into(), format!("{} -m \"<message>\"", command_line(args, &[]))),
        ("diff-editor", "split") => (
            "jj split would open a diff editor to pick the changes; name the files for the first commit instead.".into(),
            format!("{} -m \"<message>\" <FILESETS>", command_line(args, &interactive)),
        ),
        ("diff-editor", "commit") => (
            "jj commit -i would open a diff editor; name the files for the commit instead.".into(),
            format!("{} -m \"<message>\" <FILESETS>", command_line(args, &interactive)),
        ),
        ("diff-editor", "squash" | "restore" | "absorb") => (
            format!("jj {top} -i would open a diff editor; select the changes with file arguments instead."),
            format!("{} <FILESETS>", command_line(args, &interactive)),
        ),
        ("diff-editor", "diffedit") => (
            "jj diffedit needs an interactive diff editor; edit the files in the working copy, or use `jj restore`.".into(),
            "jj restore --from <REVSET> --into @ <FILESETS>".into(),
        ),
        ("diff-editor", _) => ("jj would open an interactive diff editor; there is no terminal (agent mode).".into(), format!("{} <FILESETS>", command_line(args, &interactive))),
        ("merge-editor", _) => (
            "jj resolve would open a merge editor; pick a side with a built-in tool, or edit the conflict markers in the file and run `jj st`.".into(),
            format!("{} --tool :ours <PATH>", command_line(args, &[])),
        ),
        _ => (
            "jj would prompt for input; there is no terminal (agent mode). Pass the choice as an argument.".into(),
            command_line(args, &[]),
        ),
    };
    Mapped { code: "interaction_required", category: ExitCategory::Interaction, hint: Some(hint), suggested: Some(suggested) }
}

fn classify(err: &CommandError, args: &[String], sub: &[String]) -> Mapped {
    let mut text = err.error.to_string();
    let mut src = err.error.source();
    while let Some(s) = src {
        text.push('\n');
        text.push_str(&s.to_string());
        src = s.source();
    }
    let t = text.as_str();
    let m = |code, category| Mapped { code, category, hint: None, suggested: None };
    let marker = format!("exit status: {STUB_EXIT}");
    if t.contains("__aivs-agent-stub editor") || (t.contains(&marker) && (t.contains("ditor") && !t.contains("Tool exited"))) {
        return interaction(args, sub, "editor");
    }
    if t.contains(&marker) && t.contains("Tool exited") {
        let what = if sub.first().map(String::as_str) == Some("resolve") { "merge-editor" } else { "diff-editor" };
        return interaction(args, sub, what);
    }
    if t.contains("Cannot prompt for input") || t.contains("Prompt canceled by EOF") || t.contains("not connected to a terminal") {
        return interaction(args, sub, "prompt");
    }
    match err.kind {
        CommandErrorKind::Cli => return m("invalid_arguments", ExitCategory::Usage),
        CommandErrorKind::Config => return m("config_error", ExitCategory::Usage),
        _ => {}
    }
    let l = t.to_ascii_lowercase();
    let rules: &[(&[&str], &'static str, ExitCategory)] = &[
        (&["working copy is stale", "sibling of the working copy's operation", "could not read working copy's operation"], "working_copy_stale", ExitCategory::Concurrency),
        (&["concurrent checkout", "concurrent modification", "failed to lock", "lock"], "concurrent_modification", ExitCategory::Concurrency),
        (&["there is no jj repo", "no jj repo in"], "not_a_repo", ExitCategory::NotFound),
        (&["no such workspace", "workspace named"], "workspace_not_found", ExitCategory::NotFound),
        (&["no such bookmark", "bookmark"], "bookmark_not_found", ExitCategory::NotFound),
        (&["revision `", "revision \""], "revision_not_found", ExitCategory::NotFound),
        (&["doesn't exist", "does not exist", "no such path", "no matching entries"], "not_found", ExitCategory::NotFound),
        (&["is immutable"], "immutable_commit", ExitCategory::User),
        (&["failed to parse", "syntax error", "invalid revset", "function `", "revset"], "invalid_revset", ExitCategory::Usage),
        (&["git push", "failed to push", "git remote", "git process failed", "git fetch"], "git_error", ExitCategory::Git),
        (&["aivs", "daemon", "mount"], "aivs_error", ExitCategory::Aivs),
    ];
    let kw_hits = |kws: &[&str]| kws.iter().any(|k| l.contains(k));
    for (kws, code, cat) in rules {
        // "bookmark"/"lock"/"revset" alone are too broad: require a negative word with them.
        let needs_neg = matches!(*code, "bookmark_not_found" | "concurrent_modification" | "invalid_revset");
        if kw_hits(kws) && (!needs_neg || ["doesn't exist", "does not exist", "no such", "not found", "failed", "error", "invalid", "conflict", "concurrent", "timed out", "timeout"].iter().any(|n| l.contains(n))) {
            if *code == "bookmark_not_found" && !(l.contains("doesn't exist") || l.contains("no such") || l.contains("not found") || l.contains("does not exist")) {
                continue;
            }
            return m(code, *cat);
        }
    }
    match err.kind {
        CommandErrorKind::Internal => m("internal_error", ExitCategory::Internal),
        _ => m("user_error", ExitCategory::User),
    }
}

/// The JSON error object for `err` (also used by tests of the mapping).
pub fn error_json(err: &CommandError, args: &[String], matches: &clap::ArgMatches) -> (Value, i32) {
    let sub = subcommand_path(matches);
    let hints: Vec<String> = err.hints.iter().map(hint_text).collect();
    let mut causes = vec![];
    let mut src = err.error.source();
    while let Some(s) = src {
        causes.push(s.to_string());
        src = s.source();
    }
    let (code, category, hint, suggested, details, message) = match err.error.downcast_ref::<AgentError>() {
        Some(a) => (a.code, a.category, a.hint.clone().or_else(|| hints.first().cloned()), a.suggested.clone(), a.details.clone(), a.message.clone()),
        None => {
            let mm = classify(err, args, &sub);
            let hint = mm.hint.or_else(|| (!hints.is_empty()).then(|| hints.join("\n")));
            let suggested = mm.suggested.or_else(|| hints.iter().find_map(|h| extract_command(h)));
            (mm.code, mm.category, hint, suggested, None, err.error.to_string())
        }
    };
    let mut e = json!({
        "code": code,
        "category": category.name(),
        "exit_code": category as i32,
        "message": message.trim_end(),
        "hint": hint,
        "suggested_command": suggested,
    });
    if !causes.is_empty() {
        e["causes"] = json!(causes);
    }
    if let Some(d) = details {
        e["details"] = d;
    }
    if !sub.is_empty() {
        e["command"] = json!(sub.join(" "));
    }
    let st = stale_recovered();
    if !st.is_null() {
        e["stale_recovered"] = st;
    }
    (json!({ "error": e }), category as i32)
}

/// First `` `jj ...` `` in a hint.
fn extract_command(h: &str) -> Option<String> {
    let mut it = h.split('`');
    it.next()?;
    while let Some(c) = it.next() {
        if c.starts_with("jj ") {
            return Some(c.to_string());
        }
        it.next();
    }
    None
}

/// Print a failed command's error as JSON and make the process exit with the category's code.
/// Returns the error to hand back to jj (silent: jj prints nothing for it).
pub fn report_error(err: CommandError, helper: &jj_cli::cli_util::CommandHelper) -> CommandError {
    if matches!(err.kind, CommandErrorKind::BrokenPipe) {
        return err;
    }
    let (v, code) = error_json(&err, helper.string_args(), helper.matches());
    let _ = writeln!(std::io::stderr(), "{v}");
    EXIT_OVERRIDE.store(code, Ordering::SeqCst);
    CommandError::new(CommandErrorKind::BrokenPipe, "reported as JSON")
}

/// Final exit code: a JSON-reported error's code, or a JSON error for a failure before dispatch.
pub fn finish(code: u8) -> std::process::ExitCode {
    let o = EXIT_OVERRIDE.load(Ordering::SeqCst);
    if o >= 0 {
        return std::process::ExitCode::from(o as u8);
    }
    let early = release_stderr();
    if !DISPATCHED.load(Ordering::SeqCst) && code != 0 && json_errors() {
        let text = String::from_utf8_lossy(early.as_deref().unwrap_or_default()).to_string();
        let msg = text
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim_start_matches("error: ").trim_start_matches("Error: ").trim_start_matches("Config error: ").to_string())
            .unwrap_or_else(|| "jj failed before running the command".into());
        let (cde, cat) = if text.contains("Config error") { ("config_error", ExitCategory::Usage) } else if text.contains("no jj repo") { ("not_a_repo", ExitCategory::NotFound) } else if code == 2 { ("invalid_arguments", ExitCategory::Usage) } else { ("user_error", ExitCategory::User) };
        let v = json!({"error": {
            "code": cde,
            "category": cat.name(),
            "exit_code": cat as i32,
            "message": msg,
            "hint": text.lines().find(|l| l.trim_start().starts_with("Hint:") || l.trim_start().starts_with("tip:")).map(|l| l.trim().to_string()),
            "suggested_command": text.lines().find_map(|l| l.trim().strip_prefix("Usage: ").map(|u| u.split_whitespace().skip(1).fold("jj".to_string(), |a, w| a + " " + w))),
            "details": {"stderr": text},
        }});
        let _ = writeln!(std::io::stderr(), "{v}");
        return std::process::ExitCode::from(cat as u8);
    }
    if let Some(e) = early {
        let _ = std::io::stderr().write_all(&e);
    }
    std::process::ExitCode::from(code)
}

/// Print one JSON document on stdout.
pub fn print_json(ui: &jj_cli::ui::Ui, v: &Value) -> Result<(), CommandError> {
    let mut out = ui.stdout();
    writeln!(out, "{}", serde_json::to_string(v).unwrap())?;
    Ok(())
}
