//! Path-independent cargo builds in reflink workspaces (docs/jj-dist.md §12).
//!
//! Reflink workspaces live at `<mnt>/<name>`, each at its own absolute path. rustc puts that path
//! into every crate it compiles: cargo runs rustc in the workspace root, and the working directory
//! is a tracked option that goes into each crate's hash (SVH), debug info and dylib install names.
//! So two workspaces building the same code produce different bytes, and `jj aivs dedup` can't
//! share them.
//!
//! `install` writes `<mnt>/.cargo/config.toml`, which cargo finds for any build below `<mnt>` (cargo
//! reads `.cargo/config.toml` in every parent directory). It is outside every workspace, so `jj st`
//! and `git status` don't see it, and the main checkout is not affected. The config sets
//! `build.rustc-wrapper` to `<mnt>/.cargo/aivs-rustc`, a shell script that runs `aivs __aivs-rustc`
//! (or plain rustc if aivs is gone). cargo does not include the wrapper in its fingerprints, so
//! adding it doesn't rebuild anything. The wrapper (`run`):
//!
//! * adds `--remap-path-prefix=<ws>=.`: outputs name paths relative to the workspace root, the same
//!   in every workspace. Debuggers started in the workspace find its own sources. On Apple targets
//!   linked outputs also get `-oso_prefix <ws>/` (relative debug-map paths) and proc-macro dylibs a
//!   fixed install name (not with a custom `-C linker`/`linker-flavor`).
//! * reuses non-local units (registry/git dependencies) compiled by a *trusted donor*: if the donor
//!   compiled the same unit with the same command line and environment, from inputs (sources,
//!   dep-info files, `--extern` crates, linked transitive crates) whose BLAKE3 hashes match this
//!   workspace's files now, its outputs are cloned (APFS clone: no space) instead of running rustc.
//!   Every compile the wrapper runs records that information next to its outputs
//!   (`.aivs-rustc-<crate><extra>.json`), unless an output contains the workspace's path.
//!
//! Trust: a donor's record and outputs were written by whoever ran its build. Trusted donors are
//! the dependency builds of bases the user imported from their own checkout (`jj aivs init`,
//! `jj aivs import` of a directory outside the workspaces), made by `jj aivs warm` into
//! `<home>/bases/<base>.warm/`, outside every workspace. Agent workspaces, and bases snapshotted
//! from them, are donors only with `aivs.cargo.reuse-from-workspaces = true` ("every workspace
//! trusts every other one").

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

/// First line of the files we write; we only overwrite or remove files that start with it.
const MARK: &str = "# Written by aivs";
pub const SCRIPT: &str = "aivs-rustc";
const SIDECAR_PREFIX: &str = ".aivs-rustc-";
const TMP_PREFIX: &str = ".aivs-tmp";
const KEY_VERSION: &str = "aivs-rustc-v4";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    /// `--remap-path-prefix=<ws>=.` (and the Apple link arguments).
    pub remap: bool,
    /// Reuse dependency units from trusted donors (warm bases). Needs `remap`.
    pub reuse: bool,
    /// Also reuse from agent workspaces and the bases snapshotted from them
    /// (`aivs.cargo.reuse-from-workspaces`). Needs `reuse`.
    pub from_workspaces: bool,
}

impl Mode {
    fn arg(&self) -> &'static str {
        match (self.remap, self.reuse, self.from_workspaces) {
            (true, true, true) => "remap,reuse,workspaces",
            (true, true, false) => "remap,reuse",
            (true, false, _) => "remap",
            _ => "off",
        }
    }

    fn parse(s: &str) -> Mode {
        let has = |w: &str| s.split(',').any(|x| x == w);
        let remap = has("remap");
        let reuse = remap && has("reuse");
        Mode { remap, reuse, from_workspaces: reuse && has("workspaces") }
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn toml_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn ours(p: &Path) -> bool {
    fs::read_to_string(p).map(|s| s.starts_with(MARK) || s.starts_with(&format!("#!/bin/sh\n{MARK}"))).unwrap_or(false)
}

fn write_atomic(p: &Path, content: &str, mode: u32) -> io::Result<()> {
    if fs::read_to_string(p).ok().as_deref() == Some(content) {
        return Ok(());
    }
    let tmp = p.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, content)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, p)
}

/// Write (or, with everything off, remove) `<mnt>/.cargo/{config.toml,aivs-rustc}`. A config.toml
/// that aivs didn't write is left alone (and the wrapper is not installed). `home`: the aivs home
/// (trusted donors live in `<home>/bases`).
pub fn install(mnt: &Path, home: &Path, mode: Mode, exe: &Path) -> io::Result<()> {
    let dir = mnt.join(".cargo");
    let (cfg, script) = (dir.join("config.toml"), dir.join(SCRIPT));
    if !mode.remap {
        for p in [&cfg, &script] {
            if ours(p) {
                fs::remove_file(p)?;
            }
        }
        let _ = fs::remove_dir(&dir);
        return Ok(());
    }
    if cfg.exists() && !ours(&cfg) {
        return Err(io::Error::other(format!("{} exists and was not written by aivs; not changing it", cfg.display())));
    }
    fs::create_dir_all(&dir)?;
    let (exe_s, mnt_s) = (exe.to_string_lossy(), mnt.to_string_lossy());
    write_atomic(
        &script,
        &format!(
            "#!/bin/sh\n{MARK}: cargo rustc-wrapper for the workspaces in {mnt_s} (docs/jj-dist.md §12).\n\
             # Makes builds path-independent; runs plain rustc if aivs is not there.\n\
             aivs={}\n\
             if [ -x \"$aivs\" ]; then exec \"$aivs\" __aivs-rustc --home {} {} {} \"$@\"; fi\n\
             exec \"$@\"\n",
            sh_quote(&exe_s),
            sh_quote(&home.to_string_lossy()),
            sh_quote(&mnt_s),
            mode.arg()
        ),
        0o755,
    )?;
    write_atomic(
        &cfg,
        &format!(
            "{MARK} for the reflink workspaces in this directory (path-independent builds, docs/jj-dist.md §12).\n\
             # Turn off: jj config set --repo aivs.cargo.remap-paths false (applied at the next `jj workspace add`).\n\
             [build]\n\
             rustc-wrapper = {}\n",
            toml_str(&script.to_string_lossy())
        ),
        0o644,
    )
}

/// `build.rustc-wrapper` set in a cargo config file's text (a plain scan: `[build]` +
/// `rustc-wrapper = "x"`, or a top-level `build.rustc-wrapper = "x"`).
fn rustc_wrapper_in(text: &str) -> Option<String> {
    let mut section = String::new();
    for l in text.lines() {
        let l = l.split(" #").next().unwrap_or("").trim();
        if l.starts_with('[') {
            section = l.trim_matches(|c| c == '[' || c == ']').trim().to_string();
            continue;
        }
        let Some((k, v)) = l.split_once('=') else { continue };
        let k = k.trim().trim_matches('"');
        if (section == "build" && k == "rustc-wrapper") || (section.is_empty() && k == "build.rustc-wrapper") {
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
            return (!v.is_empty()).then_some(v);
        }
    }
    None
}

/// Wrappers the user configured that aivs' wrapper silently replaces, or that silently disable it,
/// as warnings: `RUSTC_WRAPPER`/`CARGO_BUILD_RUSTC_WRAPPER` in the environment (they win over every
/// config file); `build.rustc-wrapper` in a base's own `.cargo/config.toml` (`trees`: (base files,
/// the directory the base was imported from)), which every workspace gets a copy of and which is
/// deeper than aivs' `<mnt>/.cargo/config.toml`, so it wins and aivs' wrapper never runs; and
/// `build.rustc-wrapper` in `$CARGO_HOME/config.toml` or a config file above `<mnt>`, which aivs'
/// config replaces in the workspaces.
pub fn wrapper_conflicts(mnt: &Path, trees: &[(PathBuf, Option<PathBuf>)]) -> Vec<String> {
    let mut v = vec![];
    for k in ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"] {
        if let Some(w) = std::env::var_os(k).filter(|w| !w.is_empty()) {
            let w = w.to_string_lossy();
            v.push(format!(
                "{k}={w} is set in this environment. It takes precedence over aivs' rustc wrapper, so cargo builds \
                 started from it in aivs workspaces are path-dependent and reuse nothing. Unset {k} and set \
                 AIVS_RUSTC_WRAPPER={w} instead: aivs then runs {w} for every compile (docs/jj-dist.md §12)."
            ));
        }
    }
    let canon = |f: PathBuf| fs::canonicalize(&f).unwrap_or(f);
    let mut seen = HashSet::new();
    // Config files inside the base: copied into every workspace, where cargo prefers them.
    for (tree, src) in trees {
        for name in ["config.toml", "config"] {
            let f = tree.join(".cargo").join(name);
            let Some(w) = fs::read_to_string(&f).ok().as_deref().and_then(rustc_wrapper_in) else { continue };
            let shown = match src {
                Some(s) => {
                    let orig = s.join(".cargo").join(name);
                    seen.insert(canon(orig.clone()));
                    orig
                }
                None => f.clone(),
            };
            v.push(format!(
                "{} sets build.rustc-wrapper = {w:?}. Every aivs workspace has a copy of it, and cargo prefers it over \
                 aivs' {}, so aivs' wrapper does NOT run in the workspaces: their cargo builds are path-dependent \
                 (outputs differ between workspaces, so dedup can't share them) and reuse no dependency builds. \
                 To fix: remove build.rustc-wrapper from that file and set AIVS_RUSTC_WRAPPER={w} in the environment \
                 of the builds (aivs then runs it for every compile); new workspaces get the change once the base is \
                 re-imported (docs/jj-dist.md §12).",
                shown.display(),
                mnt.join(".cargo/config.toml").display()
            ));
        }
    }
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));
    let mut files: Vec<PathBuf> = mnt.parent().into_iter().flat_map(Path::ancestors).map(|d| d.join(".cargo")).collect();
    files.extend(cargo_home);
    for d in files {
        for f in [d.join("config.toml"), d.join("config")] {
            let f = canon(f);
            if !seen.insert(f.clone()) {
                continue;
            }
            if let Some(w) = fs::read_to_string(&f).ok().as_deref().and_then(rustc_wrapper_in) {
                v.push(format!(
                    "{} sets build.rustc-wrapper = {w:?}. In aivs workspaces, aivs' wrapper ({}) replaces it. \
                     To keep running {w} there, set AIVS_RUSTC_WRAPPER={w} in the environment of the builds: aivs then \
                     runs it for every compile (docs/jj-dist.md §12).",
                    f.display(),
                    mnt.join(".cargo/config.toml").display()
                ));
            }
        }
    }
    v
}

// ---------------------------------------------------------------- the wrapper

/// What we need to know about one rustc command line.
#[derive(Default, Debug)]
struct Inv {
    crate_name: Option<String>,
    extra_filename: String,
    out_dir: Option<String>,
    crate_types: Vec<String>,
    test: bool,
    print: bool,
    cap_lints: bool,
    incremental: Option<String>,
    emit: Vec<String>,
    inputs: Vec<String>,
    externs: Vec<String>,
    /// `-L dependency=<dir>` / `-L crate=<dir>`: where rustc finds the transitive dependencies.
    dep_dirs: Vec<String>,
    /// Native libraries (`-l`, which an rlib bundles) or @argfiles: things whose content we
    /// don't verify, so the unit is never reused.
    opaque: bool,
    /// `-L native=|all=|framework=` (or a bare `-L dir`), `-C linker`, `-C link-arg(s)`: cargo passes
    /// the native search paths of every dependency, and linker settings to every unit. They matter
    /// when linking, or (search paths) when an rlib bundles a static library.
    native_search: bool,
    /// `-C linker=` or `-C linker-flavor=`: maybe not Apple's ld, so no ld-specific arguments.
    custom_linker: bool,
    target: Option<String>,
}

fn parse(args: &[String]) -> Inv {
    let mut v = Inv::default();
    let mut i = 0;
    let val = |i: &mut usize, a: &str, flag: &str| -> Option<String> {
        if a == flag {
            *i += 1;
            args.get(*i).cloned()
        } else {
            a.strip_prefix(flag).and_then(|r| r.strip_prefix('=')).map(str::to_string)
        }
    };
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(x) = val(&mut i, a, "--crate-name") {
            v.crate_name = Some(x);
        } else if let Some(x) = val(&mut i, a, "--out-dir") {
            v.out_dir = Some(x);
        } else if let Some(x) = val(&mut i, a, "--crate-type") {
            v.crate_types.extend(x.split(',').map(str::to_string));
        } else if let Some(x) = val(&mut i, a, "--emit") {
            v.emit.extend(x.split(',').map(|k| k.split('=').next().unwrap_or(k).to_string()));
        } else if let Some(x) = val(&mut i, a, "--extern") {
            if let Some((_, p)) = x.split_once('=') {
                v.externs.push(p.to_string());
            }
        } else if let Some(x) = val(&mut i, a, "--target") {
            v.target = Some(x);
        } else if let Some(x) = val(&mut i, a, "--cap-lints") {
            v.cap_lints = !x.is_empty();
        } else if a == "--print" || a.starts_with("--print=") {
            v.print = true;
            if a == "--print" {
                i += 1;
            }
        } else if a == "--test" {
            v.test = true;
        } else if a == "-C" || a == "--codegen" || (a.starts_with("-C") && a.len() > 2) || a.starts_with("--codegen=") {
            let c = if a == "-C" || a == "--codegen" {
                i += 1;
                args.get(i).cloned().unwrap_or_default()
            } else if let Some(r) = a.strip_prefix("--codegen=") {
                r.to_string()
            } else {
                a[2..].to_string()
            };
            if let Some(x) = c.strip_prefix("extra-filename=") {
                v.extra_filename = x.to_string();
            } else if let Some(x) = c.strip_prefix("incremental=") {
                v.incremental = Some(x.to_string());
            } else if c.starts_with("link-arg") || c.starts_with("linker") || c.starts_with("link-self-contained") {
                v.native_search = true; // only matters when linking
                if c.starts_with("linker=") || c.starts_with("linker-flavor=") {
                    v.custom_linker = true;
                }
            }
        } else if a == "-L" || (a.starts_with("-L") && a.len() > 2) {
            let x = if a == "-L" {
                i += 1;
                args.get(i).cloned().unwrap_or_default()
            } else {
                a[2..].to_string()
            };
            if let Some(d) = x.strip_prefix("dependency=").or_else(|| x.strip_prefix("crate=")) {
                v.dep_dirs.push(d.to_string());
            } else {
                v.native_search = true;
            }
        } else if a == "-l" || (a.starts_with("-l") && a.len() > 2) || a.starts_with("@") {
            v.opaque = true;
            if a == "-l" {
                i += 1;
            }
        } else if !a.starts_with('-') && (a.ends_with(".rs") || a == "-") {
            v.inputs.push(a.to_string());
        } else if a == "-" {
            v.inputs.push(a.to_string());
        }
        i += 1;
    }
    v
}

/// Replace the workspace root `root` in `s` wherever a path component boundary follows it.
fn norm(s: &str, root: &str, with: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(root) {
        let after = &rest[i + root.len()..];
        let boundary = after.chars().next().map_or(true, |c| !(c.is_alphanumeric() || "-_.~+@".contains(c)));
        out.push_str(&rest[..i]);
        out.push_str(if boundary { with } else { root });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `norm` for every spelling of the workspace root (longest first, so `/private/tmp/x` is
/// replaced before `/tmp/x` could match inside it).
fn norm_all(s: &str, spellings: &[String], with: &str) -> String {
    spellings.iter().fold(s.to_string(), |acc, r| norm(&acc, r, with))
}

const WS_TOKEN: &str = "\u{0}WS";

/// `<mnt>/<name>` that `p` is in (or is), for each spelling of `mnt`.
fn ws_root_of(p: &str, mnts: &[String]) -> Option<String> {
    for m in mnts {
        if let Some(r) = p.strip_prefix(m.as_str()).and_then(|r| r.strip_prefix('/')) {
            let name = r.split('/').next().unwrap_or("");
            if !name.is_empty() && !name.starts_with('.') {
                return Some(format!("{m}/{name}"));
            }
        }
    }
    None
}

/// Every way the workspace root `ws` may be written: through each spelling of `<mnt>`, as given,
/// canonical, and with or without macOS's `/private` (`/var` → `/private/var`, `/tmp`, `/etc`).
/// Longest first.
fn spellings(ws: &str, mnts: &[String]) -> Vec<String> {
    let ws = ws.trim_end_matches('/');
    let name = &ws[ws.rfind('/').map_or(0, |i| i + 1)..];
    let mut v: Vec<String> = mnts.iter().map(|m| format!("{m}/{name}")).collect();
    v.push(ws.to_string());
    if let Ok(c) = fs::canonicalize(ws) {
        v.push(c.to_string_lossy().into_owned());
    }
    for s in v.clone() {
        if let Some(r) = s.strip_prefix("/private/") {
            v.push(format!("/{r}"));
        } else if ["/var/", "/tmp/", "/etc/"].iter().any(|p| s.starts_with(p)) {
            v.push(format!("/private{s}"));
        }
    }
    v.retain(|s| s.len() > 1);
    v.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    v.dedup();
    v
}

fn is_apple(inv: &Inv) -> bool {
    match &inv.target {
        Some(t) => t.contains("-apple-"),
        None => cfg!(target_vendor = "apple"),
    }
}

fn links(inv: &Inv) -> bool {
    inv.test
        || inv.crate_types.is_empty()
        || inv.crate_types.iter().any(|t| matches!(t.as_str(), "bin" | "proc-macro" | "dylib" | "cdylib"))
}

/// The arguments the wrapper adds for a compile in workspace `ws` (`mnts`: spellings of `<mnt>`).
fn remap_args(inv: &Inv, ws: &str, mnts: &[String], crate_name: &str) -> Vec<String> {
    // Same flags for every spelling of the workspace path (e.g. /tmp and /private/tmp).
    let name = &ws[ws.rfind('/').unwrap() + 1..];
    let mut v: Vec<String> = mnts.iter().map(|m| format!("--remap-path-prefix={m}/{name}=.")).collect();
    // ld64 arguments: only for Apple's linker (a custom `-C linker`/`linker-flavor` may be another).
    if is_apple(inv) && links(inv) && !inv.custom_linker {
        v.push(format!("-Clink-arg=-Wl,-oso_prefix,{ws}/"));
        if inv.crate_types.iter().any(|t| t == "proc-macro") {
            v.push(format!("-Clink-arg=-Wl,-install_name,@rpath/lib{crate_name}{}.dylib", inv.extra_filename));
        }
    }
    v
}

/// Entry point: `aivs __aivs-rustc [--home <home>] <mnt> <mode> <rustc> <args...>`.
pub fn run(args: &[String]) -> ExitCode {
    let (home, args) = match args {
        [f, h, rest @ ..] if f == "--home" => (Some(PathBuf::from(h)), rest),
        _ => (None, args),
    };
    let [mnt, mode, prog, rest @ ..] = args else {
        eprintln!("usage: aivs __aivs-rustc [--home <home>] <mnt> <mode> <rustc> [args...]");
        return ExitCode::from(2);
    };
    let home = home.unwrap_or_else(|| Path::new(mnt).parent().map(Path::to_path_buf).unwrap_or_default());
    let mut cmd = match std::env::var("AIVS_RUSTC_WRAPPER") {
        Ok(w) if !w.is_empty() => {
            let mut c = Command::new(w);
            c.arg(prog);
            c
        }
        _ => Command::new(prog),
    };
    cmd.args(rest);
    let mode = Mode::parse(mode);
    let mut mnts = vec![mnt.trim_end_matches('/').to_string()];
    if let Ok(c) = fs::canonicalize(mnt) {
        let c = c.to_string_lossy().into_owned();
        if !mnts.contains(&c) {
            mnts.push(c);
        }
    }
    let inv = parse(rest);
    let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let ws = [inv.out_dir.as_deref(), inv.incremental.as_deref(), Some(cwd.as_str())]
        .into_iter()
        .flatten()
        .find_map(|p| ws_root_of(p, &mnts));
    let (Some(ws), true, false, Some(crate_name)) = (ws, mode.remap, inv.print, inv.crate_name.clone()) else {
        return exec(cmd);
    };
    cmd.args(remap_args(&inv, &ws, &mnts, &crate_name));
    let Some(unit) = mode.reuse.then(|| Unit::new(&inv, rest, &ws, &mnts, &cwd, prog, &home, mode)).flatten() else {
        return exec(cmd);
    };
    unit.remove_stale_tmps();
    let t0 = Instant::now();
    let r = unit.try_reuse();
    debug(&format!("{}: reuse check {:?}", unit.stem, t0.elapsed()));
    match r {
        Ok(true) => return ExitCode::SUCCESS,
        Ok(false) => {}
        Err(e) => debug(&format!("reuse of {} failed: {e}", unit.stem)),
    }
    unit.compile_and_record(cmd)
}

fn debug(msg: &str) {
    if std::env::var_os("AIVS_RUSTC_DEBUG").is_some() {
        eprintln!("aivs-rustc: {}", msg.replace(WS_TOKEN, "<ws>"));
    }
}

fn exec(mut cmd: Command) -> ExitCode {
    let e = cmd.exec();
    eprintln!("aivs-rustc: cannot run {:?}: {e}", cmd.get_program());
    ExitCode::from(101)
}

// ---------------------------------------------------------------- reuse

#[derive(Serialize, Deserialize, Clone)]
struct Output {
    name: String,
    size: u64,
    mtime_ns: i128,
}

/// What a compile recorded next to its outputs.
#[derive(Serialize, Deserialize)]
struct Sidecar {
    key: String,
    /// Normalized path (workspace root = WS_TOKEN) → BLAKE3 hex.
    inputs: BTreeMap<String, String>,
    /// `env!`/`option_env!` dependencies from the dep-info: name → value (None: unset). Only
    /// `OUT_DIR` is normalized (it names the unit's own directory); every other value must match
    /// exactly.
    env_deps: BTreeMap<String, Option<String>>,
    outputs: Vec<Output>,
    /// rustc's stderr (artifact notifications, future-incompat reports), normalized.
    stderr: String,
    /// The dep-info file, normalized: a reuser writes it with its own workspace path.
    #[serde(default)]
    dep_info: String,
    /// BLAKE3 over every file in the build script's `OUT_DIR` (names and contents, the workspace
    /// path normalized), when the unit has one: a proc macro or `include!` chain may read files
    /// there that the dep-info doesn't name, and a build script that ran differently in this
    /// workspace (other environment, other inputs) may have written different ones.
    #[serde(default)]
    out_dir_hash: Option<String>,
}

/// A record's output name must be a plain file name in the unit's directory.
fn plain_name(n: &str) -> bool {
    !n.is_empty()
        && n != "."
        && n != ".."
        && !n.contains('/')
        && !n.contains('\0')
        && !n.starts_with(TMP_PREFIX)
        && !n.starts_with(SIDECAR_PREFIX)
}

struct Unit {
    ws: String,
    /// Every spelling of `ws` (see `spellings`).
    spellings: Vec<String>,
    home: PathBuf,
    from_workspaces: bool,
    /// The unit's output directory relative to the workspace root.
    out_rel: String,
    out_dir: PathBuf,
    /// `<crate><extra-filename>`
    stem: String,
    key: String,
    externs: Vec<String>,
    /// Linking units: every crate file in the `-L dependency=` directories (the transitive
    /// dependencies the linker may pull code from).
    link_libs: Vec<String>,
    /// The crate root source file.
    root: String,
    mnts: Vec<String>,
    native_search: bool,
    /// The build script's output directory (`OUT_DIR` in the environment), if it isn't the unit's
    /// own directory.
    env_out_dir: Option<PathBuf>,
}

fn mtime_ns(md: &fs::Metadata) -> i128 {
    md.mtime() as i128 * 1_000_000_000 + md.mtime_nsec() as i128
}

fn hash_file(p: &Path) -> io::Result<String> {
    let mut h = blake3::Hasher::new();
    h.update_mmap(p)?;
    Ok(h.finalize().to_hex().to_string())
}

/// Is environment variable `k` part of a unit's reuse key? The variables cargo sets for rustc
/// (`CARGO`, `CARGO_PKG_*`, `CARGO_MANIFEST_*`, `CARGO_CRATE_NAME`, `CARGO_BIN_*`, `CARGO_CFG_*`,
/// `CARGO_FEATURE_*`, `CARGO_PRIMARY_PACKAGE`, `CARGO_TARGET_TMPDIR`, `CARGO_RUSTC_CURRENT_DIR`,
/// `CARGO_ENCODED_RUSTFLAGS`, `CARGO_SBOM_PATH`, `OUT_DIR`) and the documented ones that change
/// what rustc or the linker produce (`SDKROOT`, `*_DEPLOYMENT_TARGET`, `RUSTC_BOOTSTRAP`,
/// `RUSTUP_TOOLCHAIN`, `RUST_TARGET_PATH`, `LIBRARY_PATH`, `AIVS_RUSTC_WRAPPER`). Not cargo's own
/// settings (`CARGO_TERM_*`, `CARGO_NET_*`, `CARGO_HTTP_*`, `CARGO_REGISTRY*`, `CARGO_HOME`,
/// `CARGO_MAKEFLAGS`, …): they don't reach the compile, and some are secrets. Variables a crate
/// reads with `env!`/`option_env!` (`cargo:rustc-env`, `[env]`) are compared separately (env-deps).
fn key_env_var(k: &str) -> bool {
    const PREFIXES: &[&str] = &["CARGO_PKG_", "CARGO_MANIFEST_", "CARGO_BIN_", "CARGO_CFG_", "CARGO_FEATURE_"];
    const EXACT: &[&str] = &[
        "CARGO",
        "CARGO_CRATE_NAME",
        "CARGO_PRIMARY_PACKAGE",
        "CARGO_TARGET_TMPDIR",
        "CARGO_RUSTC_CURRENT_DIR",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_SBOM_PATH",
        "OUT_DIR",
        "SDKROOT",
        "RUSTC_BOOTSTRAP",
        "RUSTUP_TOOLCHAIN",
        "RUST_TARGET_PATH",
        "LIBRARY_PATH",
        "AIVS_RUSTC_WRAPPER",
    ];
    EXACT.contains(&k) || PREFIXES.iter().any(|p| k.starts_with(p)) || k.ends_with("_DEPLOYMENT_TARGET")
}

/// Environment variables that reach rustc and can change its output (`key_env_var`).
fn key_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| key_env_var(k))
        .collect()
}

/// A value safe to write into a debug dump: secrets-looking variables are redacted.
fn redact(k: &str, v: &str) -> String {
    let u = k.to_ascii_uppercase();
    if ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "AUTH", "_KEY"].iter().any(|w| u.contains(w)) {
        "<redacted>".into()
    } else {
        v.to_string()
    }
}

/// BLAKE3 over the files below `dir` (sorted relative names, kinds, symlink targets and contents,
/// with every spelling of the workspace root replaced by a token, so a file that names its own
/// workspace hashes the same in every workspace). None if something can't be read or the tree is
/// bigger than 1 GiB (then it is not worth it, and the unit is not reused).
fn hash_tree(dir: &Path, spellings: &[String]) -> Option<String> {
    let finders: Vec<memchr::memmem::Finder> = spellings.iter().map(|s| memchr::memmem::Finder::new(s.as_bytes()).into_owned()).collect();
    let mut files = vec![];
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for e in fs::read_dir(dir.join(&rel)).ok()? {
            let e = e.ok()?;
            let r = rel.join(e.file_name());
            if e.file_type().ok()?.is_dir() {
                stack.push(r.clone());
            }
            files.push(r);
        }
    }
    files.sort();
    let mut h = blake3::Hasher::new();
    let mut total = 0u64;
    for r in files {
        let p = dir.join(&r);
        let md = fs::symlink_metadata(&p).ok()?;
        h.update(r.as_os_str().as_encoded_bytes());
        h.update(&[0]);
        if md.is_dir() {
            h.update(b"d\0");
        } else if md.file_type().is_symlink() {
            h.update(b"l\0");
            h.update(norm_all(&fs::read_link(&p).ok()?.to_string_lossy(), spellings, WS_TOKEN).as_bytes());
            h.update(&[0]);
        } else if md.is_file() {
            total += md.len();
            if total > 1 << 30 {
                return None;
            }
            h.update(b"f\0");
            let b = fs::read(&p).ok()?;
            let mut rest: &[u8] = &b;
            // Replace the first spelling found at each position (longest first), as `norm_all` does.
            loop {
                let hit = finders.iter().filter_map(|f| f.find(rest).map(|i| (i, f.needle().len()))).min_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
                match hit {
                    Some((i, n)) => {
                        h.update(&rest[..i]);
                        h.update(WS_TOKEN.as_bytes());
                        rest = &rest[i + n..];
                    }
                    None => {
                        h.update(rest);
                        break;
                    }
                }
            }
            h.update(format!("\0{}\0", md.len()).as_bytes());
        } else {
            h.update(b"o\0");
        }
    }
    Some(h.finalize().to_hex().to_string())
}

/// Crate files in a per-unit directory (`lib<name>-<hash>.{rlib,rmeta,dylib,so}`).
fn crate_files(dir: &str) -> Option<Vec<String>> {
    let mut v = vec![];
    for e in fs::read_dir(dir).ok()?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with("lib") && [".rlib", ".rmeta", ".dylib", ".so"].iter().any(|x| n.ends_with(x)) {
            v.push(format!("{}/{n}", dir.trim_end_matches('/')));
        }
    }
    v.sort();
    Some(v)
}

/// Does the file at `p` contain any of `needles`?
fn contains_any(p: &Path, needles: &[memchr::memmem::Finder]) -> io::Result<bool> {
    let f = fs::File::open(p)?;
    if f.metadata()?.len() == 0 {
        return Ok(false);
    }
    // SAFETY: a read-only private mapping of a file only this unit writes (cargo's build lock).
    let m = unsafe { memmap2::Mmap::map(&f)? };
    Ok(needles.iter().any(|n| n.find(&m).is_some()))
}

/// Replayed stderr of an untrusted donor: only its artifact notifications for this unit's own
/// outputs, re-encoded (no raw control characters, no diagnostics to render).
fn untrusted_stderr(s: &str, out_dir: &Path, outputs: &[Output]) -> String {
    let mut o = String::new();
    for l in s.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
        if v["$message_type"] != "artifact" {
            continue;
        }
        let Some(a) = v["artifact"].as_str().map(Path::new) else { continue };
        if a.parent() != Some(out_dir) || !outputs.iter().any(|x| a.file_name() == Some(OsStr::new(&x.name))) {
            continue;
        }
        if let Ok(line) = serde_json::to_string(&v) {
            o.push_str(&line);
            o.push('\n');
        }
    }
    o
}

/// Parse a Makefile-style dep-info file: (all paths, env-deps).
fn parse_dep_info(text: &str) -> (Vec<String>, Vec<String>, BTreeMap<String, Option<String>>) {
    let unescape_env = |s: &str| s.replace("\\n", "\n").replace("\\\\", "\\");
    let (mut targets, mut deps, mut env) = (vec![], vec![], BTreeMap::new());
    for line in text.lines() {
        if let Some(e) = line.strip_prefix("# env-dep:") {
            match e.split_once('=') {
                Some((k, v)) => env.insert(k.to_string(), Some(unescape_env(v))),
                None => env.insert(e.to_string(), None),
            };
            continue;
        }
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        // Split on unescaped spaces; the first word ends with an unescaped ':'.
        let mut words = vec![];
        let mut cur = String::new();
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&' ') => cur.push(chars.next().unwrap()),
                ' ' => {
                    if !cur.is_empty() {
                        words.push(std::mem::take(&mut cur));
                    }
                }
                c => cur.push(c),
            }
        }
        if !cur.is_empty() {
            words.push(cur);
        }
        let mut it = words.into_iter();
        let Some(first) = it.next() else { continue };
        let Some(t) = first.strip_suffix(':') else { continue };
        let rest: Vec<String> = it.collect();
        if rest.is_empty() {
            deps.push(t.to_string()); // `path:` lines: phony targets for the inputs
        } else {
            targets.push(t.to_string());
            deps.extend(rest);
        }
    }
    (targets, deps, env)
}

impl Unit {
    /// A unit we may reuse or record: a non-local dependency (`--cap-lints`, sources outside the
    /// workspace, not incremental) in cargo's per-unit output directory
    /// (`<target>/<profile>/build/<pkg>/<hash>/out`) with nothing opaque on its command line.
    #[allow(clippy::too_many_arguments)]
    fn new(inv: &Inv, args: &[String], ws: &str, mnts: &[String], cwd: &str, prog: &str, home: &Path, mode: Mode) -> Option<Unit> {
        let out = inv.out_dir.as_ref()?;
        let out_rel = out.strip_prefix(ws)?.strip_prefix('/')?.to_string();
        let p = Path::new(&out_rel);
        if !p.components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        let per_unit = p.file_name()? == "out" && p.parent()?.parent()?.parent()?.file_name()? == "build";
        let local_src = inv.inputs.iter().any(|s| s == "-" || !s.starts_with('/') || ws_root_of(s, mnts).is_some());
        let native = inv.native_search && links(inv);
        if !inv.cap_lints || inv.incremental.is_some() || inv.opaque || native || !per_unit || local_src || inv.inputs.len() != 1 {
            return None;
        }
        if !inv.emit.iter().any(|e| e == "dep-info") {
            return None;
        }
        // A linking unit (proc-macro, build script) links code from its transitive dependencies,
        // which rustc finds in the per-unit `-L dependency=` directories: all of them are inputs.
        let mut link_libs = vec![];
        if links(inv) {
            for d in &inv.dep_dirs {
                if Path::new(d).file_name()? != "out" {
                    return None; // not cargo's per-unit layout: we can't tell what is linked
                }
                link_libs.extend(crate_files(d)?);
            }
        }
        let spellings = spellings(ws, mnts);
        let mut h = blake3::Hasher::new();
        let dump = std::env::var_os("AIVS_RUSTC_DEBUG").is_some_and(|v| v == "key");
        let mut material = String::new();
        // `shown`: what a debug dump writes for `s` (secrets redacted).
        let mut add_as = |s: &str, shown: &str| {
            h.update(s.as_bytes());
            h.update(&[0]);
            if dump {
                material.push_str(shown);
                material.push('\n');
            }
        };
        add_as(KEY_VERSION, KEY_VERSION);
        add_as(prog, prog);
        let c = norm_all(cwd, &spellings, WS_TOKEN);
        add_as(&c, &c);
        for a in args {
            // rendering width depends on the terminal, not the code
            if !a.starts_with("--diagnostic-width") {
                let a = norm_all(a, &spellings, WS_TOKEN);
                add_as(&a, &a);
            }
        }
        for (k, v) in key_env() {
            add_as(&k, &k);
            let v = norm_all(&v, &spellings, WS_TOKEN);
            add_as(&v, &redact(&k, &v));
        }
        // A custom target's specification: its content, not only its name. rustc finds a target
        // that isn't built in as `<name>.json` on RUST_TARGET_PATH; any such file goes into the key
        // (if the name is built in, rustc uses its own, and the hash only costs reuse).
        if let Some(t) = inv.target.as_deref() {
            let spec = if t.ends_with(".json") {
                Some(Path::new(cwd).join(t))
            } else {
                std::env::var_os("RUST_TARGET_PATH")
                    .and_then(|tp| std::env::split_paths(&tp).map(|d| d.join(format!("{t}.json"))).find(|p| p.is_file()))
            };
            if let Some(spec) = spec {
                add_as("target-spec", "target-spec");
                let hs = hash_file(&spec).ok()?;
                add_as(&hs, &hs);
            }
        }
        if dump {
            let _ = fs::write(format!("{out}/.aivs-rustc-key.txt"), material.replace('\0', "<WS>"));
        }
        Some(Unit {
            ws: ws.to_string(),
            spellings,
            home: home.to_path_buf(),
            from_workspaces: mode.from_workspaces,
            out_dir: PathBuf::from(out),
            out_rel,
            stem: format!("{}{}", inv.crate_name.as_deref()?, inv.extra_filename),
            native_search: inv.native_search,
            key: h.finalize().to_hex().to_string(),
            externs: inv.externs.clone(),
            link_libs,
            root: inv.inputs[0].clone(),
            mnts: mnts.to_vec(),
            env_out_dir: std::env::var_os("OUT_DIR").map(PathBuf::from).filter(|d| d.as_path() != Path::new(out)),
        })
    }

    fn n(&self, p: &str) -> String {
        norm_all(p, &self.spellings, WS_TOKEN)
    }

    /// Temporary files left in this unit's directory by an interrupted wrapper (Ctrl-C while
    /// cloning or recording). cargo's build-directory lock means no other wrapper works here now.
    fn remove_stale_tmps(&self) {
        let Ok(rd) = fs::read_dir(&self.out_dir) else { return };
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with(".aivs-tmp.") || (n.starts_with(SIDECAR_PREFIX) && n.contains(".tmp.")) {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    fn sidecar_in(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{SIDECAR_PREFIX}{}.json", self.stem))
    }

    /// Is `<home>/bases` (the trusted donors) outside every workspace? Only then can a workspace
    /// not write it.
    fn trusted_layout(&self) -> bool {
        let b = self.home.join("bases");
        let b = fs::canonicalize(&b).unwrap_or(b);
        let b = b.to_string_lossy();
        let inside = |root: &str| *b == *root || b.starts_with(&format!("{root}/"));
        !self.mnts.iter().any(|m| inside(m)) && !self.spellings.iter().any(|w| inside(w))
    }

    /// Who could hold this unit: (directory standing for a workspace root, trusted). Trusted: the
    /// warm builds of trusted bases (`jj aivs warm`). With `from_workspaces` also every other
    /// workspace and every base tree, untrusted.
    fn donors(&self) -> Vec<(PathBuf, bool)> {
        let has = |p: &Path| self.sidecar_in(&p.join(&self.out_rel)).is_file();
        let mut v = vec![];
        if self.trusted_layout() {
            for b in crate::base::list_bases(&self.home).unwrap_or_default() {
                let p = warm_dir(&self.home, &b);
                if has(&p) && crate::base::read_header(&self.home, &b).is_ok_and(|h| h.trusted) {
                    v.push((p, true));
                }
            }
        } else {
            debug(&format!("{}: {} is inside a workspace: no trusted donors", self.stem, self.home.join("bases").display()));
        }
        if !self.from_workspaces {
            return v;
        }
        let mut add = |dir: PathBuf, suffix: &str| {
            let Ok(rd) = fs::read_dir(&dir) else { return };
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with('.') || !n.ends_with(suffix) {
                    continue;
                }
                let p = e.path();
                if self.mnts.iter().any(|m| Path::new(m).join(&n) == Path::new(&self.ws)) {
                    continue;
                }
                if has(&p) {
                    v.push((p, false));
                }
            }
        };
        add(PathBuf::from(&self.mnts[0]), "");
        add(self.home.join("bases"), ".tree");
        v
    }

    /// Clone a donor's outputs if everything they were built from matches this workspace now.
    fn try_reuse(&self) -> io::Result<bool> {
        let mut hashes: HashMap<PathBuf, Option<String>> = HashMap::new();
        let mut hash = |p: PathBuf| -> Option<String> { hashes.entry(p.clone()).or_insert_with(|| hash_file(&p).ok()).clone() };
        let dep_info_name = format!("{}.d", self.stem);
        let mut out_dir_hash: Option<Option<String>> = None;
        for (donor, trusted) in self.donors() {
            let dout = donor.join(&self.out_rel);
            let Ok(text) = fs::read_to_string(self.sidecar_in(&dout)) else { continue };
            let Ok(sc) = serde_json::from_str::<Sidecar>(&text) else { continue };
            if sc.key != self.key {
                debug(&format!("{}: {} built it differently", self.stem, donor.display()));
                continue;
            }
            if let Some(o) = sc.outputs.iter().find(|o| !plain_name(&o.name)) {
                debug(&format!("{}: {} records a bad output name {:?}", self.stem, donor.display(), o.name));
                continue;
            }
            if sc.dep_info.is_empty() || !sc.outputs.iter().any(|o| o.name == dep_info_name) {
                continue;
            }
            let now = |k: &str| std::env::var(k).ok().map(|x| if k == "OUT_DIR" { self.n(&x) } else { x });
            if sc.env_deps.iter().any(|(k, v)| now(k) != *v) {
                debug(&format!("{}: env-deps differ from {}", self.stem, donor.display()));
                continue;
            }
            let mine = |p: &str| PathBuf::from(p.replace(WS_TOKEN, &self.ws));
            let needed: HashSet<String> = self.externs.iter().chain(&self.link_libs).chain(std::iter::once(&self.root)).map(|e| self.n(e)).collect();
            if !needed.iter().all(|e| sc.inputs.contains_key(e)) {
                continue;
            }
            if let Some((p, _)) = sc.inputs.iter().find(|(p, h)| hash(mine(p)).as_deref() != Some(h.as_str())) {
                debug(&format!("{}: input {p} differs from {}", self.stem, donor.display()));
                continue;
            }
            if let Some(d) = &self.env_out_dir {
                if out_dir_hash.is_none() {
                    out_dir_hash = Some(hash_tree(d, &self.spellings));
                }
                if sc.out_dir_hash.is_none() || *out_dir_hash.as_ref().unwrap() != sc.out_dir_hash {
                    debug(&format!("{}: OUT_DIR contents differ from {}", self.stem, donor.display()));
                    continue;
                }
            }
            if self.clone_outputs(&dout, &sc)? {
                // This workspace can now serve the unit too.
                let mut sc2 = sc;
                for o in &mut sc2.outputs {
                    let md = fs::metadata(self.out_dir.join(&o.name))?;
                    (o.size, o.mtime_ns) = (md.len(), mtime_ns(&md));
                }
                let err = sc2.stderr.replace(WS_TOKEN, &self.ws);
                let err = if trusted { err } else { untrusted_stderr(&err, &self.out_dir, &sc2.outputs) };
                sc2.stderr = self.n(&err);
                write_sidecar(&self.sidecar_in(&self.out_dir), &sc2)?;
                let mut e = io::stderr().lock();
                e.write_all(err.as_bytes())?;
                e.flush()?;
                debug(&format!("{}: reused from {}{}", self.stem, donor.display(), if trusted { " (trusted)" } else { "" }));
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn clone_outputs(&self, dout: &Path, sc: &Sidecar) -> io::Result<bool> {
        let unchanged = |o: &Output| fs::metadata(dout.join(&o.name)).is_ok_and(|md| md.len() == o.size && mtime_ns(&md) == o.mtime_ns);
        if !sc.outputs.iter().all(unchanged) {
            return Ok(false);
        }
        fs::create_dir_all(&self.out_dir)?;
        let mut tmps = vec![];
        let cleanup = |tmps: &[(PathBuf, PathBuf)]| tmps.iter().for_each(|(t, _)| drop(fs::remove_file(t)));
        let dep_info_name = format!("{}.d", self.stem);
        for o in &sc.outputs {
            let tmp = self.out_dir.join(format!("{TMP_PREFIX}.{}.{}", std::process::id(), o.name));
            let _ = fs::remove_file(&tmp);
            let r = if o.name == dep_info_name {
                // dep-info names its own outputs (and OUT_DIR files): this workspace's paths.
                fs::write(&tmp, sc.dep_info.replace(WS_TOKEN, &self.ws))
            } else {
                crate::reflink::clone_file(&dout.join(&o.name), &tmp).or_else(|_| fs::copy(dout.join(&o.name), &tmp).map(|_| ()))
            };
            tmps.push((tmp, self.out_dir.join(&o.name)));
            if let Err(e) = r {
                cleanup(&tmps);
                return Err(e);
            }
        }
        // The donor must not have changed while we cloned.
        if !sc.outputs.iter().all(unchanged) {
            cleanup(&tmps);
            return Ok(false);
        }
        // Our own record no longer describes the outputs once the first one is replaced (an
        // interrupted reuse must not leave it behind); the new one is written after the renames.
        let _ = fs::remove_file(self.sidecar_in(&self.out_dir));
        // Like a fresh compile: newer than everything it was built from.
        for (t, dst) in &tmps {
            touch_now(t)?;
            fs::rename(t, dst)?;
        }
        Ok(true)
    }

    /// Run rustc, pass its stderr through, and record what the outputs were built from.
    fn compile_and_record(&self, mut cmd: Command) -> ExitCode {
        let sidecar = self.sidecar_in(&self.out_dir);
        let _ = fs::remove_file(&sidecar);
        let before = listing(&self.out_dir);
        // The inputs we know now, hashed before rustc reads them: a file that changes while
        // rustc runs must not pair its new hash with outputs built from the old content.
        let started = SystemTime::now();
        let pre: BTreeMap<String, Option<String>> = std::iter::once(&self.root)
            .chain(&self.externs)
            .chain(&self.link_libs)
            .map(|p| (self.n(p), hash_file(Path::new(p)).ok()))
            .collect();
        let mut child = match cmd.stderr(Stdio::piped()).spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("aivs-rustc: cannot run {:?}: {e}", cmd.get_program());
                return ExitCode::from(101);
            }
        };
        let mut buf: Vec<u8> = vec![];
        if let Some(err) = child.stderr.take() {
            let mut r = io::BufReader::new(err);
            let mut line = vec![];
            let mut out = io::stderr();
            while r.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
                let _ = out.write_all(&line);
                let _ = out.flush();
                buf.extend_from_slice(&line);
                line.clear();
            }
        }
        let st = match child.wait() {
            Ok(s) => s,
            Err(_) => return ExitCode::from(101),
        };
        if !st.success() {
            return ExitCode::from(st.code().map(|c| c as u8).unwrap_or_else(|| 128 + st.signal().unwrap_or(0) as u8));
        }
        if let Err(e) = self.record(&sidecar, &before, buf, &pre, started) {
            debug(&format!("{}: not recorded: {e}", self.stem));
            let _ = fs::remove_file(&sidecar);
        }
        ExitCode::SUCCESS
    }

    fn record(
        &self,
        sidecar: &Path,
        before: &HashMap<OsString, (u64, i128)>,
        stderr: Vec<u8>,
        pre: &BTreeMap<String, Option<String>>,
        started: SystemTime,
    ) -> io::Result<()> {
        let bad = |m: String| io::Error::other(m);
        let stderr = String::from_utf8(stderr).map_err(|_| bad("stderr is not UTF-8".into()))?;
        let mut artifacts = HashSet::new();
        for l in stderr.lines().filter(|l| l.contains("\"$message_type\":\"artifact\"")) {
            let v: serde_json::Value = serde_json::from_str(l).map_err(|e| bad(e.to_string()))?;
            let a = PathBuf::from(v["artifact"].as_str().ok_or_else(|| bad("artifact without path".into()))?);
            if a.parent() != Some(self.out_dir.as_path()) {
                return Err(bad(format!("artifact outside the unit directory: {}", a.display())));
            }
            artifacts.insert(a.file_name().unwrap().to_os_string());
        }
        // Every file rustc wrote must be a notified artifact or one of this unit's object files
        // (`<crate><extra>.<cgu>.rcgu.o`, kept with split-debuginfo=unpacked), so we know all outputs.
        let after = listing(&self.out_dir);
        let objects = format!("{}.", self.stem);
        for (n, m) in &after {
            if before.get(n) != Some(m) && !artifacts.contains(n) {
                if n.to_string_lossy().starts_with(&objects) {
                    artifacts.insert(n.clone());
                } else {
                    return Err(bad(format!("unannounced output {n:?}")));
                }
            }
        }
        // With native search paths, an rlib may have bundled a static library from them, whose
        // content we don't verify: record it only if it holds nothing but rustc's own members.
        if self.native_search {
            for n in artifacts.iter().filter(|n| n.to_string_lossy().ends_with(".rlib")) {
                let members = ar_members(&fs::read(self.out_dir.join(n))?).ok_or_else(|| bad(format!("{n:?}: not an archive")))?;
                if let Some(m) = members.iter().find(|m| !(m.starts_with("__.SYMDEF") || m.starts_with("lib.rmeta") || m.starts_with(&objects) || m.is_empty())) {
                    return Err(bad(format!("{n:?} bundles {m:?} (native library)")));
                }
            }
        }
        let d = self.out_dir.join(format!("{}.d", self.stem));
        if !artifacts.contains(d.file_name().unwrap()) {
            return Err(bad("no dep-info".into()));
        }
        let dep_info = fs::read_to_string(&d)?;
        let (_, deps, mut env_deps) = parse_dep_info(&dep_info);
        // OUT_DIR names this unit's directory in the workspace, so it differs between workspaces.
        // Its value may only be used to find files (`include!(concat!(env!("OUT_DIR"), ..))`),
        // which are inputs; a crate that embeds it is caught below. Every other env-dep must match.
        if let Some(Some(v)) = env_deps.get_mut("OUT_DIR") {
            *v = self.n(v);
        }
        // Inputs: every file the dep-info names (sources, include!/include_bytes! files, OUT_DIR
        // files) except this unit's own outputs, the crate root, the --extern crates and the
        // linked transitive crates.
        let mut inputs = BTreeMap::new();
        let own = |p: &str| Path::new(p).parent() == Some(self.out_dir.as_path());
        for p in deps.iter().filter(|p| !own(p)).chain(&self.externs).chain(&self.link_libs).chain(std::iter::once(&self.root)) {
            let md = fs::metadata(p)?;
            if md.modified()? > started {
                return Err(bad(format!("input {p} changed while rustc ran")));
            }
            inputs.insert(self.n(p), hash_file(Path::new(p))?);
        }
        for (p, h) in pre {
            if inputs.get(p) != h.as_ref() {
                return Err(bad(format!("input {} changed while rustc ran", p.replace(WS_TOKEN, "<ws>"))));
            }
        }
        // The outputs must not name this workspace: a crate that embeds a path in it (`env!("OUT_DIR")`,
        // a `cargo:rustc-env` path, a path a build script generated) would make every reuser use
        // this workspace's files. --remap-path-prefix covers paths rustc itself writes, not those.
        let needles: Vec<memchr::memmem::Finder> = self.spellings.iter().map(|s| memchr::memmem::Finder::new(s.as_bytes()).into_owned()).collect();
        let mut outputs = vec![];
        for n in &artifacts {
            let p = self.out_dir.join(n);
            let md = fs::metadata(&p)?;
            if !md.is_file() {
                return Err(bad(format!("output {n:?} is not a file")));
            }
            let name = n.to_string_lossy().into_owned();
            if !plain_name(&name) {
                return Err(bad(format!("output name {name:?}")));
            }
            if *n != d.file_name().unwrap() && contains_any(&p, &needles)? {
                return Err(bad(format!("output {name} contains the workspace path")));
            }
            outputs.push(Output { name, size: md.len(), mtime_ns: mtime_ns(&md) });
        }
        outputs.sort_by(|a, b| a.name.cmp(&b.name));
        let out_dir_hash = match &self.env_out_dir {
            Some(d) => Some(hash_tree(d, &self.spellings).ok_or_else(|| bad(format!("OUT_DIR {} can't be hashed", d.display())))?),
            None => None,
        };
        let sc = Sidecar { key: self.key.clone(), inputs, env_deps, outputs, stderr: self.n(&stderr), dep_info: self.n(&dep_info), out_dir_hash };
        write_sidecar(sidecar, &sc)
    }
}

// ---------------------------------------------------------------- trusted donors: warm bases

/// The trusted dependency builds of base `base` (`jj aivs warm`): `target/.../build/<pkg>/<hash>/out`
/// unit directories with their records, outside every workspace.
pub fn warm_dir(home: &Path, base: &str) -> PathBuf {
    home.join("bases").join(format!("{base}.warm"))
}

/// What a warm build of a base is made from, as stored in `<warm dir>/.aivs-warm.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct WarmState {
    /// BLAKE3 over the base's identity (creation time, jj commit), its cargo inputs that decide
    /// the dependency graph and toolchain (`Cargo.toml`, `Cargo.lock`, `rust-toolchain{,.toml}`,
    /// `.cargo/config{,.toml}`), `rustc -vV` in the base and the wrapper's key version.
    pub inputs: String,
    /// The command it was warmed with (`--tests`, cargo arguments): warming again uses the same.
    pub tests: bool,
    pub cargo_args: Vec<String>,
}

/// The `inputs` fingerprint of base `base` (files at `tree`). `rustc_vv`: `rustc -vV` run in the
/// base (it names the toolchain a rust-toolchain file selects); None runs it.
/// The Cargo projects of a base tree that a warm builds, relative to the tree ("" for the root):
/// the tree's own `Cargo.toml`, else the shallowest directories with one (at most 4 levels down,
/// not in `node_modules`, `target` or hidden directories, never below another project), at most
/// `MAX_CARGO_ROOTS`. A monorepo with `native/<crate>/Cargo.toml` gets its crates warmed too.
pub fn cargo_roots(tree: &Path) -> Vec<String> {
    if tree.join("Cargo.toml").is_file() {
        return vec![String::new()];
    }
    let mut out = vec![];
    let mut level = vec![tree.to_path_buf()];
    for _ in 0..4 {
        let mut next = vec![];
        for d in level {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            let mut subs: Vec<PathBuf> = rd
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter(|e| {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    !n.starts_with('.') && n != "node_modules" && n != "target"
                })
                .map(|e| e.path())
                .collect();
            subs.sort();
            for sd in subs {
                if sd.join("Cargo.toml").is_file() {
                    if let Ok(rel) = sd.strip_prefix(tree) {
                        out.push(rel.to_string_lossy().into_owned());
                        if out.len() >= MAX_CARGO_ROOTS {
                            return out;
                        }
                    }
                } else {
                    next.push(sd);
                }
            }
        }
        level = next;
    }
    out.sort();
    out
}

pub const MAX_CARGO_ROOTS: usize = 8;

pub fn warm_inputs(home: &Path, base: &str, tree: &Path, rustc_vv: Option<&str>) -> String {
    let mut h = blake3::Hasher::new();
    h.update(KEY_VERSION.as_bytes());
    if let Ok(hd) = crate::base::read_header(home, base) {
        h.update(format!("\0{}\0{}\0{}", hd.created, hd.jj_rev.unwrap_or_default(), hd.source_dir).as_bytes());
    }
    for root in cargo_roots(tree) {
        for f in ["Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo/config.toml", ".cargo/config"] {
            let f = if root.is_empty() { f.to_string() } else { format!("{root}/{f}") };
            h.update(b"\0");
            h.update(f.as_bytes());
            match fs::read(tree.join(&f)) {
                Ok(b) => h.update(blake3::hash(&b).as_bytes()),
                Err(_) => h.update(b"-"),
            };
        }
    }
    let vv = match rustc_vv {
        Some(v) => v.to_string(),
        None => rustc_version_in(tree),
    };
    h.update(b"\0rustc\0");
    h.update(vv.as_bytes());
    h.finalize().to_hex().to_string()
}

/// `rustc -vV` in `dir` (`$RUSTC`, else rustc on PATH; rustup's proxy honours a rust-toolchain file
/// there). Empty if it can't run.
pub fn rustc_version_in(dir: &Path) -> String {
    Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .arg("-vV")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}


/// The state recorded with base `base`'s warm build, if any.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // the maintenance daemon is macOS-only
pub fn read_warm_state(home: &Path, base: &str) -> Option<WarmState> {
    serde_json::from_slice(&fs::read(warm_dir(home, base).join(WARM_STATE)).ok()?).ok()
}

/// Process group of the cargo build a background warm runs (0: none): the daemon stops it
/// when it stops.
static WARM_CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

static WARM_PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Stop the cargo build of a background warm, if one runs (its whole process group).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // the maintenance daemon is macOS-only
pub fn kill_warm_child() {
    let g = WARM_CHILD.load(std::sync::atomic::Ordering::Relaxed);
    if g > 0 {
        // SAFETY: plain kills of a process group we created (continued, so it can exit).
        unsafe {
            libc::kill(-g, libc::SIGTERM);
            libc::kill(-g, libc::SIGCONT);
        }
    }
}

/// Pause (SIGSTOP) or resume (SIGCONT) the cargo build of a background warm, if one runs: the
/// daemon pauses it while workspaces are being built, so it never competes with them. Returns
/// whether a warm build is paused now.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // the maintenance daemon is macOS-only
pub fn pause_warm_child(pause: bool) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let g = WARM_CHILD.load(Relaxed);
    if g <= 0 {
        WARM_PAUSED.store(false, Relaxed);
        return false;
    }
    if WARM_PAUSED.load(Relaxed) != pause {
        // SAFETY: plain kill of a process group we created.
        unsafe { libc::kill(-g, if pause { libc::SIGSTOP } else { libc::SIGCONT }) };
        WARM_PAUSED.store(pause, Relaxed);
    }
    pause
}

pub struct Warm<'a> {
    pub home: &'a Path,
    pub base: &'a str,
    /// The base's files (`<home>/bases/<base>.tree`).
    pub tree: &'a Path,
    /// The aivs binary.
    pub exe: &'a Path,
    /// Also `cargo test --no-run` (dev-dependencies, test profile).
    pub tests: bool,
    /// Extra arguments for every cargo command (e.g. `--release`, `--all-features`).
    pub cargo_args: &'a [String],
    /// Run cargo at background priority (the maintenance daemon).
    pub background: bool,
    /// Where cargo's output goes (default: inherited).
    pub log: Option<&'a fs::File>,
    /// Written to `<warm dir>/.aivs-warm.json` (what the warm build was made from).
    pub state: Option<&'a str>,
}

/// `<home>/warm.pgid`: the process group of a background warm's cargo build while it runs.
pub const WARM_PGID: &str = "warm.pgid";

/// In a warm directory: what it was built from (maint.rs reads it to decide whether to warm again).
pub const WARM_STATE: &str = ".aivs-warm.json";

/// Build base `w.base` through the wrapper in a temporary clone (`<home>/tmp/warm-<pid>/<base>`, a
/// fresh `target/`) and keep its recorded dependency units as `warm_dir`, replacing the previous
/// ones. Returns the number of units kept. The caller holds `warm_lock` (warms of one home are
/// serialized); temporary trees of interrupted warms are removed first.
pub fn warm_locked(w: &Warm) -> io::Result<(usize, Duration)> {
    let t = Instant::now();
    if !w.home.is_dir() {
        return Err(io::Error::other(format!("{} is gone", w.home.display())));
    }
    sweep_stale_warm_tmp(w.home);
    let tmp = w.home.join("tmp").join(format!("warm-{}", std::process::id()));
    if tmp.exists() {
        crate::reflink::remove_tree(&tmp)?;
    }
    fs::create_dir_all(&tmp)?;
    let tmp = fs::canonicalize(&tmp)?;
    let r = warm_in(w, &tmp);
    let _ = crate::reflink::remove_tree(&tmp);
    r.map(|n| (n, t.elapsed()))
}

/// Serializes warms (and the sweep of their temporary trees) on one home. `wait`: block, else
/// None if another warm runs.
pub fn warm_lock(home: &Path, wait: bool) -> io::Result<Option<fs::File>> {
    use std::os::fd::AsRawFd as _;
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(home.join("warm.lock"))?;
    let op = if wait { libc::LOCK_EX } else { libc::LOCK_EX | libc::LOCK_NB };
    // SAFETY: flock on an fd we own.
    if unsafe { libc::flock(f.as_raw_fd(), op) } != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        return Err(e);
    }
    Ok(Some(f))
}

/// Is process `pid` gone?
fn pid_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    pid > 0 && unsafe { libc::kill(pid, 0) } != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Remove `<home>/tmp/warm-<pid>` trees whose warm process is gone (killed or interrupted while it
/// built: they hold a whole `target/`, often gigabytes). Returns how many were removed.
pub fn sweep_stale_warm_tmp(home: &Path) -> usize {
    let Ok(rd) = fs::read_dir(home.join("tmp")) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix("warm-").and_then(|p| p.parse::<i32>().ok()) else { continue };
        if pid as u32 != std::process::id() && pid_gone(pid) && crate::reflink::remove_tree(&e.path()).is_ok() {
            n += 1;
        }
    }
    n
}

/// The maintenance daemon is stopping (SIGTERM): no new cargo run.
fn stopping() -> bool {
    #[cfg(target_os = "macos")]
    return crate::dedup::STOP.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(target_os = "macos"))]
    return false;
}

fn warm_in(w: &Warm, tmp: &Path) -> io::Result<usize> {
    let ws = tmp.join(w.base);
    crate::reflink::clone_dir(w.tree, &ws)?;
    let roots = cargo_roots(&ws);
    for r in &roots {
        let t = ws.join(r).join("target");
        if t.exists() {
            crate::reflink::remove_tree(&t)?; // everything is compiled (and recorded) here
        }
    }
    let script = tmp.join(".aivs-rustc");
    write_atomic(
        &script,
        &format!(
            "#!/bin/sh\n{MARK}: rustc wrapper of `jj aivs warm`\nexec {} __aivs-rustc --home {} {} {} \"$@\"\n",
            sh_quote(&w.exe.to_string_lossy()),
            sh_quote(&w.home.to_string_lossy()),
            sh_quote(&tmp.to_string_lossy()),
            Mode { remap: true, reuse: true, from_workspaces: false }.arg()
        ),
        0o755,
    )?;
    // Outputs must land in `<project>/target`, whatever the user's cargo config says
    // (`build.target-dir`, `build.build-dir` in `$CARGO_HOME/config.toml` or the repository):
    // command-line `--config` wins over config files and the environment.
    let cargo = |dir: &Path, args: &[&str]| -> io::Result<()> {
        let target = toml_str(&dir.join("target").to_string_lossy());
        let mut c = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        c.args(args)
            .arg("--config")
            .arg(format!("build.target-dir={target}"))
            .arg("--config")
            .arg(format!("build.build-dir={target}"))
            .args(w.cargo_args)
            .current_dir(dir)
            .env("RUSTC_WRAPPER", &script)
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR");
        if let Some(log) = w.log {
            c.stdout(log.try_clone()?).stderr(log.try_clone()?).stdin(Stdio::null());
        }
        let st = if w.background {
            // Its own process group (stopped with the daemon), at background priority.
            c.process_group(0);
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                c.pre_exec(|| {
                    crate::sys::background_self();
                    Ok(())
                })
            };
            let mut child = c.spawn()?;
            WARM_PAUSED.store(false, std::sync::atomic::Ordering::Relaxed);
            WARM_CHILD.store(child.id() as i32, std::sync::atomic::Ordering::Relaxed);
            if stopping() {
                kill_warm_child(); // the stop came while it started (the daemon keeps killing too)
            }
            // A daemon killed with SIGKILL can't continue a paused build: the next one ends it (maint.rs).
            let _ = fs::write(w.home.join(WARM_PGID), child.id().to_string());
            let r = child.wait();
            WARM_CHILD.store(0, std::sync::atomic::Ordering::Relaxed);
            let _ = fs::remove_file(w.home.join(WARM_PGID));
            r?
        } else {
            c.status()?
        };
        if !st.success() {
            return Err(io::Error::other(format!("cargo {} failed in {} ({st})", args.join(" "), dir.display())));
        }
        Ok(())
    };
    // Each project: build (and test --no-run). A nested project that fails doesn't stop the others;
    // with only the root project (the usual case) its failure is the warm's.
    let mut first_err: Option<io::Error> = None;
    for r in &roots {
        if w.background && stopping() {
            return Err(io::Error::other("interrupted"));
        }
        let dir = ws.join(r);
        let res = cargo(&dir, &["build"]).and_then(|_| if w.tests { cargo(&dir, &["test", "--no-run"]) } else { Ok(()) });
        if let Err(e) = res {
            if roots.len() == 1 || stopping() {
                return Err(e);
            }
            if let Some(mut log) = w.log {
                use std::io::Write as _;
                let _ = writeln!(log, "aivs: warming {} failed: {e}", if r.is_empty() { "." } else { r });
            }
            first_err.get_or_insert(e);
        }
    }
    // Keep only the unit directories that hold a record.
    let new = tmp.join("warm");
    let mut n = 0;
    let mut stack: Vec<PathBuf> = roots.iter().map(|r| ws.join(r).join("target")).collect();
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        let mut records = 0;
        let mut subdirs = vec![];
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let ft = e.file_type()?;
            if ft.is_dir() {
                subdirs.push(e.path());
            } else if ft.is_file() && name.starts_with(SIDECAR_PREFIX) && name.ends_with(".json") && !name.contains(".tmp.") {
                records += 1;
            }
        }
        if records > 0 {
            let dst = new.join(d.strip_prefix(&ws).map_err(io::Error::other)?);
            fs::create_dir_all(dst.parent().unwrap())?;
            fs::rename(&d, &dst)?;
            n += records;
        } else {
            stack.extend(subdirs);
        }
    }
    if n == 0 {
        if let Some(e) = first_err {
            return Err(e);
        }
    }
    if n == 0 {
        // Keep the previous warm build: an empty one would only make every workspace compile.
        return Err(io::Error::other(
            "cargo succeeded, but no dependency unit was recorded (no registry or git dependencies, or the \
             outputs went elsewhere); the previous warm build, if any, is kept",
        ));
    }
    fs::create_dir_all(&new)?;
    if let Some(state) = w.state {
        fs::write(new.join(WARM_STATE), state)?;
    }
    let dst = warm_dir(w.home, w.base);
    let old = tmp.join("old");
    if dst.exists() {
        fs::rename(&dst, &old)?;
    }
    fs::rename(&new, &dst)?;
    Ok(n)
}

/// Member names of a Unix `ar` archive (BSD `#1/len` and GNU `//` long names).
fn ar_members(b: &[u8]) -> Option<Vec<String>> {
    let mut v = vec![];
    let mut i = b.strip_prefix(b"!<arch>\n").map(|_| 8)?;
    let mut gnu_names: &[u8] = &[];
    while i + 60 <= b.len() {
        let h = &b[i..i + 60];
        let name = std::str::from_utf8(&h[..16]).ok()?.trim_end();
        let size: usize = std::str::from_utf8(&h[48..58]).ok()?.trim().parse().ok()?;
        let data = b.get(i + 60..i + 60 + size)?;
        let n = if let Some(l) = name.strip_prefix("#1/") {
            let l: usize = l.parse().ok()?;
            String::from_utf8_lossy(data.get(..l)?).trim_end_matches('\0').to_string()
        } else if name == "//" {
            gnu_names = data;
            String::new()
        } else if name == "/" || name == "/SYM64/" {
            String::new()
        } else if let Some(off) = name.strip_prefix('/').and_then(|o| o.parse::<usize>().ok()) {
            let rest = gnu_names.get(off..)?;
            let end = rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
            String::from_utf8_lossy(&rest[..end]).trim_end_matches('/').to_string()
        } else {
            name.trim_end_matches('/').to_string()
        };
        v.push(n);
        i += 60 + size + (size & 1);
    }
    Some(v)
}

fn touch_now(p: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other)?;
    if unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), std::ptr::null(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn listing(dir: &Path) -> HashMap<OsString, (u64, i128)> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with(SIDECAR_PREFIX))
                .filter_map(|e| e.metadata().ok().map(|md| (e.file_name(), (md.len(), mtime_ns(&md)))))
                .collect()
        })
        .unwrap_or_default()
}

fn write_sidecar(p: &Path, sc: &Sidecar) -> io::Result<()> {
    let tmp = p.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(sc)?)?;
    fs::rename(&tmp, p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn cargo_roots_finds_nested_projects_outside_node_modules() {
        let d = crate::sys::test_dir("cargoroots");
        for p in ["native/a", "native/b/sub", "tools/x/y", "node_modules/z", "web/target/t", ".hidden/h"] {
            fs::create_dir_all(d.join(p)).unwrap();
            fs::write(d.join(p).join("Cargo.toml"), "").unwrap();
        }
        fs::create_dir_all(d.join("native/a/inner")).unwrap();
        fs::write(d.join("native/a/inner/Cargo.toml"), "").unwrap(); // below another project
        assert_eq!(cargo_roots(&d), ["native/a", "native/b/sub", "tools/x/y"]);
        fs::write(d.join("Cargo.toml"), "").unwrap();
        assert_eq!(cargo_roots(&d), [""]);
    }

    #[test]
    fn norm_respects_component_boundaries() {
        assert_eq!(norm("/m/a1/target:/m/a10/x /m/a1", "/m/a1", "@"), "@/target:/m/a10/x @");
        assert_eq!(norm("--remap=/m/a1=.", "/m/a1", "@"), "--remap=@=.");
    }

    #[test]
    fn ws_root() {
        let m = s(&["/r/.jj/aivs/workspaces"]);
        assert_eq!(ws_root_of("/r/.jj/aivs/workspaces/a1/target/debug", &m).as_deref(), Some("/r/.jj/aivs/workspaces/a1"));
        assert_eq!(ws_root_of("/r/.jj/aivs/workspaces/a1", &m).as_deref(), Some("/r/.jj/aivs/workspaces/a1"));
        assert_eq!(ws_root_of("/r/.jj/aivs/workspaces/.cargo/x", &m), None);
        assert_eq!(ws_root_of("/r/.jj/aivs/workspacesX/a1", &m), None);
        assert_eq!(ws_root_of("/elsewhere", &m), None);
    }

    #[test]
    fn parse_cargo_command_line() {
        let a = s(&[
            "--crate-name", "serde", "--edition=2021", "/reg/serde-1.0/src/lib.rs", "--error-format=json",
            "--json=diagnostic-rendered-ansi,artifacts,future-incompat", "--crate-type", "lib",
            "--emit=dep-info,metadata,link", "-C", "embed-bitcode=no", "-C", "debuginfo=2", "-C", "metadata=ab",
            "-C", "extra-filename=-ab", "--out-dir", "/w/a1/target/debug/build/serde/ab/out", "-L",
            "dependency=/w/a1/target/debug/deps", "--extern", "serde_derive=/w/a1/target/x/libserde_derive-1.dylib",
            "--cap-lints", "allow",
        ]);
        let v = parse(&a);
        assert_eq!(v.crate_name.as_deref(), Some("serde"));
        assert_eq!(v.extra_filename, "-ab");
        assert_eq!(v.emit, s(&["dep-info", "metadata", "link"]));
        assert_eq!(v.inputs, s(&["/reg/serde-1.0/src/lib.rs"]));
        assert_eq!(v.externs, s(&["/w/a1/target/x/libserde_derive-1.dylib"]));
        assert!(v.cap_lints && !v.opaque && !v.print && !links(&v));
        let v = parse(&s(&["--crate-name", "x", "src/main.rs", "-l", "static=foo", "-L", "native=/o"]));
        assert!(v.opaque && v.native_search && links(&v));
        let v = parse(&s(&["--crate-name", "x", "/reg/x/src/lib.rs", "--crate-type", "lib", "-C", "linker=cc", "-L", "native=/o"]));
        assert!(!v.opaque && v.native_search && !links(&v));
        assert!(parse(&s(&["-", "--crate-name", "___", "--print=file-names"])).print);
    }

    #[test]
    fn ar_member_names() {
        // BSD long names (#1/len), as written on macOS, and a GNU name table.
        let mut bsd = b"!<arch>\n".to_vec();
        for (n, data) in [("lib.rmeta", &b"abc"[..]), ("x-1.x.0-cgu.0.rcgu.o", &b"objx"[..])] {
            let body = [format!("{n}\0\0").into_bytes(), data.to_vec()].concat();
            bsd.extend(format!("{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", format!("#1/{}", n.len() + 2), 0, 0, 0, 644, body.len()).as_bytes());
            bsd.extend(&body);
            if body.len() % 2 == 1 {
                bsd.push(b'\n');
            }
        }
        assert_eq!(ar_members(&bsd).unwrap(), vec!["lib.rmeta".to_string(), "x-1.x.0-cgu.0.rcgu.o".to_string()]);
        let names = b"a_very_long_member_name.o/\n";
        let mut gnu = b"!<arch>\n".to_vec();
        gnu.extend(format!("{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", "//", 0, 0, 0, 0, names.len()).as_bytes());
        gnu.extend(names);
        gnu.push(b'\n'); // odd length: padded
        gnu.extend(format!("{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n", "/0", 0, 0, 0, 644, 2).as_bytes());
        gnu.extend(b"zz");
        assert_eq!(ar_members(&gnu).unwrap(), vec![String::new(), "a_very_long_member_name.o".to_string()]);
        assert!(ar_members(b"not an archive").is_none());
    }

    #[test]
    fn dep_info() {
        let t = "/o/libx-1.rmeta: /reg/x/src/lib.rs /reg/x/src/a\\ b.rs /o/gen.rs\n\n/o/x-1.d: /reg/x/src/lib.rs\n\n\
                 /reg/x/src/lib.rs:\n/reg/x/src/a\\ b.rs:\n\n# env-dep:CARGO_PKG_NAME=x\n# env-dep:OPT\n# env-dep:ML=a\\nb\n";
        let (targets, deps, env) = parse_dep_info(t);
        assert!(targets.contains(&"/o/libx-1.rmeta".to_string()) && !targets.contains(&"/reg/x/src/lib.rs".to_string()));
        assert!(deps.contains(&"/reg/x/src/a b.rs".to_string()) && deps.contains(&"/o/gen.rs".to_string()));
        assert_eq!(env.get("CARGO_PKG_NAME"), Some(&Some("x".to_string())));
        assert_eq!(env.get("OPT"), Some(&None));
        assert_eq!(env.get("ML"), Some(&Some("a\nb".to_string())));
    }

    #[test]
    fn install_and_remove() {
        let d = crate::sys::test_dir("cargowrap");
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        install(&d, Path::new("/h"), Mode { remap: true, reuse: true, from_workspaces: false }, Path::new("/bin/aivs")).unwrap();
        let cfg = fs::read_to_string(d.join(".cargo/config.toml")).unwrap();
        assert!(cfg.contains("rustc-wrapper") && cfg.contains(SCRIPT));
        let sh = fs::read_to_string(d.join(".cargo").join(SCRIPT)).unwrap();
        assert!(sh.contains("__aivs-rustc --home '/h' ") && sh.contains("remap,reuse \"$@\""));
        install(&d, Path::new("/h"), Mode { remap: false, reuse: false, from_workspaces: false }, Path::new("/bin/aivs")).unwrap();
        assert!(!d.join(".cargo").exists());
        // A config we didn't write is never touched.
        fs::create_dir_all(d.join(".cargo")).unwrap();
        fs::write(d.join(".cargo/config.toml"), "[build]\n").unwrap();
        assert!(install(&d, Path::new("/h"), Mode { remap: true, reuse: true, from_workspaces: false }, Path::new("/bin/aivs")).is_err());
        install(&d, Path::new("/h"), Mode { remap: false, reuse: false, from_workspaces: false }, Path::new("/bin/aivs")).unwrap();
        assert_eq!(fs::read_to_string(d.join(".cargo/config.toml")).unwrap(), "[build]\n");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn mode_args() {
        for m in [
            Mode { remap: true, reuse: true, from_workspaces: true },
            Mode { remap: true, reuse: true, from_workspaces: false },
            Mode { remap: true, reuse: false, from_workspaces: false },
            Mode { remap: false, reuse: false, from_workspaces: false },
        ] {
            assert_eq!(Mode::parse(m.arg()), m);
        }
        assert_eq!(Mode::parse("reuse,workspaces"), Mode { remap: false, reuse: false, from_workspaces: false });
    }

    #[test]
    fn output_names() {
        for ok in ["libx-1.rlib", "x-1.d", "x-1.x.0.rcgu.o", "build_script_build-1"] {
            assert!(plain_name(ok), "{ok}");
        }
        for bad in ["", ".", "..", "../x", "a/b", "/etc/passwd", "a\0b", ".aivs-tmp.1.x", ".aivs-tmp", ".aivs-rustc-x.json"] {
            assert!(!plain_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn workspace_spellings() {
        let m = s(&["/tmp/r/ws"]);
        let v = spellings("/tmp/r/ws/a1", &m);
        assert!(v.contains(&"/tmp/r/ws/a1".to_string()) && v.contains(&"/private/tmp/r/ws/a1".to_string()));
        assert!(v.windows(2).all(|w| w[0].len() >= w[1].len()), "longest first: {v:?}");
        let v = spellings("/private/var/x/a1", &s(&["/private/var/x"]));
        assert!(v.contains(&"/var/x/a1".to_string()));
        // Normalizing with every spelling: the longer one first.
        assert_eq!(norm_all("/private/tmp/r/ws/a1/t /tmp/r/ws/a1/u", &spellings("/tmp/r/ws/a1", &m), "@"), "@/t @/u");
    }

    #[test]
    fn linker_args() {
        let a = s(&["--crate-name", "pm", "/reg/pm/src/lib.rs", "--crate-type", "proc-macro", "-C", "extra-filename=-1", "--target", "aarch64-apple-darwin"]);
        let m = s(&["/m"]);
        let v = remap_args(&parse(&a), "/m/a1", &m, "pm");
        assert!(v.iter().any(|x| x.contains("oso_prefix")) && v.iter().any(|x| x.contains("install_name,@rpath/libpm-1.dylib")));
        for extra in [&["-C", "linker=/usr/bin/clang"][..], &["-Clinker-flavor=gcc"][..]] {
            let mut b = a.clone();
            b.extend(s(extra));
            let inv = parse(&b);
            assert!(inv.custom_linker);
            let v = remap_args(&inv, "/m/a1", &m, "pm");
            assert_eq!(v, vec!["--remap-path-prefix=/m/a1=.".to_string()], "no ld64 arguments with {extra:?}");
        }
        let inv = parse(&s(&["--crate-name", "x", "/r/x.rs", "-L", "dependency=/m/a1/t/build/y/1/out", "-Lcrate=/z/out", "-L", "native=/n"]));
        assert_eq!(inv.dep_dirs, s(&["/m/a1/t/build/y/1/out", "/z/out"]));
        assert!(inv.native_search && !inv.custom_linker);
    }

    #[test]
    fn rustc_wrapper_settings() {
        assert_eq!(rustc_wrapper_in("[build]\nrustc-wrapper = \"sccache\"\n").as_deref(), Some("sccache"));
        assert_eq!(rustc_wrapper_in("build.rustc-wrapper = '/x/y'\n").as_deref(), Some("/x/y"));
        assert_eq!(rustc_wrapper_in("[build]\nrustc-wrapper = \"\"\n"), None);
        assert_eq!(rustc_wrapper_in("[target.x]\nrustc-wrapper = \"a\"\n[build]\njobs = 2\n"), None);
    }

    #[test]
    fn untrusted_stderr_keeps_only_own_artifacts() {
        let outs = vec![Output { name: "libx-1.rlib".into(), size: 0, mtime_ns: 0 }];
        let s = "{\"$message_type\":\"artifact\",\"artifact\":\"/w/o/libx-1.rlib\",\"emit\":\"link\"}\n\
                 {\"$message_type\":\"artifact\",\"artifact\":\"/etc/libx-1.rlib\",\"emit\":\"link\"}\n\
                 {\"$message_type\":\"diagnostic\",\"rendered\":\"\\u001b]0;pwned\\u0007\"}\n\x1b[2J raw\n";
        let o = untrusted_stderr(s, Path::new("/w/o"), &outs);
        assert_eq!(o.lines().count(), 1);
        assert!(o.contains("/w/o/libx-1.rlib") && !o.contains('\x1b') && !o.contains("pwned"));
    }

    #[test]
    fn key_env_allowlist() {
        for k in ["CARGO", "CARGO_PKG_NAME", "CARGO_PKG_VERSION_MAJOR", "CARGO_MANIFEST_DIR", "CARGO_CRATE_NAME", "CARGO_CFG_UNIX",
            "CARGO_FEATURE_STD", "CARGO_PRIMARY_PACKAGE", "OUT_DIR", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET", "RUSTC_BOOTSTRAP",
            "RUSTUP_TOOLCHAIN", "RUST_TARGET_PATH", "CARGO_ENCODED_RUSTFLAGS"]
        {
            assert!(key_env_var(k), "{k}");
        }
        for k in ["CARGO_TERM_COLOR", "CARGO_TERM_PROGRESS_WHEN", "CARGO_NET_RETRY", "CARGO_NET_OFFLINE", "CARGO_HTTP_TIMEOUT",
            "CARGO_REGISTRY_TOKEN", "CARGO_REGISTRIES_X_TOKEN", "CARGO_HOME", "CARGO_MAKEFLAGS", "CARGO_BUILD_JOBS", "HOME", "PATH"]
        {
            assert!(!key_env_var(k), "{k}");
        }
        assert_eq!(redact("MY_API_TOKEN", "s3cr3t"), "<redacted>");
        assert_eq!(redact("CARGO_PKG_NAME", "x"), "x");
    }

    #[test]
    fn codegen_long_form() {
        for a in [&["--codegen", "linker=/x/cc"][..], &["--codegen=linker=/x/cc"][..], &["-Clinker=/x/cc"][..]] {
            let mut v = s(&["--crate-name", "pm", "/reg/pm/src/lib.rs", "--crate-type", "proc-macro"]);
            v.extend(s(a));
            let inv = parse(&v);
            assert!(inv.custom_linker && inv.native_search, "{a:?}");
        }
        assert_eq!(parse(&s(&["--codegen", "extra-filename=-9"])).extra_filename, "-9");
    }

    #[test]
    fn repo_config_wrapper_disables_aivs() {
        let d = crate::sys::test_dir("wrapconf");
        let _ = fs::remove_dir_all(&d);
        let (src, tree, mnt) = (d.join("repo"), d.join("repo/.jj/aivs/bases/main.tree"), d.join("repo/.jj/aivs/workspaces"));
        for p in [&src, &tree, &mnt] {
            fs::create_dir_all(p.join(".cargo")).unwrap();
        }
        let cfg = "[build]\nrustc-wrapper = \"/opt/sccache\"\n";
        fs::write(src.join(".cargo/config.toml"), cfg).unwrap();
        fs::write(tree.join(".cargo/config.toml"), cfg).unwrap();
        let v = wrapper_conflicts(&mnt, &[(tree.clone(), Some(fs::canonicalize(&src).unwrap()))]);
        let v: Vec<&String> = v.iter().filter(|w| w.contains("/opt/sccache") && !w.starts_with("RUSTC_WRAPPER")).collect();
        assert_eq!(v.len(), 1, "one warning for the repository's file: {v:?}");
        assert!(v[0].contains("does NOT run") && v[0].contains(&src.join(".cargo/config.toml").display().to_string()), "{}", v[0]);
        // Only above the workspaces (not in the base): aivs' config wins there.
        fs::remove_file(tree.join(".cargo/config.toml")).unwrap();
        let v = wrapper_conflicts(&mnt, &[(tree.clone(), Some(src.clone()))]);
        assert!(v.iter().any(|w| w.contains("/opt/sccache") && w.contains("replaces it")), "{v:?}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn out_dir_tree_hash() {
        let d = crate::sys::test_dir("hashtree");
        let _ = fs::remove_dir_all(&d);
        for w in ["a1", "a2"] {
            fs::create_dir_all(d.join(w).join("o/sub")).unwrap();
            fs::write(d.join(w).join("o/gen.rs"), format!("const P: &str = \"{}/x\";", d.join(w).display())).unwrap();
            fs::write(d.join(w).join("o/sub/data"), "same").unwrap();
        }
        let sp = |w: &str| spellings(&d.join(w).to_string_lossy(), &[d.to_string_lossy().into_owned()]);
        let (h1, h2) = (hash_tree(&d.join("a1/o"), &sp("a1")), hash_tree(&d.join("a2/o"), &sp("a2")));
        assert!(h1.is_some());
        assert_eq!(h1, h2, "a file naming its own workspace hashes the same");
        fs::write(d.join("a2/o/sub/extra"), "untracked").unwrap();
        assert_ne!(h1, hash_tree(&d.join("a2/o"), &sp("a2")), "an extra file changes it");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn stale_warm_trees_are_swept() {
        let h = crate::sys::test_dir("warmsweep");
        let _ = fs::remove_dir_all(&h);
        // A pid that is surely gone: a child that has exited and been reaped.
        let dead = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = dead.id();
        let mut dead = dead;
        dead.wait().unwrap();
        for p in [format!("warm-{pid}"), format!("warm-{}", std::process::id()), "warm-x".into()] {
            fs::create_dir_all(h.join("tmp").join(p).join("main/target")).unwrap();
        }
        assert_eq!(sweep_stale_warm_tmp(&h), 1);
        assert!(!h.join(format!("tmp/warm-{pid}")).exists() && h.join(format!("tmp/warm-{}", std::process::id())).exists());
        fs::remove_dir_all(&h).unwrap();
    }
}
