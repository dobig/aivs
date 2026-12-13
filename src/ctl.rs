//! Control socket of the daemon (`<home>/ctl.sock`): lets the jj working copy ask which paths of
//! a workspace changed since its last snapshot, so `jj st` does not have to walk the whole tree.
//!
//! Protocol (one request per connection, a line each way):
//!   `ping`                              -> `ok <instance> <pid>`
//!   `dirty <instance> <since> <ws>`     -> `ok <instance> <seq> full`
//!                                       |  `ok <instance> <seq> paths <n>` + n NUL-terminated paths
//!   errors                              -> `err <message>`

use crate::fs::Shared;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Socket path for a home directory (short fallback in /tmp when the path is too long for sun_path).
pub fn sock_path(home: &Path) -> PathBuf {
    let p = home.join("ctl.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let h = blake3::hash(home.as_os_str().as_encoded_bytes()).to_hex();
    PathBuf::from(format!("/tmp/aivs-{}-{}.sock", unsafe { libc::getuid() }, &h[..16]))
}

pub fn serve(sh: &Arc<Shared>) -> io::Result<()> {
    let path = sock_path(&sh.home);
    let _ = std::fs::remove_file(&path);
    let l = UnixListener::bind(&path)?;
    let w = Arc::downgrade(sh);
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { continue };
            let Some(sh) = w.upgrade() else { break };
            std::thread::spawn(move || {
                let _ = handle(&sh, c);
            });
        }
    });
    Ok(())
}

pub fn cleanup(home: &Path) {
    let _ = std::fs::remove_file(sock_path(home));
}

fn handle(sh: &Shared, c: UnixStream) -> io::Result<()> {
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(&c).read_line(&mut line)?;
    let mut w = io::BufWriter::new(&c);
    let f: Vec<&str> = line.trim_end().splitn(4, ' ').collect();
    match f.as_slice() {
        ["ping"] => writeln!(w, "ok {} {}", sh.instance, std::process::id())?,
        ["dirty", inst, since, ws] => {
            let (inst, since) = (inst.parse().unwrap_or(0), since.parse().unwrap_or(0));
            match sh.dirty_query(ws, inst, since) {
                Ok((seq, None)) => writeln!(w, "ok {} {seq} full", sh.instance)?,
                Ok((seq, Some(paths))) => {
                    writeln!(w, "ok {} {seq} paths {}", sh.instance, paths.len())?;
                    for p in paths {
                        w.write_all(p.as_bytes())?;
                        w.write_all(b"\0")?;
                    }
                }
                Err(e) => writeln!(w, "err {e}")?,
            }
        }
        _ => writeln!(w, "err bad request")?,
    }
    w.flush()
}

fn request(home: &Path, req: &str) -> io::Result<Vec<u8>> {
    let mut c = UnixStream::connect(sock_path(home))?;
    c.set_read_timeout(Some(Duration::from_secs(10)))?;
    c.write_all(req.as_bytes())?;
    c.write_all(b"\n")?;
    let mut out = vec![];
    c.read_to_end(&mut out)?;
    Ok(out)
}

/// `Some((instance, daemon pid))` if a daemon answers on this home's socket.
pub fn ping(home: &Path) -> Option<(u64, u32)> {
    let out = request(home, "ping").ok()?;
    let s = String::from_utf8_lossy(&out);
    let f: Vec<&str> = s.split_whitespace().collect();
    match f.as_slice() {
        ["ok", i, p] => Some((i.parse().ok()?, p.parse().ok()?)),
        _ => None,
    }
}

pub struct Dirty {
    pub instance: u64,
    pub seq: u64,
    /// None: the daemon cannot tell (first query, daemon restarted, too many changes): scan all.
    pub paths: Option<Vec<String>>,
}

/// Paths of workspace `ws` changed after `token` (instance, seq) of a previous answer.
pub fn dirty(home: &Path, ws: &str, token: Option<(u64, u64)>) -> io::Result<Dirty> {
    let (i, s) = token.unwrap_or((0, 0));
    let out = request(home, &format!("dirty {i} {s} {ws}"))?;
    let nl = out.iter().position(|&b| b == b'\n').ok_or_else(|| io::Error::other("short answer"))?;
    let head = String::from_utf8_lossy(&out[..nl]).to_string();
    let f: Vec<&str> = head.split_whitespace().collect();
    let num = |x: &str| x.parse::<u64>().map_err(|_| io::Error::other(format!("bad answer {head:?}")));
    match f.as_slice() {
        ["ok", inst, seq, "full"] => Ok(Dirty { instance: num(inst)?, seq: num(seq)?, paths: None }),
        ["ok", inst, seq, "paths", n] => {
            let n = num(n)? as usize;
            let paths: Vec<String> = out[nl + 1..]
                .split(|&b| b == 0)
                .filter(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).to_string())
                .collect();
            if paths.len() != n {
                return Err(io::Error::other("truncated answer"));
            }
            Ok(Dirty { instance: num(inst)?, seq: num(seq)?, paths: Some(paths) })
        }
        _ => Err(io::Error::other(format!("daemon: {head}"))),
    }
}
