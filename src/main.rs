mod base;
mod fs;
mod nsrun;
mod reflink;
mod store;
mod tree;
mod ws;

use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use store::{Hash, Place, Store};

const USAGE: &str = "aivs — incremental agent workspaces (phase 1-ns)

USAGE:
  aivs import <base-name> <dir> [--jj] [--move]
                                             snapshot <dir> into the CAS as a base; --move leaves no
                                             native copy (files are moved into the store, .jj/.git kept)
  aivs mount <mnt> [--threads N] [--hash-threads N] [--ttl SECS] [--gc-interval SECS (0=off)]
                   [--stable-name NAME (default ws, empty=off)]
                   [--stable-dir-ttl SECS (default 0 = strict)] [--passthrough] [--no-writeback]
  aivs new <ws> --mnt <mnt> --base <base> [--jj-repo <dir>]
  aivs rm <ws> --mnt <mnt> [--jj-repo <dir>]
  aivs run <ws> [--mnt <mnt>] [--cd <subdir>] [--mode auto|ns|pid] -- <cmd> [args..]
                                             run a command whose stable path <mnt>/ws is <ws>, cd'd there.
                                             ns: private user+mount namespace with <mnt>/<ws> bind-mounted
                                                 on <mnt>/ws (fast, kernel caches work normally)
                                             pid: the daemon resolves <mnt>/ws per caller (AIVS_WORKSPACE /
                                                 registered session); slower path walks
                                             auto (default, or $AIVS_RUN_MODE): ns if possible, else pid
  aivs shell <ws> [--mnt <mnt>] [--mode ..]  same, with $SHELL
  aivs snapshot <ws> <new-base> --mnt <mnt>  freeze a workspace into a base (zero copy)
  aivs gc [--mnt <mnt>] [--full]             mark & sweep now (the daemon also does it automatically)
  aivs verify [--mnt <mnt>]                  prove the dedup invariant, report logical vs physical
  aivs du [--mnt <mnt>] [--paths <ws>]       per-workspace exclusive bytes (--paths: TSV of them)
  aivs rustc-wrapper <rustc> <args..>        (phase 0) path-remap rustc wrapper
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
    rest: Vec<String>,
}

fn parse(args: &[String]) -> Args {
    let mut pos = vec![];
    let mut flags = HashMap::new();
    let mut rest = vec![];
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            rest = args[i + 1..].to_vec();
            break;
        }
        if let Some(k) = a.strip_prefix("--") {
            let takes_val = !matches!(k, "jj" | "passthrough" | "writeback" | "no-writeback" | "move" | "full" | "no-cd");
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
    Args { pos, flags, rest }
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

fn mnt_flag(a: &Args) -> Option<PathBuf> {
    a.flags.get("mnt").map(PathBuf::from).or_else(|| std::env::var_os("AIVS_MNT").map(PathBuf::from))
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
            let store = Store::open(&h.join("store"))?;
            let _lock = fs::import_lock(&store, true)?;
            let jj_rev = if a.flags.contains_key("jj") {
                let id = run(std::process::Command::new("jj")
                    .current_dir(&dir)
                    .args(["log", "--no-graph", "--ignore-working-copy", "-r", "@", "-T", "commit_id"]))?;
                Some(id.trim().to_string())
            } else {
                None
            };
            if a.flags.contains_key("jj") {
                std::fs::create_dir_all(h.join("bases"))?;
                std::fs::copy(dir.join(".jj/working_copy/tree_state"), base::tree_state_path(&h, name))
                    .context("copy jj tree_state")?;
            }
            let t = Instant::now();
            let consume = a.flags.contains_key("move");
            let (root, s) = base::import(&store, &dir, &[".jj", ".git"], consume)?;
            base::write_header(
                &h,
                &base::BaseHeader {
                    name: name.clone(),
                    root: store::hex(&root),
                    source_dir: dir.to_string_lossy().to_string(),
                    jj_rev,
                    created: ws::now_ts().0,
                },
            )?;
            println!(
                "imported base '{name}': {} files, {} dirs, {} bytes logical; {} new objects ({} bytes), {} new trees{} in {:.2?}",
                s.files, s.dirs, s.bytes, s.new_objects, s.new_bytes, s.trees,
                if consume { ", native copy removed" } else { "" }, t.elapsed()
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
                gc_interval: Duration::from_secs(num("gc-interval", 30)),
                stable_name: a.flags.get("stable-name").cloned().unwrap_or_else(|| "ws".into()),
                stable_dir_ttl: Duration::from_secs_f64(a.flags.get("stable-dir-ttl").and_then(|v| v.parse().ok()).unwrap_or(0.0)),
            };
            eprintln!("aivs: mounting {mnt} with {opts:?}");
            fs::mount(&h, Path::new(mnt), opts)?;
        }
        "new" => {
            let [wsn] = &a.pos[..] else { bail!("usage: aivs new <ws> --mnt M --base B") };
            let mnt = std::fs::canonicalize(a.flags.get("mnt").context("--mnt")?)?;
            let basename = a.flags.get("base").context("--base")?;
            let wsdir = mnt.join(wsn);
            let t0 = Instant::now();
            std::fs::create_dir(&wsdir).with_context(|| format!("mkdir {wsdir:?}"))?;
            let t_mkdir = t0.elapsed();
            let mut t_jj = Duration::ZERO;
            if let Some(repo) = a.flags.get("jj-repo") {
                let bh = base::read_header(&h, basename)?;
                let rev = bh.jj_rev.clone().context("base was imported without --jj")?;
                let t = Instant::now();
                // Only .jj/ metadata is written: no files are materialized. (If the checkout was
                // imported with --move, jj snapshots its now-empty default workspace once; other
                // workspaces are unaffected because they start from the explicit revision.)
                run(std::process::Command::new("jj").current_dir(repo).args([
                    "workspace", "add", "--name", wsn, "--sparse-patterns", "empty", "-r", &rev,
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
                let mut tmpl = base::tree_state_path(&h, basename);
                if !tmpl.exists() {
                    tmpl = Path::new(repo).join(".jj/working_copy/tree_state");
                }
                std::fs::copy(&tmpl, wsdir.join(".jj/working_copy/tree_state"))?;
            }
            let t_adopt = t.elapsed();
            println!(
                "created {wsn} in {:.1?} (mkdir {:.1?}, jj workspace add {:.1?}, bind {:.1?}, adopt tree_state {:.1?})",
                t0.elapsed(), t_mkdir, t_jj, t_bind, t_adopt
            );
        }
        "rm" => {
            let [wsn] = &a.pos[..] else { bail!("usage: aivs rm <ws> --mnt M") };
            let mnt = PathBuf::from(a.flags.get("mnt").context("--mnt")?);
            if let Some(repo) = a.flags.get("jj-repo") {
                run(std::process::Command::new("jj").current_dir(repo).args(["--ignore-working-copy", "workspace", "forget", wsn]))?;
            }
            std::fs::remove_dir(mnt.join(wsn))?;
            println!("removed {wsn}");
        }
        "run" | "shell" => {
            use std::os::unix::process::CommandExt;
            let [wsn] = &a.pos[..] else { bail!("usage: aivs run <ws> [--mnt M] [--mode auto|ns|pid] -- <cmd>") };
            let mut cmdv = a.rest.clone();
            if argv[0] == "shell" || cmdv.is_empty() {
                cmdv = vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())];
            }
            let mut cmd = std::process::Command::new(&cmdv[0]);
            cmd.args(&cmdv[1..]).env("AIVS_WORKSPACE", wsn);
            if let Some(mnt) = mnt_flag(&a) {
                let mnt = std::fs::canonicalize(mnt)?;
                cmd.env("AIVS_MNT", &mnt);
                let want = a.flags.get("mode").cloned().or_else(|| std::env::var("AIVS_RUN_MODE").ok()).unwrap_or_else(|| "auto".into());
                let stable = mnt.join(a.flags.get("stable-name").map(|s| s.as_str()).unwrap_or("ws"));
                let src = mnt.join(wsn);
                if wsn.is_empty() || wsn.contains('/') || Some(wsn.as_str()) == stable.file_name().and_then(|n| n.to_str()) {
                    bail!("invalid workspace name {wsn:?}");
                }
                if !src.is_dir() {
                    bail!("no workspace {wsn} under {}", mnt.display());
                }
                let quiet = std::env::var_os("AIVS_QUIET").is_some();
                let mode = match want.as_str() {
                    "pid" => "pid",
                    "ns" | "auto" => match nsrun::enter(&src, &stable) {
                        Ok(()) => "ns",
                        Err(e) if want == "ns" => bail!("namespace mode failed: {e}. {}", nsrun::hint(&e)),
                        Err(e) => {
                            if !quiet {
                                eprintln!(
                                    "aivs: namespace mode unavailable ({e}); falling back to pid mode \
                                     (correct, but path lookups under {} are slower). {}",
                                    stable.display(),
                                    nsrun::hint(&e)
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
                    setxattr(&mnt, "user.aivs.session", &format!("{} {wsn}", std::process::id()))
                        .with_context(|| format!("register session for workspace {wsn}"))?;
                }
                let mut dir = stable.clone();
                if let Some(sub) = a.flags.get("cd") {
                    dir = dir.join(sub);
                }
                if !a.flags.contains_key("no-cd") {
                    cmd.current_dir(&dir);
                    cmd.env("PWD", &dir);
                }
            }
            return Err(cmd.exec().into());
        }
        "snapshot" => {
            let [wsn, bname] = &a.pos[..] else { bail!("usage: aivs snapshot <ws> <base> --mnt M") };
            let mnt = mnt_flag(&a).context("--mnt")?;
            let t = Instant::now();
            setxattr(&mnt, "user.aivs.snapshot", &format!("{wsn} {bname}")).context("snapshot")?;
            println!("snapshot {wsn} -> base {bname} in {:.1?}", t.elapsed());
        }
        "gc" => {
            let ratio = if a.flags.contains_key("full") { 0.0 } else { 0.25 };
            if let Some(mnt) = a.flags.get("mnt") {
                setxattr(Path::new(mnt), "user.aivs.gc", &ratio.to_string())?;
                println!("{}", std::fs::read_to_string(h.join("last-gc.json")).unwrap_or_default());
            } else {
                let store = Store::open(&h.join("store"))?;
                let mut live = HashSet::new();
                for b in base::list_bases(&h)? {
                    let bh = base::read_header(&h, &b)?;
                    base::reachable(&store, &store::unhex(&bh.root).unwrap(), &mut live)?;
                }
                for w in ws::list_ws_headers(&h)? {
                    base::reachable(&store, &store::unhex(&w.root).unwrap(), &mut live)?;
                }
                let (n, b) = store.sweep(&live, ratio, &HashSet::new())?;
                println!("{{\"objects\":{n},\"bytes\":{b}}}");
            }
        }
        "verify" | "du" => {
            if let Some(mnt) = a.flags.get("mnt") {
                setxattr(Path::new(mnt), "user.aivs.flush", "1").context("flush daemon")?;
            }
            verify(&h, argv[0] == "verify", a.flags.get("paths").map(|s| s.as_str()))?;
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

/// RUSTC_WRAPPER (phase 0): `aivs rustc-wrapper <rustc> <args...>` remaps cwd to a constant.
/// Superseded by the stable path (`aivs run`), kept for comparison.
fn rustc_wrapper(args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let (rustc, rest) = args.split_first().context("usage: aivs rustc-wrapper <rustc> ...")?;
    let root = std::env::var("AIVS_WS_ROOT").map(PathBuf::from).or_else(|_| std::env::current_dir())?;
    let mut cmd = std::process::Command::new(rustc);
    cmd.arg(format!("--remap-path-prefix={}=/aivs/ws", root.display()));
    cmd.args(rest);
    Err(cmd.exec().into())
}

fn human(b: u64) -> String {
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
fn verify(h: &Path, full: bool, paths_for: Option<&str>) -> Result<()> {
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
