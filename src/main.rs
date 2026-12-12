mod base;
mod fs;
mod reflink;
mod store;
mod ws;

use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const USAGE: &str = "aivs — incremental agent workspaces (phase 0 spike)

USAGE:
  aivs import <base-name> <dir> [--jj]       snapshot <dir> into the CAS as a base
  aivs mount <mnt> [--threads N] [--hash-threads N] [--ttl SECS] [--passthrough] [--no-writeback]
  aivs new <ws> --mnt <mnt> --base <base> [--jj-repo <dir>]
  aivs rm <ws> --mnt <mnt> [--jj-repo <dir>]
  aivs gc [--mnt <mnt>]                      mark & sweep unreferenced blobs
  aivs verify [--mnt <mnt>]                  prove the dedup invariant, report logical vs physical
  aivs du [--mnt <mnt>]                      per-workspace exclusive bytes
  aivs rustc-wrapper <rustc> <args..>       rustc wrapper that remaps the workspace path (makes
                                             outputs byte-identical across workspaces); for cargo use
                                             a symlink named aivs-rustc-wrapper as RUSTC_WRAPPER
  aivs reflink-probe <dir>
  aivs reflink-clone <src> <dst>

AIVS_HOME (default ~/.aivs) holds store/, bases/, ws/.";

fn home() -> PathBuf {
    std::env::var_os("AIVS_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".aivs"))
}

struct Args {
    pos: Vec<String>,
    flags: HashMap<String, String>,
}

fn parse(args: &[String]) -> Args {
    let mut pos = vec![];
    let mut flags = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(k) = a.strip_prefix("--") {
            let takes_val = !matches!(k, "jj" | "passthrough" | "writeback" | "no-writeback");
            if takes_val && i + 1 < args.len() {
                flags.insert(k.to_string(), args[i + 1].clone());
                i += 2;
                continue;
            }
            flags.insert(k.to_string(), String::new());
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }
    Args { pos, flags }
}

fn setxattr(path: &Path, name: &str, val: &str) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let p = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let n = std::ffi::CString::new(name).unwrap();
    let r = unsafe { libc::setxattr(p.as_ptr(), n.as_ptr(), val.as_ptr() as *const _, val.len(), 0) };
    if r != 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

fn run(cmd: &mut std::process::Command) -> Result<String> {
    let out = cmd.output().with_context(|| format!("spawning {cmd:?}"))?;
    if !out.status.success() {
        bail!("{cmd:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn main() -> Result<()> {
    // cargo's RUSTC_WRAPPER must be a bare executable: a symlink named aivs-rustc-wrapper works.
    let argv0 = std::env::args().next().unwrap_or_default();
    if Path::new(&argv0).file_name().and_then(|n| n.to_str()) == Some("aivs-rustc-wrapper") {
        let rest: Vec<String> = std::env::args().skip(1).collect();
        return rustc_wrapper(&rest);
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        println!("{USAGE}");
        return Ok(());
    }
    if argv[0] == "rustc-wrapper" {
        return rustc_wrapper(&argv[1..]);
    }
    let a = parse(&argv[1..]);
    let h = home();
    match argv[0].as_str() {
        "import" => {
            let [name, dir] = &a.pos[..] else { bail!("usage: aivs import <name> <dir>") };
            let dir = std::fs::canonicalize(dir)?;
            let store = store::Store::open(&h.join("store"))?;
            std::fs::create_dir_all(h.join("bases"))?;
            let jj_rev = if a.flags.contains_key("jj") {
                let id = run(std::process::Command::new("jj")
                    .current_dir(&dir)
                    .args(["log", "--no-graph", "--ignore-working-copy", "-r", "@", "-T", "commit_id"]))?;
                Some(id.trim().to_string())
            } else {
                None
            };
            let t = Instant::now();
            let (base, s) = base::import(&store, name, &dir, &[".jj", ".git"], jj_rev)?;
            base.save(&h.join("bases").join(format!("{name}.json")))?;
            println!(
                "imported base '{name}': {} files, {} dirs, {} bytes logical; {} new blobs ({} bytes) in {:.2?}",
                s.files, s.dirs, s.bytes, s.new_blobs, s.new_bytes, t.elapsed()
            );
        }
        "mount" => {
            let [mnt] = &a.pos[..] else { bail!("usage: aivs mount <mnt>") };
            let num = |k: &str, d: u64| a.flags.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
            let opts = fs::Opts {
                ttl: Duration::from_secs_f64(a.flags.get("ttl").and_then(|v| v.parse().ok()).unwrap_or(60.0)),
                threads: num("threads", 2) as usize,
                hash_threads: num("hash-threads", 8) as usize,
                passthrough: a.flags.contains_key("passthrough"),
                writeback: !a.flags.contains_key("no-writeback"),
            };
            eprintln!("aivs: mounting {mnt} with {opts:?}");
            fs::mount(&h, Path::new(mnt), opts)?;
        }
        "new" => {
            let [ws] = &a.pos[..] else { bail!("usage: aivs new <ws> --mnt M --base B") };
            let mnt = std::fs::canonicalize(a.flags.get("mnt").context("--mnt")?)?;
            let basename = a.flags.get("base").context("--base")?;
            let wsdir = mnt.join(ws);
            let t0 = Instant::now();
            std::fs::create_dir(&wsdir).with_context(|| format!("mkdir {wsdir:?}"))?;
            let t_mkdir = t0.elapsed();
            let mut t_jj = Duration::ZERO;
            if let Some(repo) = a.flags.get("jj-repo") {
                let b = base::Base::load(&h.join("bases").join(format!("{basename}.json")))?;
                let rev = b.disk.jj_rev.clone().context("base was imported without --jj")?;
                let t = Instant::now();
                // Only .jj/ metadata is written: no files are materialized.
                run(std::process::Command::new("jj").current_dir(repo).args([
                    "workspace", "add", "--name", ws, "--sparse-patterns", "empty", "-r", &rev,
                ]).arg(&wsdir))?;
                t_jj = t.elapsed();
            }
            let t = Instant::now();
            setxattr(&wsdir, "user.aivs.bind", basename).context("bind base")?;
            let t_bind = t.elapsed();
            let t = Instant::now();
            if let Some(repo) = a.flags.get("jj-repo") {
                // Adopt the base checkout's tree_state (full sparse patterns + file stat cache).
                // The FUSE view presents identical sizes/mtimes, so jj won't re-hash anything.
                let tmpl = Path::new(repo).join(".jj/working_copy/tree_state");
                std::fs::copy(&tmpl, wsdir.join(".jj/working_copy/tree_state"))?;
            }
            let t_adopt = t.elapsed();
            println!(
                "created {ws} in {:.1?} (mkdir {:.1?}, jj workspace add {:.1?}, bind {:.1?}, adopt tree_state {:.1?})",
                t0.elapsed(), t_mkdir, t_jj, t_bind, t_adopt
            );
        }
        "rm" => {
            let [ws] = &a.pos[..] else { bail!("usage: aivs rm <ws> --mnt M") };
            let mnt = PathBuf::from(a.flags.get("mnt").context("--mnt")?);
            if let Some(repo) = a.flags.get("jj-repo") {
                run(std::process::Command::new("jj").current_dir(repo).args(["workspace", "forget", ws]))?;
            }
            std::fs::remove_dir(mnt.join(ws))?;
            println!("removed {ws}");
        }
        "gc" => {
            if let Some(mnt) = a.flags.get("mnt") {
                setxattr(Path::new(mnt), "user.aivs.gc", "1")?;
                println!("{}", std::fs::read_to_string(h.join("last-gc.json")).unwrap_or_default());
            } else {
                let (bases, wss) = load_offline(&h)?;
                let store = store::Store::open(&h.join("store"))?;
                let mut live = HashSet::new();
                for b in bases.values() {
                    live.extend(b.all_hashes().copied());
                }
                for w in &wss {
                    live.extend(w.own_blobs().copied());
                }
                let (n, b) = store.sweep(&live)?;
                println!("{{\"blobs\":{n},\"bytes\":{b}}}");
            }
        }
        "verify" | "du" => {
            if let Some(mnt) = a.flags.get("mnt") {
                setxattr(Path::new(mnt), "user.aivs.flush", "1").context("flush daemon")?;
            }
            verify(&h, argv[0] == "verify")?;
        }
        "reflink-probe" => {
            let [dir] = &a.pos[..] else { bail!("usage: aivs reflink-probe <dir>") };
            match reflink::probe(Path::new(dir)) {
                Ok(()) => println!("reflink: supported"),
                Err(e) => println!("reflink: NOT supported ({e}) -> use the FUSE backend"),
            }
        }
        "reflink-clone" => {
            let [src, dst] = &a.pos[..] else { bail!("usage: aivs reflink-clone <src> <dst>") };
            let t = Instant::now();
            let n = reflink::clone_tree(Path::new(src), Path::new(dst), &[".jj", ".git"])?;
            println!("cloned {n} files in {:.2?}", t.elapsed());
        }
        _ => println!("{USAGE}"),
    }
    Ok(())
}

/// RUSTC_WRAPPER: `aivs rustc-wrapper <rustc> <args...>`. cargo runs rustc with cwd = workspace
/// root, so remapping cwd to a constant makes debuginfo/panic paths, and therefore whole
/// artifacts, identical across workspaces; the CAS then stores them once.
/// Note: this does NOT make rustc's incremental cache relocatable (the remap value is part of the
/// tracked session options and the source path still differs).
fn rustc_wrapper(args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let (rustc, rest) = args.split_first().context("usage: aivs rustc-wrapper <rustc> ...")?;
    let root = std::env::var("AIVS_WS_ROOT")
        .map(PathBuf::from)
        .or_else(|_| std::env::current_dir())?;
    let mut cmd = std::process::Command::new(rustc);
    // Skip for rustc -vV / probing calls without a crate (harmless either way).
    cmd.arg(format!("--remap-path-prefix={}=/aivs/ws", root.display()));
    cmd.args(rest);
    Err(cmd.exec().into())
}

fn load_offline(h: &Path) -> Result<(HashMap<String, Arc<base::Base>>, Vec<ws::WsState>)> {
    let mut bases: HashMap<String, Arc<base::Base>> = HashMap::new();
    for e in std::fs::read_dir(h.join("bases"))? {
        let p = e?.path();
        if p.extension().and_then(|x| x.to_str()) == Some("json") {
            let b = base::Base::load(&p)?;
            bases.insert(b.disk.name.clone(), Arc::new(b));
        }
    }
    let mut wss = vec![];
    if let Ok(rd) = std::fs::read_dir(h.join("ws")) {
        for e in rd {
            let p = e?.path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") {
                wss.push(ws::WsState::load(&p, &mut |n| {
                    bases.get(n).cloned().ok_or_else(|| std::io::Error::other(format!("missing base {n}")))
                })?);
            }
        }
    }
    wss.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((bases, wss))
}

fn human(b: u64) -> String {
    let f = b as f64;
    if f >= 1e9 { format!("{:.2} GB", f / 1e9) } else if f >= 1e6 { format!("{:.1} MB", f / 1e6) } else { format!("{:.1} KB", f / 1e3) }
}

/// Prove the store invariant and report logical vs physical usage.
fn verify(h: &Path, full: bool) -> Result<()> {
    let store = store::Store::open(&h.join("store"))?;
    let (bases, wss) = load_offline(h)?;
    let blobs = store.list_blobs()?;
    let t = Instant::now();
    let mut seen: HashSet<store::Hash> = HashSet::new();
    let mut by_hash: HashMap<store::Hash, u64> = HashMap::new();
    let (mut mismatches, mut dups, mut phys_alloc, mut phys_len) = (0u64, 0u64, 0u64, 0u64);
    if full {
        // Re-hash every blob in parallel: name must equal content hash, and no content twice.
        use std::sync::Mutex;
        let results = Mutex::new(Vec::new());
        let chunks: Vec<_> = blobs.chunks(blobs.len().div_ceil(32).max(1)).collect();
        std::thread::scope(|s| {
            for c in chunks {
                let results = &results;
                s.spawn(move || {
                    let mut out = vec![];
                    for (name_h, p, _, _) in c {
                        let real = store::Store::hash_file(p).map(|x| x.0).unwrap_or([0; 32]);
                        out.push((*name_h, real));
                    }
                    results.lock().unwrap().extend(out);
                });
            }
        });
        for (name_h, real) in results.into_inner().unwrap() {
            if name_h != real {
                mismatches += 1;
            }
            if !seen.insert(real) {
                dups += 1;
            }
        }
    }
    for (hsh, _, len, alloc) in &blobs {
        phys_alloc += alloc;
        phys_len += len;
        by_hash.insert(*hsh, *len);
    }
    // References.
    let mut base_refs: HashSet<store::Hash> = HashSet::new();
    for b in bases.values() {
        base_refs.extend(b.all_hashes().copied());
    }
    let mut refcount: HashMap<store::Hash, u32> = HashMap::new();
    for w in &wss {
        let mine: HashSet<store::Hash> = w.own_blobs().copied().collect();
        for x in mine {
            *refcount.entry(x).or_default() += 1;
        }
    }
    let all_refs: HashSet<store::Hash> = base_refs.iter().chain(refcount.keys()).copied().collect();
    let dangling = all_refs.iter().filter(|x| !by_hash.contains_key(*x)).count();
    let garbage: u64 = by_hash.iter().filter(|(k, _)| !all_refs.contains(*k)).map(|(_, v)| *v).sum();
    let mut tmp_n = 0u64;
    let mut tmp_b = 0u64;
    for e in std::fs::read_dir(store.tmp_dir())? {
        let md = e?.metadata()?;
        tmp_n += 1;
        tmp_b += md.len();
    }
    let mut meta_b = 0u64;
    for d in ["ws", "bases"] {
        for e in std::fs::read_dir(h.join(d))? {
            meta_b += e?.metadata()?.len();
        }
    }
    let base_logical: u64 = bases.values().map(|b| b.subtree_size[0]).sum();
    let ws_logical: u64 = wss.iter().map(|w| w.logical_size()).sum();
    // Per-workspace exclusive bytes: blobs referenced by this workspace only (not base, no other ws).
    let mut excl_total = 0u64;
    let mut rows = vec![];
    for w in &wss {
        let mine: HashSet<store::Hash> = w.own_blobs().copied().collect();
        let excl: u64 = mine
            .iter()
            .filter(|x| !base_refs.contains(*x) && refcount.get(*x) == Some(&1))
            .map(|x| by_hash.get(x).copied().unwrap_or(0))
            .sum();
        let overridden_bytes: u64 = w.reachable_own_blobs().iter().map(|x| x.1).sum();
        excl_total += excl;
        rows.push((w.name.clone(), w.nodes.len(), overridden_bytes, excl));
    }
    println!("== aivs store report ({}) ==", h.display());
    println!("blobs:                 {} ({} content bytes, {} allocated on disk)", blobs.len(), human(phys_len), human(phys_alloc));
    if full {
        println!("re-hashed all blobs in {:.2?}: name!=content mismatches = {mismatches}, duplicate contents = {dups}", t.elapsed());
    }
    println!("dangling refs:         {dangling}");
    println!("unreferenced (garbage) {} bytes", human(garbage));
    println!("uncommitted upper files {tmp_n} ({})", human(tmp_b));
    println!("metadata (ws+bases):   {}", human(meta_b));
    println!("bases:                 {} (logical {})", bases.len(), human(base_logical));
    println!("workspaces:            {} (logical sum {})", wss.len(), human(ws_logical));
    let logical = base_logical + ws_logical;
    let physical = phys_alloc + tmp_b + meta_b;
    println!("TOTAL logical {} vs physical {}  => {:.1}x", human(logical), human(physical), logical as f64 / physical.max(1) as f64);
    println!("workspace-exclusive bytes (sum): {}", human(excl_total));
    if !full || wss.len() <= 40 {
        println!("{:<24} {:>10} {:>14} {:>14}", "workspace", "overrides", "overridden", "exclusive");
        for (n, c, o, e) in rows.iter().take(40) {
            println!("{:<24} {:>10} {:>14} {:>14}", n, c, human(*o), human(*e));
        }
    }
    if full {
        if mismatches == 0 && dups == 0 && dangling == 0 {
            println!("INVARIANT OK: every blob is unique content, every reference resolves");
        } else {
            bail!("INVARIANT VIOLATED");
        }
    }
    Ok(())
}
