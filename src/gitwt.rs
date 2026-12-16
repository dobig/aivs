//! Git worktrees for aivs workspaces in git-colocated repos.
//!
//! Every aivs workspace of a colocated repo is a real git worktree, laid out exactly as
//! `git worktree add` lays it out:
//!
//! * `<mnt>/<ws>/.git` is a gitfile: `gitdir: <common dir>/worktrees/<adm>`;
//! * `<common dir>/worktrees/<adm>/` holds `HEAD`, `commondir` (`../..`), `gitdir` (the absolute
//!   path of `<mnt>/<ws>/.git`, git's back-pointer), `index` and `locked`.
//!
//! What differs from `git worktree add` is how the files get there: nothing is checked out (the
//! files come from the aivs base) and the **index is not built per workspace**. A git index for
//! the base commit's tree is generated once per base, with the stat data the aivs mount reports
//! for the base's files, and stored as a loose object in the aivs store (`bases/<base>.git-index`
//! names it; gc keeps it while the base exists). Each new worktree's `index` is a **hard link** to
//! that object: creating a worktree costs a few small files and 0 index bytes. Git and jj (gix)
//! both replace the index by writing `index.lock` and renaming it over `index`, so the first
//! rewrite in a workspace breaks the link (copy-on-write) and never touches the shared object,
//! which is also read-only (0444, like every store object).
//!
//! The stat data matches in every workspace created from the base: the mount reports the base's
//! mtime (= ctime), size, mode and owner for an unmodified base file, and its inode number is
//! `(slot + 1) << 40 | node`, whose low 32 bits (all git keeps: `sd_ino` is 32-bit) are the same
//! node index in every workspace. `st_dev` is not compared by git unless built with `USE_STDEV`.
//! So `git status` is clean and stats only, right after `jj workspace add`, at `<mnt>/<ws>` and
//! at the stable path `<mnt>/ws` alike (same files, same mount).
//!
//! Paths: the gitfile and `gitdir` are absolute. The same workspace is visible at `<mnt>/<ws>` and
//! (in `jj workspace run`) at `<mnt>/ws`; git derives the work tree from where it found `.git`, so
//! `git rev-parse --show-toplevel` is whichever path the process uses, and the gitfile's target
//! (`<repo>/.git/worktrees/<adm>`) is the same absolute path in both views (the namespace only
//! rebinds `<mnt>/ws`). The back-pointer names `<mnt>/<ws>/.git`, which also exists in both views;
//! git only reads it for `git worktree list/prune/repair`.
//!
//! The admin dir is **locked** (`locked` file, as `git worktree lock` writes): while the aivs
//! mount is down `<mnt>/<ws>/.git` doesn't exist, and an unlocked worktree would then be deleted
//! by `git worktree prune` (which `jj workspace forget` and `git gc` run). `jj workspace forget`
//! and `remove` delete the admin dir themselves.

use crate::store::{self, Hash};
use anyhow::{bail, Context, Result};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const LOCK_REASON: &str = "aivs workspace on a FUSE mount (removed by `jj workspace forget`)\n";

/// `bases/<base>.git-index`: hex of the store object holding the base's git index.
pub fn index_sidecar(home: &Path, base: &str) -> PathBuf {
    home.join("bases").join(format!("{base}.git-index"))
}

pub fn base_index_hash(home: &Path, base: &str) -> Option<Hash> {
    let s = std::fs::read_to_string(index_sidecar(home, base)).ok()?;
    store::unhex(s.split_whitespace().next()?)
}

/// Index objects of all bases (gc roots).
pub fn all_base_index_hashes(home: &Path) -> Vec<Hash> {
    crate::base::list_bases(home).unwrap_or_default().iter().filter_map(|b| base_index_hash(home, b)).collect()
}

fn loose_path(home: &Path, h: &Hash) -> PathBuf {
    let x = store::hex(h);
    home.join("store").join("objects").join(&x[..2]).join(&x[2..])
}

/// Stats of an index generation (for messages and tests).
#[derive(Default, Debug)]
pub struct IndexStats {
    pub entries: usize,
    /// Entries whose stat data came from the mount (the rest stay zero: git hashes them once).
    pub stat_ok: usize,
    pub bytes: usize,
    pub generated: bool,
    /// Newest entry mtime (seconds).
    pub max_mtime: u64,
}

/// The base's git index (a loose store object), generated on first use from `commit_hex`'s tree
/// with the stat data of the files as they appear in `wsdir` (a fresh workspace of that base).
pub fn ensure_base_index(
    home: &Path,
    base: &str,
    git_repo: &gix::Repository,
    commit_hex: &str,
    wsdir: &Path,
) -> Result<(PathBuf, IndexStats)> {
    if let Some(h) = base_index_hash(home, base) {
        let p = loose_path(home, &h);
        if p.is_file() {
            return Ok((p, IndexStats::default()));
        }
    }
    let (bytes, mut stats) = build_index(git_repo, commit_hex, wsdir)?;
    // Racy git: an entry modified in the same second as (or after) the index file is "racily
    // clean" and git re-hashes it and rewrites the index on every status. Write the index in a
    // later second than every entry (a wait of < 1 s, only for a base made from files modified
    // just now).
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    if stats.max_mtime >= now().as_secs() {
        // (+50 ms: file timestamps come from the coarse kernel clock, slightly behind now())
        let wait = (std::time::Duration::from_secs(stats.max_mtime + 1) + std::time::Duration::from_millis(50)).saturating_sub(now());
        std::thread::sleep(wait.min(std::time::Duration::from_secs(2)));
    }
    stats.bytes = bytes.len();
    stats.generated = true;
    let root = home.join("store");
    // Shared import lock: gc (exclusive, non-blocking) skips while the object is not yet named.
    let _lock = crate::fsopts::import_lock_at(&root, true)?;
    let h = store::hash_bytes(&bytes);
    let dst = loose_path(home, &h);
    if !dst.is_file() {
        std::fs::create_dir_all(dst.parent().unwrap())?;
        std::fs::create_dir_all(root.join("tmp"))?;
        let tmp = root.join("tmp").join(format!("git-index-{}-{}", std::process::id(), store::hex(&h)));
        std::fs::write(&tmp, &bytes)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444))?;
        match std::fs::hard_link(&tmp, &dst) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).context("store the git index"),
        }
        let _ = std::fs::remove_file(&tmp);
    }
    let side = index_sidecar(home, base);
    let tmp = side.with_extension("git-index.tmp");
    std::fs::write(&tmp, format!("{} {commit_hex}\n", store::hex(&h)))?;
    std::fs::rename(&tmp, &side)?;
    Ok((dst, stats))
}

/// A git index for `commit_hex`'s tree whose stat data is that of the files under `wsdir`.
pub fn build_index(git_repo: &gix::Repository, commit_hex: &str, wsdir: &Path) -> Result<(Vec<u8>, IndexStats)> {
    let oid = gix::ObjectId::from_hex(commit_hex.as_bytes()).context("bad commit id")?;
    let tree = git_repo.find_commit(oid).context("find commit")?.tree_id().context("commit tree")?.detach();
    let mut index = git_repo.index_from_tree(&tree).context("index from tree")?;
    let mut stats = IndexStats::default();
    let mut work: Vec<(&mut gix::index::Entry, PathBuf)> = index
        .entries_mut_with_paths()
        .map(|(e, p)| {
            let path = wsdir.join(OsStr::from_bytes(p.as_ref()));
            (e, path)
        })
        .collect();
    stats.entries = work.len();
    // lstat through the mount; parallel because the first lookup of each path is a FUSE round trip.
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
    let chunk = work.len().div_ceil(threads).max(1);
    let ok: usize = std::thread::scope(|s| {
        let hs: Vec<_> = work
            .chunks_mut(chunk)
            .map(|part| {
                s.spawn(move || {
                    let mut ok = 0;
                    for (e, path) in part.iter_mut() {
                        if fill_stat(e, path) {
                            ok += 1;
                        }
                    }
                    ok
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or(0)).sum()
    });
    stats.stat_ok = ok;
    stats.max_mtime = work.iter().map(|(e, _)| e.stat.mtime.secs as u64).max().unwrap_or(0);
    drop(work);
    let mut out = Vec::new();
    index.write_to(&mut out, gix::index::write::Options::default()).context("serialize index")?;
    Ok((out, stats))
}

fn fill_stat(e: &mut gix::index::Entry, path: &Path) -> bool {
    use gix::index::entry::{stat::Time, Mode, Stat};
    let Ok(md) = std::fs::symlink_metadata(path) else { return false };
    let type_ok = if e.mode == Mode::SYMLINK {
        md.file_type().is_symlink()
    } else if e.mode == Mode::FILE || e.mode == Mode::FILE_EXECUTABLE {
        md.file_type().is_file()
    } else {
        false
    };
    if !type_ok {
        return false;
    }
    // Truncation to 32 bits is what git does.
    e.stat = Stat {
        mtime: Time { secs: md.mtime() as u32, nsecs: md.mtime_nsec() as u32 },
        ctime: Time { secs: md.ctime() as u32, nsecs: md.ctime_nsec() as u32 },
        dev: md.dev() as u32,
        ino: md.ino() as u32,
        uid: md.uid(),
        gid: md.gid(),
        size: md.size() as u32,
    };
    true
}

/// Create the worktree admin dir and the gitfile for the workspace at `wsdir` (O(1)).
/// `index`: file to hard-link (copy if that fails) as the worktree's index.
pub fn create(common_dir: &Path, wsdir: &Path, name: &str, head_hex: &str, index: Option<&Path>) -> Result<PathBuf> {
    let root = common_dir.join("worktrees");
    std::fs::create_dir_all(&root)?;
    let dot_git = wsdir.join(".git");
    let back = format!("{}\n", dot_git.display());
    let mut adm = root.join(name);
    let mut i = 1;
    loop {
        match std::fs::create_dir(&adm) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Left over from an earlier workspace at this very path (which was just created, so
                // nothing uses it): reuse the name. Anything else gets a numbered name, like git.
                if std::fs::read_to_string(adm.join("gitdir")).ok().as_deref() == Some(back.as_str()) {
                    std::fs::remove_dir_all(&adm)?;
                    continue;
                }
                adm = root.join(format!("{name}{i}"));
                i += 1;
            }
            Err(e) => return Err(e).with_context(|| format!("mkdir {}", adm.display())),
        }
    }
    let res = (|| -> Result<()> {
        std::fs::write(adm.join("commondir"), "../..\n")?;
        std::fs::write(adm.join("gitdir"), &back)?;
        std::fs::write(adm.join("locked"), LOCK_REASON)?;
        if let Some(src) = index {
            if std::fs::hard_link(src, adm.join("index")).is_err() {
                std::fs::copy(src, adm.join("index")).context("copy the base's git index")?;
                std::fs::set_permissions(adm.join("index"), std::fs::Permissions::from_mode(0o644))?;
            }
        }
        // HEAD last: git treats the admin dir as valid only once HEAD exists.
        std::fs::write(adm.join("HEAD"), format!("{head_hex}\n"))?;
        std::fs::write(&dot_git, format!("gitdir: {}\n", adm.display())).context("write the .git file")?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&adm);
        return Err(e);
    }
    Ok(adm)
}

/// The admin dir a workspace's `.git` gitfile points to.
pub fn admin_of(wsdir: &Path) -> Option<PathBuf> {
    let s = std::fs::read_to_string(wsdir.join(".git")).ok()?;
    let p = PathBuf::from(s.strip_prefix("gitdir:")?.trim());
    let p = if p.is_absolute() { p } else { wsdir.join(p) };
    (p.parent()?.file_name()? == "worktrees").then_some(p)
}

/// Delete a worktree's admin dir (what `git worktree prune` does for it).
pub fn remove_admin(adm: &Path) -> Result<()> {
    if adm.parent().and_then(|p| p.file_name()) != Some(OsStr::new("worktrees")) || !adm.join("commondir").is_file() {
        bail!("{} is not a git worktree admin dir", adm.display());
    }
    std::fs::remove_dir_all(adm).with_context(|| format!("remove {}", adm.display()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn admin_of_parses_gitfile() {
        let d = std::env::temp_dir().join(format!("aivs-gitwt-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(".git"), "gitdir: /r/.git/worktrees/w1\n").unwrap();
        assert_eq!(super::admin_of(&d), Some("/r/.git/worktrees/w1".into()));
        std::fs::write(d.join(".git"), "gitdir: /r/.git\n").unwrap();
        assert_eq!(super::admin_of(&d), None);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
