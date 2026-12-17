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
//!   fixed install name.
//! * reuses non-local units (registry/git dependencies) compiled in a sibling workspace: if a sibling
//!   compiled the same unit with the same command line and environment, from inputs (sources, dep-info
//!   files, `--extern` crates) whose BLAKE3 hashes match this workspace's files now, its outputs are
//!   cloned (APFS clone: no space) instead of running rustc. Every compile the wrapper runs records
//!   that information next to its outputs (`.aivs-rustc-<crate><extra>.json`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde::{Deserialize, Serialize};

/// First line of the files we write; we only overwrite or remove files that start with it.
const MARK: &str = "# Written by aivs";
pub const SCRIPT: &str = "aivs-rustc";
const SIDECAR_PREFIX: &str = ".aivs-rustc-";
const KEY_VERSION: &str = "aivs-rustc-v2";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    /// `--remap-path-prefix=<ws>=.` (and the Apple link arguments).
    pub remap: bool,
    /// Reuse dependency units compiled in sibling workspaces. Needs `remap`.
    pub reuse: bool,
}

impl Mode {
    fn arg(&self) -> &'static str {
        match (self.remap, self.reuse) {
            (true, true) => "remap,reuse",
            (true, false) => "remap",
            _ => "off",
        }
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
/// that aivs didn't write is left alone (and the wrapper is not installed).
pub fn install(mnt: &Path, mode: Mode, exe: &Path) -> io::Result<()> {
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
             if [ -x \"$aivs\" ]; then exec \"$aivs\" __aivs-rustc {} {} \"$@\"; fi\n\
             exec \"$@\"\n",
            sh_quote(&exe_s),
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
    /// Native libraries (`-l`, which an rlib bundles) or @argfiles: things whose content we
    /// don't verify, so the unit is never reused.
    opaque: bool,
    /// `-L native=|all=|framework=` (or a bare `-L dir`), `-C linker`, `-C link-arg(s)`: cargo passes
    /// the native search paths of every dependency, and linker settings to every unit. They matter
    /// when linking, or (search paths) when an rlib bundles a static library.
    native_search: bool,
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
        } else if a == "-C" || (a.starts_with("-C") && a.len() > 2) {
            let c = if a == "-C" {
                i += 1;
                args.get(i).cloned().unwrap_or_default()
            } else {
                a[2..].to_string()
            };
            if let Some(x) = c.strip_prefix("extra-filename=") {
                v.extra_filename = x.to_string();
            } else if let Some(x) = c.strip_prefix("incremental=") {
                v.incremental = Some(x.to_string());
            } else if c.starts_with("link-arg") || c.starts_with("linker") || c.starts_with("link-self-contained") {
                v.native_search = true; // only matters when linking
            }
        } else if a == "-L" || (a.starts_with("-L") && a.len() > 2) {
            let x = if a == "-L" {
                i += 1;
                args.get(i).cloned().unwrap_or_default()
            } else {
                a[2..].to_string()
            };
            if !x.starts_with("dependency=") && !x.starts_with("crate=") {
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

/// Entry point: `aivs __aivs-rustc <mnt> <mode> <rustc> <args...>`.
pub fn run(args: &[String]) -> ExitCode {
    let [mnt, mode, prog, rest @ ..] = args else {
        eprintln!("usage: aivs __aivs-rustc <mnt> <mode> <rustc> [args...]");
        return ExitCode::from(2);
    };
    let mut cmd = match std::env::var("AIVS_RUSTC_WRAPPER") {
        Ok(w) if !w.is_empty() => {
            let mut c = Command::new(w);
            c.arg(prog);
            c
        }
        _ => Command::new(prog),
    };
    cmd.args(rest);
    let mode = Mode { remap: mode.contains("remap"), reuse: mode.contains("reuse") };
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
    // Same flags for every spelling of the workspace path (e.g. /tmp and /private/tmp).
    for m in &mnts {
        let w = format!("{m}/{}", &ws[ws.rfind('/').unwrap() + 1..]);
        cmd.arg(format!("--remap-path-prefix={w}=."));
    }
    if is_apple(&inv) && links(&inv) {
        cmd.arg(format!("-Clink-arg=-Wl,-oso_prefix,{ws}/"));
        if inv.crate_types.iter().any(|t| t == "proc-macro") {
            cmd.arg(format!("-Clink-arg=-Wl,-install_name,@rpath/lib{crate_name}{}.dylib", inv.extra_filename));
        }
    }
    let Some(unit) = mode.reuse.then(|| Unit::new(&inv, rest, &ws, &mnts, &cwd, prog)).flatten() else {
        return exec(cmd);
    };
    unit.remove_stale_tmps();
    let t0 = std::time::Instant::now();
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

/// What a compile in some workspace recorded next to its outputs.
#[derive(Serialize, Deserialize)]
struct Sidecar {
    key: String,
    /// Normalized path (workspace root = WS_TOKEN) → BLAKE3 hex.
    inputs: BTreeMap<String, String>,
    /// `env!`/`option_env!` dependencies from the dep-info: name → normalized value (None: unset).
    env_deps: BTreeMap<String, Option<String>>,
    outputs: Vec<Output>,
    /// rustc's stderr (artifact notifications, future-incompat reports), normalized.
    stderr: String,
}

struct Unit {
    ws: String,
    /// The unit's output directory relative to the workspace root.
    out_rel: String,
    out_dir: PathBuf,
    /// `<crate><extra-filename>`
    stem: String,
    key: String,
    externs: Vec<String>,
    /// The crate root source file.
    root: String,
    mnts: Vec<String>,
    native_search: bool,
}

fn mtime_ns(md: &fs::Metadata) -> i128 {
    md.mtime() as i128 * 1_000_000_000 + md.mtime_nsec() as i128
}

fn hash_file(p: &Path) -> io::Result<String> {
    let mut h = blake3::Hasher::new();
    h.update_mmap(p)?;
    Ok(h.finalize().to_hex().to_string())
}

/// Environment variables that reach rustc and can change its output.
fn key_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| {
            (k.starts_with("CARGO") && k != "CARGO_MAKEFLAGS")
                || k.ends_with("_DEPLOYMENT_TARGET")
                || matches!(k.as_str(), "OUT_DIR" | "SDKROOT" | "RUSTC_BOOTSTRAP" | "RUSTUP_TOOLCHAIN" | "AIVS_RUSTC_WRAPPER")
        })
        .collect()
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
    fn new(inv: &Inv, args: &[String], ws: &str, mnts: &[String], cwd: &str, prog: &str) -> Option<Unit> {
        let out = inv.out_dir.as_ref()?;
        let out_rel = out.strip_prefix(ws)?.strip_prefix('/')?.to_string();
        let p = Path::new(&out_rel);
        let per_unit = p.file_name()? == "out" && p.parent()?.parent()?.parent()?.file_name()? == "build";
        let local_src = inv.inputs.iter().any(|s| s == "-" || !s.starts_with('/') || ws_root_of(s, mnts).is_some());
        let native = inv.native_search && links(inv);
        if !inv.cap_lints || inv.incremental.is_some() || inv.opaque || native || !per_unit || local_src || inv.inputs.len() != 1 {
            return None;
        }
        if !inv.emit.iter().any(|e| e == "dep-info") {
            return None;
        }
        let mut h = blake3::Hasher::new();
        let dump = std::env::var_os("AIVS_RUSTC_DEBUG").is_some_and(|v| v == "key");
        let mut material = String::new();
        let mut add = |s: &str| {
            h.update(s.as_bytes());
            h.update(&[0]);
            if dump {
                material.push_str(s);
                material.push('\n');
            }
        };
        add(KEY_VERSION);
        add(prog);
        add(&norm(cwd, ws, WS_TOKEN));
        for a in args {
            // rendering width depends on the terminal, not the code
            if !a.starts_with("--diagnostic-width") {
                add(&norm(&a, ws, WS_TOKEN));
            }
        }
        for (k, v) in key_env() {
            add(&k);
            add(&norm(&v, ws, WS_TOKEN));
        }
        if dump {
            let _ = fs::write(format!("{out}/.aivs-rustc-key.txt"), material.replace('\0', "<WS>"));
        }
        Some(Unit {
            ws: ws.to_string(),
            out_dir: PathBuf::from(out),
            out_rel,
            stem: format!("{}{}", inv.crate_name.as_deref()?, inv.extra_filename),
            native_search: inv.native_search,
            key: h.finalize().to_hex().to_string(),
            externs: inv.externs.clone(),
            root: inv.inputs[0].clone(),
            mnts: mnts.to_vec(),
        })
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

    /// Other workspaces (and bases next to `<mnt>`) that could hold this unit.
    fn donors(&self) -> Vec<PathBuf> {
        let mnt = Path::new(&self.mnts[0]);
        let mut v = vec![];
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
                let sc = self.sidecar_in(&p.join(&self.out_rel));
                if sc.is_file() {
                    v.push(p);
                }
            }
        };
        add(mnt.to_path_buf(), "");
        if let Some(home) = mnt.parent() {
            add(home.join("bases"), ".tree");
        }
        v
    }

    /// Clone a sibling's outputs if everything they were built from matches this workspace now.
    fn try_reuse(&self) -> io::Result<bool> {
        let mut hashes: HashMap<PathBuf, Option<String>> = HashMap::new();
        let mut hash = |p: PathBuf| -> Option<String> { hashes.entry(p.clone()).or_insert_with(|| hash_file(&p).ok()).clone() };
        for donor in self.donors() {
            let dout = donor.join(&self.out_rel);
            let Ok(text) = fs::read_to_string(self.sidecar_in(&dout)) else { continue };
            let Ok(sc) = serde_json::from_str::<Sidecar>(&text) else { continue };
            if sc.key != self.key {
                debug(&format!("{}: {} built it differently", self.stem, donor.display()));
                continue;
            }
            if sc.env_deps.iter().any(|(k, v)| std::env::var(k).ok().map(|x| norm(&x, &self.ws, WS_TOKEN)) != *v) {
                debug(&format!("{}: env-deps differ from {}", self.stem, donor.display()));
                continue;
            }
            let mine = |p: &str| PathBuf::from(p.replace(WS_TOKEN, &self.ws));
            let extern_set: HashSet<String> = self.externs.iter().map(|e| norm(e, &self.ws, WS_TOKEN)).collect();
            if !extern_set.iter().all(|e| sc.inputs.contains_key(e)) || !sc.inputs.contains_key(&norm(&self.root, &self.ws, WS_TOKEN)) {
                continue;
            }
            if let Some((p, _)) = sc.inputs.iter().find(|(p, h)| hash(mine(p)).as_deref() != Some(h.as_str())) {
                debug(&format!("{}: input {p} differs from {}", self.stem, donor.display()));
                continue;
            }
            if self.clone_outputs(&donor, &dout, &sc)? {
                // This workspace can now serve the unit too.
                let mut sc2 = sc;
                for o in &mut sc2.outputs {
                    let md = fs::metadata(self.out_dir.join(&o.name))?;
                    (o.size, o.mtime_ns) = (md.len(), mtime_ns(&md));
                }
                write_sidecar(&self.sidecar_in(&self.out_dir), &sc2)?;
                let err = sc2.stderr.replace(WS_TOKEN, &self.ws);
                let mut e = io::stderr().lock();
                e.write_all(err.as_bytes())?;
                e.flush()?;
                debug(&format!("{}: reused from {}", self.stem, donor.display()));
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn clone_outputs(&self, donor: &Path, dout: &Path, sc: &Sidecar) -> io::Result<bool> {
        let unchanged = |o: &Output| fs::metadata(dout.join(&o.name)).is_ok_and(|md| md.len() == o.size && mtime_ns(&md) == o.mtime_ns);
        if !sc.outputs.iter().all(unchanged) {
            return Ok(false);
        }
        fs::create_dir_all(&self.out_dir)?;
        let mut tmps = vec![];
        let cleanup = |tmps: &[(PathBuf, PathBuf)]| tmps.iter().for_each(|(t, _)| drop(fs::remove_file(t)));
        let donor_root = donor.to_string_lossy();
        for o in &sc.outputs {
            let tmp = self.out_dir.join(format!(".aivs-tmp.{}.{}", std::process::id(), o.name));
            let _ = fs::remove_file(&tmp);
            let r = if o.name.ends_with(".d") {
                // dep-info names its own outputs (and OUT_DIR files): point it at this workspace.
                fs::read_to_string(dout.join(&o.name)).and_then(|t| fs::write(&tmp, norm(&t, &donor_root, &self.ws)))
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
        if let Err(e) = self.record(&sidecar, &before, buf) {
            debug(&format!("{}: not recorded: {e}", self.stem));
            let _ = fs::remove_file(&sidecar);
        }
        ExitCode::SUCCESS
    }

    fn record(&self, sidecar: &Path, before: &HashMap<OsString, (u64, i128)>, stderr: Vec<u8>) -> io::Result<()> {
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
        let (_, deps, mut env_deps) = parse_dep_info(&fs::read_to_string(&d)?);
        for v in env_deps.values_mut().flatten() {
            *v = norm(v, &self.ws, WS_TOKEN); // OUT_DIR
        }
        // Inputs: every file the dep-info names (sources, include!/include_bytes! files, OUT_DIR
        // files) except this unit's own outputs, the crate root, and the --extern crates.
        let mut inputs = BTreeMap::new();
        let own = |p: &str| Path::new(p).parent() == Some(self.out_dir.as_path());
        for p in deps.iter().filter(|p| !own(p)).chain(&self.externs).chain(std::iter::once(&self.root)) {
            inputs.insert(norm(p, &self.ws, WS_TOKEN), hash_file(Path::new(p))?);
        }
        let mut outputs = vec![];
        for n in &artifacts {
            let md = fs::metadata(self.out_dir.join(n))?;
            if !md.is_file() {
                return Err(bad(format!("output {n:?} is not a file")));
            }
            outputs.push(Output { name: n.to_string_lossy().into_owned(), size: md.len(), mtime_ns: mtime_ns(&md) });
        }
        outputs.sort_by(|a, b| a.name.cmp(&b.name));
        let sc = Sidecar { key: self.key.clone(), inputs, env_deps, outputs, stderr: norm(&stderr, &self.ws, WS_TOKEN) };
        write_sidecar(sidecar, &sc)
    }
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
        let d = std::env::temp_dir().join(format!("aivs-cargowrap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        install(&d, Mode { remap: true, reuse: true }, Path::new("/bin/aivs")).unwrap();
        let cfg = fs::read_to_string(d.join(".cargo/config.toml")).unwrap();
        assert!(cfg.contains("rustc-wrapper") && cfg.contains(SCRIPT));
        let sh = fs::read_to_string(d.join(".cargo").join(SCRIPT)).unwrap();
        assert!(sh.contains("__aivs-rustc") && sh.contains("remap,reuse"));
        install(&d, Mode { remap: false, reuse: false }, Path::new("/bin/aivs")).unwrap();
        assert!(!d.join(".cargo").exists());
        // A config we didn't write is never touched.
        fs::create_dir_all(d.join(".cargo")).unwrap();
        fs::write(d.join(".cargo/config.toml"), "[build]\n").unwrap();
        assert!(install(&d, Mode { remap: true, reuse: true }, Path::new("/bin/aivs")).is_err());
        install(&d, Mode { remap: false, reuse: false }, Path::new("/bin/aivs")).unwrap();
        assert_eq!(fs::read_to_string(d.join(".cargo/config.toml")).unwrap(), "[build]\n");
        fs::remove_dir_all(&d).unwrap();
    }
}
