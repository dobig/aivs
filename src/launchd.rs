//! macOS: run the maintenance daemon (maint.rs) as a launchd job (docs/jj-dist.md §12).
//!
//! A daemon spawned by the jj command belongs to that command's process tree and has its
//! environment, `setsid` or not. Agent harnesses that kill everything a session started (by a
//! record of the process tree, or by a marker in the environment) then kill the daemon that all
//! sessions share. Here launchd is its parent from the start, and it gets only the variables of
//! `env_for_daemon`.
//!
//! * **Domain**: always `user/<uid>`. It exists in desktop sessions and in ssh or background ones
//!   (where `gui/<uid>` may not), so a home never gets jobs in two domains. No root needed.
//! * **Label**: `io.github.dobig.aivs-maint.<hash of the canonical home>`.
//! * **Nothing persistent**: the job is loaded from `<home>/maint.plist`, which is deleted at once.
//!   No KeepAlive, nothing in `~/Library/LaunchAgents`.
//! * **Cleanup**: a daemon that exits removes its own job while it still holds `maint.lock`, so it
//!   can't remove its successor's. A killed one leaves a dead label: the next start for that home
//!   replaces it, and any starting daemon removes those whose home is gone (`sweep`).

use std::ffi::OsString;
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PREFIX: &str = "io.github.dobig.aivs-maint.";
pub const PLIST: &str = "maint.plist";
/// The longest one `launchctl` call may take (normally 5-10 ms).
const CALL_MAX: Duration = Duration::from_secs(3);

pub fn label(home: &Path) -> String {
    let h = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    format!("{PREFIX}{}", &blake3::hash(h.as_os_str().as_encoded_bytes()).to_hex()[..16])
}

fn domain() -> String {
    // SAFETY: plain syscall.
    format!("user/{}", unsafe { libc::getuid() })
}

pub fn target(label: &str) -> String {
    format!("{}/{label}", domain())
}

// ---------------------------------------------------------------- environment

/// Does the daemon get variable `k`? What it and the warm build's cargo, rustc, linker and C
/// compilers need to behave as in the user's shell, including every setting in the reuse key
/// (cargowrap.rs `key_env_var`) that cargo doesn't set itself. Everything else is left out.
fn allowed(k: &str) -> bool {
    const EXACT: &[&str] = &[
        "HOME", "USER", "LOGNAME", "SHELL", "PATH", "TMPDIR", "LANG",
        // cargo, rustc, rustup
        "CARGO", "CARGO_HOME", "CARGO_INCREMENTAL", "CARGO_ENCODED_RUSTFLAGS", "RUSTC", "RUSTFLAGS", "RUSTC_BOOTSTRAP",
        "RUSTC_WORKSPACE_WRAPPER", "RUST_TARGET_PATH", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "RUSTUP_DIST_SERVER", "RUSTUP_UPDATE_ROOT",
        // C toolchain and build scripts
        "SDKROOT", "DEVELOPER_DIR", "LIBRARY_PATH", "CPATH", "C_INCLUDE_PATH", "CPLUS_INCLUDE_PATH", "CC", "CXX", "AR", "RANLIB",
        "CFLAGS", "CXXFLAGS", "CPPFLAGS", "LDFLAGS", "ARFLAGS", "LIBCLANG_PATH", "LLVM_CONFIG_PATH", "PROTOC", "PROTOC_INCLUDE", "CMAKE",
        "NUM_JOBS", "MAKEFLAGS",
        // network (values with credentials are left out: `secret`)
        "http_proxy", "https_proxy", "all_proxy", "no_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "SSL_CERT_FILE", "SSL_CERT_DIR",
    ];
    const PREFIXES: &[&str] = &[
        "LC_", "CARGO_BUILD_", "CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_NET_", "CARGO_HTTP_", "CARGO_UNSTABLE_", "CARGO_RESOLVER_",
        "CC_", "CXX_", "AR_", "CFLAGS_", "CXXFLAGS_", "HOST_", "TARGET_", "PKG_CONFIG", "OPENSSL_", "BINDGEN_", "CMAKE_", "NIX_", "SCCACHE_", "CCACHE_",
        // aivs: the wrapper's settings, and the test hooks
        "AIVS_RUSTC_", "AIVS_DEDUP_",
    ];
    EXACT.contains(&k)
        || PREFIXES.iter().any(|p| k.starts_with(p))
        || k.ends_with("_DEPLOYMENT_TARGET")
        || (k.starts_with("CARGO_REGISTRIES_") && k.ends_with("_INDEX"))
}

/// Could this variable hold a secret? By its name, or a URL with credentials in the value.
fn secret(k: &str, v: &str) -> bool {
    let u = k.to_ascii_uppercase();
    ["TOKEN", "SECRET", "PASSW", "CREDENTIAL", "AUTH", "_KEY"].iter().any(|w| u.contains(w))
        || v.split("://").skip(1).any(|r| r.split(['/', ' ']).next().is_some_and(|host| host.contains('@')))
        || (u.ends_with("_PROXY") && v.contains('@'))
}

fn filter_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(String, String)> {
    let mut v: Vec<_> = vars
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, v)| allowed(k) && !secret(k, v) && !v.chars().any(char::is_control))
        .collect();
    v.sort();
    v
}

/// The environment of the daemon, however it is started.
pub fn env_for_daemon() -> Vec<(String, String)> {
    filter_env(std::env::vars_os())
}

/// In the daemon, before it has threads: drop what the launchd domain added (`launchctl setenv`),
/// so that the builds it runs don't get it. launchd's own `XPC_*` and `SSH_AUTH_SOCK` stay.
pub fn scrub_own_env() {
    let keep: std::collections::HashSet<String> = env_for_daemon().into_iter().map(|(k, _)| k).collect();
    for (k, _) in std::env::vars_os() {
        let known = k.to_str().is_some_and(|k| keep.contains(k) || k.starts_with("XPC_") || k == "SSH_AUTH_SOCK");
        if !known {
            // SAFETY: called first thing in `main`, single-threaded.
            unsafe { std::env::remove_var(&k) };
        }
    }
}

// ---------------------------------------------------------------- the job

/// `s` as a plist `<string>`; Err for what XML 1.0 can't carry.
fn xml_string(s: &str) -> io::Result<String> {
    if s.chars().any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}')) {
        return Err(io::Error::other(format!("control character in {s:?}")));
    }
    Ok(format!("<string>{}</string>", s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")))
}

fn plist(label: &str, argv: &[String], env: &[(String, String)], log: &str, nofile: u64, umask: u32) -> io::Result<String> {
    let mut p = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n",
    );
    p += &format!("<key>Label</key>{}\n<key>ProgramArguments</key><array>\n", xml_string(label)?);
    for a in argv {
        p += &format!("{}\n", xml_string(a)?);
    }
    p += "</array>\n<key>EnvironmentVariables</key><dict>\n";
    for (k, v) in env {
        p += &format!("{}{}\n", xml_string(k)?.replace("string>", "key>"), xml_string(v)?);
    }
    let log = xml_string(log)?;
    // Interactive = no limits of launchd's own: the daemon puts itself in the background band
    // (sys::background_self) once it is up, as when it is spawned. `Background` would also slow
    // down its start, which the jj command waits for.
    p += &format!(
        "</dict>\n<key>StandardOutPath</key>{log}\n<key>StandardErrorPath</key>{log}\n\
         <key>WorkingDirectory</key><string>/</string>\n<key>RunAtLoad</key><true/>\n\
         <key>LimitLoadToSessionType</key><string>Background</string>\n\
         <key>ProcessType</key><string>Interactive</string>\n<key>ExitTimeOut</key><integer>20</integer>\n\
         <key>Umask</key><integer>{umask}</integer>\n\
         <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>{nofile}</integer></dict>\n</dict></plist>\n"
    );
    Ok(p)
}

/// Run launchctl: (exit code, stdout, first line of stderr).
fn launchctl(args: &[&str]) -> io::Result<(i32, String, String)> {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;
    // AIVS_LAUNCHCTL: test hook (a launchctl that is missing, refuses or hangs).
    let exe = std::env::var_os("AIVS_LAUNCHCTL").unwrap_or_else(|| "/bin/launchctl".into());
    let mut child = Command::new(&exe)
        .args(args)
        .current_dir("/")
        .process_group(0) // not killed with the job it removes
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", Path::new(&exe).display())))?;
    let (mut o, mut e) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let out = std::thread::spawn(move || {
        let mut b = vec![];
        let _ = o.read_to_end(&mut b);
        String::from_utf8_lossy(&b).into_owned()
    });
    let err = std::thread::spawn(move || {
        let mut b = vec![];
        let _ = e.read_to_end(&mut b);
        String::from_utf8_lossy(&b).lines().next().unwrap_or_default().to_string()
    });
    let t = Instant::now();
    loop {
        if let Some(st) = child.try_wait()? {
            return Ok((st.code().unwrap_or(-1), out.join().unwrap_or_default(), err.join().unwrap_or_default()));
        }
        if t.elapsed() > CALL_MAX {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(format!("launchctl {} hung", args.first().unwrap_or(&""))));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Load and start the job for `home`: `argv`, with stdout and stderr appended to `log`. A dead or
/// exiting job with this label is replaced: the caller holds `maint-start.lock` and has seen
/// `maint.lock` free, so it is not a working daemon. Returns once launchd accepted the job.
pub fn start(home: &Path, label: &str, argv: &[String], log: &Path) -> io::Result<()> {
    let log = log.to_str().ok_or_else(|| io::Error::other("the log's path is not UTF-8"))?;
    // launchd's own limits are lower than most shells': keep the caller's.
    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain syscalls; the umask is put back at once (meanwhile files get fewer permissions).
    let umask = unsafe {
        libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl);
        let m = libc::umask(0o077);
        libc::umask(m);
        m
    };
    let text = plist(label, argv, &env_for_daemon(), log, rl.rlim_cur.clamp(256, 1 << 20), umask as u32)?;
    let file = home.join(PLIST);
    let _ = std::fs::remove_file(&file); // of a start that was killed
    let r = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file)?;
        io::Write::write_all(&mut f, text.as_bytes())?;
        drop(f);
        load(label, &file)
    })();
    let _ = std::fs::remove_file(&file);
    r
}

fn load(label: &str, file: &Path) -> io::Result<()> {
    let file = file.to_str().ok_or_else(|| io::Error::other("the home's path is not UTF-8"))?;
    let (dom, tgt) = (domain(), target(label));
    let t = Instant::now();
    let mut absent = 0;
    loop {
        let (code, _, err) = launchctl(&["bootstrap", &dom, file])?;
        if code == 0 {
            return Ok(());
        }
        // Loaded already (dead, or its process is just exiting), or refused. launchctl's code (5)
        // doesn't tell: remove the label and try again; if there was none, it is a refusal.
        if launchctl(&["bootout", &tgt])?.0 != 0 {
            absent += 1;
        }
        if absent >= 2 || t.elapsed() > CALL_MAX {
            return Err(io::Error::other(if err.is_empty() { format!("launchctl bootstrap failed ({code})") } else { err }));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Has the job's process ended (or never started)?
pub fn dead(label: &str) -> bool {
    match launchctl(&["print", &target(label)]) {
        Ok((0, out, _)) => !out.contains("\n\tpid = ") && !out.contains("(never exited)"),
        Ok(_) => true,
        Err(_) => false,
    }
}

/// Remove the job (its process, if any, gets SIGTERM). Returns when launchd accepted that.
pub fn remove(label: &str) {
    let _ = launchctl(&["bootout", &target(label)]);
}

/// Remove dead jobs of homes that no longer exist (their daemon was killed, then the home deleted).
pub fn sweep() {
    let Ok((0, out, _)) = launchctl(&["print", &domain()]) else { return };
    for l in dead_labels(&out) {
        let Ok((0, job, _)) = launchctl(&["print", &target(&l)]) else { continue };
        if job_home(&job).is_some_and(|h| matches!(h.try_exists(), Ok(false))) && !job.contains("\n\tpid = ") {
            remove(&l);
        }
    }
}

/// Our labels without a process in `launchctl print <domain>` (lines `pid status label`).
fn dead_labels(print: &str) -> Vec<String> {
    let mut v: Vec<String> = print
        .lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w.len() == 3 && matches!(w[0], "0" | "-") && w[2].starts_with(PREFIX)).then(|| w[2].to_string())
        })
        .collect();
    v.dedup();
    v
}

/// The home a job was loaded for: where its plist was.
fn job_home(print: &str) -> Option<PathBuf> {
    let p = Path::new(print.lines().find_map(|l| l.strip_prefix("\tpath = "))?);
    (p.is_absolute() && p.file_name()? == PLIST).then(|| p.parent().map(Path::to_path_buf))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_is_an_allowlist_without_secrets() {
        let vars = [
            ("HOME", "/h"), ("PATH", "/bin"), ("CARGO_HOME", "/c"), ("MACOSX_DEPLOYMENT_TARGET", "14.0"), ("RUSTFLAGS", "-C debuginfo=0"),
            ("AIVS_DEDUP_TEST_HOOK", "blind"), ("https_proxy", "http://proxy:3128"), ("CARGO_REGISTRIES_X_INDEX", "sparse+https://x/i/"),
            // left out
            ("T3CODE_CLAUDE_CLI", "1"), ("ANTHROPIC_AUTH_TOKEN", "s"), ("CLAUDE_CODE_SESSION_ID", "s"), ("SSH_AUTH_SOCK", "/s"),
            ("CARGO_REGISTRY_TOKEN", "s"), ("CARGO_REGISTRIES_X_TOKEN", "s"), ("HTTPS_PROXY", "http://u:p@proxy:3128"), ("ALL_PROXY", "u:p@proxy"),
            ("SCCACHE_REDIS", "redis://u:p@h/0"), ("CFLAGS", "a\nb"), ("RUSTC_WRAPPER", "sccache"),
        ];
        let got: Vec<String> = filter_env(vars.iter().map(|(k, v)| (OsString::from(k), OsString::from(v)))).into_iter().map(|(k, _)| k).collect();
        let mut want: Vec<String> = vars[..8].iter().map(|(k, _)| k.to_string()).collect();
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn plist_is_valid_and_keeps_odd_paths() {
        let d = crate::sys::test_dir("launchd-test");
        std::fs::create_dir_all(&d).unwrap();
        let odd = "/tmp/a b/é & <x> \"q\"'s 日本";
        let text = plist("l", &["/bin/x".into(), odd.into()], &[("PATH".into(), odd.into())], odd, 256, 0o22).unwrap();
        let f = d.join("p.plist");
        std::fs::write(&f, text).unwrap();
        for key in ["ProgramArguments.1", "EnvironmentVariables.PATH", "StandardOutPath"] {
            let o = Command::new("/usr/bin/plutil").args(["-extract", key, "raw", "-o", "-"]).arg(&f).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&o.stdout).trim_end(), odd, "{key}");
        }
        assert!(plist("l", &["a\nb".into()], &[], "/l", 256, 0).is_err());
    }

    #[test]
    fn parses_launchctl_print() {
        let l = format!("{PREFIX}0123");
        let out = format!("\tservices = {{\n\t\t   12      - \t{PREFIX}live\n\t\t    0     -9 \t{l}\n\t\t    0      - \tcom.apple.x\n\t}}\n");
        assert_eq!(dead_labels(&out), [l]);
        let job = |p: &str| format!("user/502/x = {{\n\tactive count = 0\n\tpath = {p}\n\ttype = LaunchAgent\n");
        assert_eq!(job_home(&job("/tmp/a b/é.aivs/maint.plist")), Some(PathBuf::from("/tmp/a b/é.aivs")));
        assert_eq!(job_home(&job("(submitted by x)")), None);
    }
}
