//! aivs: a jj distribution. Every jj command is upstream jj (`jj-cli`); workspaces can be aivs
//! copy-on-write workspaces (see docs/jj-dist.md). Install it as `jj` (a symlink to the aivs
//! binary keeps the AppArmor profile, which attaches to the binary's real path).

// Without FUSE (macOS default build) parts of the daemon-side modules are unused.
#![cfg_attr(not(aivs_fuse), allow(dead_code))]

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod agent;
mod base;
mod cargowrap;
mod ctl;
#[cfg(target_os = "macos")]
mod dedup;
#[cfg(target_os = "macos")]
mod dedupwatch;
#[cfg(aivs_fuse)]
mod fs;
#[cfg(target_os = "macos")]
mod launchd;
#[cfg(target_os = "macos")]
mod maint;
mod fsopts;
mod gitwt;
mod jjext;
mod jsonout;
mod land;
mod nsrun;
mod oplog;
mod overlap;
mod ops;
#[cfg(target_os = "macos")]
mod quarantine;
mod reflink;
mod store;
mod sys;
mod trash;
mod tree;
mod wc;
mod ws;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn fail(e: anyhow::Error) -> ExitCode {
    eprintln!("Error: {e:#}");
    ExitCode::from(1)
}

/// `--flag value` / `--switch` parser for the internal entry points.
fn flags(args: &[String], switches: &[&str]) -> (Vec<String>, HashMap<String, String>, Vec<String>) {
    let (mut pos, mut fl, mut rest) = (vec![], HashMap::new(), vec![]);
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            rest = args[i + 1..].to_vec();
            break;
        }
        if let Some(k) = a.strip_prefix("--") {
            if let Some((k, v)) = k.split_once('=') {
                fl.insert(k.to_string(), v.to_string());
            } else if !switches.contains(&k) && i + 1 < args.len() {
                fl.insert(k.to_string(), args[i + 1].clone());
                i += 1;
            } else {
                fl.insert(k.to_string(), String::new());
            }
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }
    (pos, fl, rest)
}

pub const MOUNT_SWITCHES: &[&str] = &["passthrough", "no-writeback", "foreground"];

fn main() -> ExitCode {
    // Non-UTF-8 argv can't be one of ours: let the jj CLI report it exactly like upstream.
    let Ok(args) = std::env::args_os().map(|a| a.into_string()).collect::<Result<Vec<String>, _>>() else {
        return jjext::run();
    };
    // cargo's RUSTC_WRAPPER must be a bare executable: a symlink named aivs-rustc-wrapper works.
    if Path::new(&args[0]).file_name().and_then(|n| n.to_str()) == Some("aivs-rustc-wrapper") {
        return ops::rustc_wrapper(&args[1..]).map_or_else(fail, |_| ExitCode::SUCCESS);
    }
    match args.get(1).map(|s| s.as_str()) {
        // Internal: stands in for editors in agent mode (see agent.rs).
        Some("__aivs-agent-stub") => return agent::stub(),
        // Internal: cargo's rustc-wrapper in reflink workspaces (see cargowrap.rs).
        Some("__aivs-rustc") => return cargowrap::run(&args[2..]),
        // Internal: enter a workspace (exec'd by `jj workspace run`, single-threaded).
        Some("__aivs-enter") => return ops::enter_from_argv(&args[2..]).map_or_else(fail, |_| ExitCode::SUCCESS),
        // Internal: the maintenance daemon of a reflink repository (dedup, warm; see maint.rs),
        // started by any jj command there.
        #[cfg(target_os = "macos")]
        Some("__aivs-maint") => {
            let (_, fl, _) = flags(&args[2..], &[]);
            launchd::scrub_own_env();
            return maint::daemon_main(&fl).map_or_else(fail, |_| ExitCode::SUCCESS);
        }
        // Internal: empties `<home>/trash` (trash.rs), started by workspace removals.
        Some("__aivs-trash") => {
            let (_, fl, _) = flags(&args[2..], &[]);
            let Some(home) = fl.get("home") else { return fail(anyhow::anyhow!("usage: __aivs-trash --home <home>")) };
            return trash::main(Path::new(home)).map_or_else(|e| fail(e.into()), |_| ExitCode::SUCCESS);
        }
        // Internal: the background daemon started by `jj workspace add` / `jj aivs mount`.
        Some("__aivs-daemon") => {
            let (pos, fl, _) = flags(&args[2..], MOUNT_SWITCHES);
            let [home, mnt] = &pos[..] else { return fail(anyhow::anyhow!("usage: __aivs-daemon <home> <mnt> [opts]")) };
            return ops::mount(Path::new(home), Path::new(mnt), ops::mount_opts(&fl)).map_or_else(fail, |_| ExitCode::SUCCESS);
        }
        // Fast path for `aivs run|shell <ws> --mnt M ...` (no repo config needed): enter
        // directly, before the jj CLI starts any threads.
        Some("aivs") if matches!(args.get(2).map(|s| s.as_str()), Some("run" | "shell")) => {
            let (pos, fl, rest) = flags(&args[3..], &["no-cd"]);
            let mnt = fl.get("mnt").map(PathBuf::from).or_else(|| std::env::var_os("AIVS_MNT").map(PathBuf::from));
            if let (Some(mnt), [wsn]) = (mnt, &pos[..]) {
                let mode = fl.get("mode").cloned().or_else(|| std::env::var("AIVS_RUN_MODE").ok()).unwrap_or_else(|| "auto".into());
                let cmd = if args[2] == "shell" { vec![] } else { rest };
                return ops::enter_exec(ops::Enter {
                    mnt,
                    ws: wsn.clone(),
                    mode,
                    stable_name: fl.get("stable-name").cloned().unwrap_or_else(|| "ws".into()),
                    cd: fl.get("cd").cloned(),
                    no_cd: fl.contains_key("no-cd"),
                    cmd,
                })
                .map_or_else(fail, |_| ExitCode::SUCCESS);
            }
        }
        _ => {}
    }
    jjext::run()
}
