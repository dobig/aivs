//! Control socket of the daemon (`<home>/ctl.sock`): lets the jj working copy ask which paths of
//! a workspace changed since its last snapshot, so `jj st` does not have to walk the whole tree.
//!
//! Protocol (one request per connection, a line each way):
//!   `ping`                              -> `ok <instance> <pid>`
//!   `dirty <instance> <since> <ws>`     -> `ok <instance> <seq> full`
//!                                       |  `ok <instance> <seq> paths <n>` + n NUL-terminated paths
//!   `peek <n>` + n lines `<instance> <since> <ws>` -> n answers as for `dirty` (without counting
//!                                         as a query; for `jj aivs overlap`)
//!   `gc <min dead ratio>`               -> `ok <json stats>` (flush, then a synchronous gc)
//!   `flush`                             -> `ok` (pending commits queued so far, then save all)
//!   errors                              -> `err <message>`

#![cfg_attr(not(aivs_fuse), allow(unused_imports))]

#[cfg(aivs_fuse)]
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

#[cfg(aivs_fuse)]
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

#[cfg(aivs_fuse)]
pub fn cleanup(home: &Path) {
    let _ = std::fs::remove_file(sock_path(home));
}

#[cfg(aivs_fuse)]
fn handle(sh: &Shared, c: UnixStream) -> io::Result<()> {
    c.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    let mut rd = BufReader::new(&c);
    rd.read_line(&mut line)?;
    let mut w = io::BufWriter::new(&c);
    let f: Vec<&str> = line.trim_end().splitn(4, ' ').collect();
    match f.as_slice() {
        ["ping"] => writeln!(w, "ok {} {}", sh.instance, std::process::id())?,
        ["peek", n] => {
            let n: usize = n.parse().unwrap_or(0);
            // Read the whole request before answering (no deadlock on big requests and answers).
            let mut lines = Vec::with_capacity(n);
            for _ in 0..n {
                let mut l = String::new();
                if rd.read_line(&mut l)? == 0 {
                    break;
                }
                lines.push(l);
            }
            for l in lines {
                let g: Vec<&str> = l.trim_end().splitn(3, ' ').collect();
                let [inst, since, ws] = g.as_slice() else {
                    writeln!(w, "err bad request")?;
                    continue;
                };
                match sh.dirty_peek(ws, inst.parse().unwrap_or(0), since.parse().unwrap_or(0)) {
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
        }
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
        ["gc", ratio] => {
            // Synchronous gc without any kernel lock (unlike the mount root's xattr).
            let ratio = ratio.parse::<f64>().unwrap_or(0.0);
            let r = sh.flush_all(true).and_then(|_| sh.gc(ratio));
            match r {
                Ok(Some(_)) => {
                    let j = std::fs::read_to_string(sh.home.join("last-gc.json")).unwrap_or_default();
                    writeln!(w, "ok {}", j.trim())?
                }
                Ok(None) => writeln!(w, "err busy: an import holds the store lock")?,
                Err(e) => writeln!(w, "err {e}")?,
            }
        }
        ["flush"] => {
            sh.drain();
            match sh.flush_all(true) {
                Ok(()) => writeln!(w, "ok")?,
                Err(e) => writeln!(w, "err {e}")?,
            }
        }
        _ => writeln!(w, "err bad request")?,
    }
    w.flush()
}

fn request(home: &Path, req: &str) -> io::Result<Vec<u8>> {
    request_t(home, req, Duration::from_secs(10))
}

fn request_t(home: &Path, req: &str, timeout: Duration) -> io::Result<Vec<u8>> {
    let mut c = UnixStream::connect(sock_path(home))?;
    c.set_read_timeout(Some(timeout))?;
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

/// Run a gc in the daemon and wait for it; returns its stats (JSON).
pub fn gc(home: &Path, ratio: f64) -> io::Result<String> {
    let out = request_t(home, &format!("gc {ratio}"), Duration::from_secs(3600))?;
    let s = String::from_utf8_lossy(&out).trim().to_string();
    match s.strip_prefix("ok ") {
        Some(j) => Ok(j.to_string()),
        None if s.contains("busy") => Err(io::Error::from_raw_os_error(libc::EBUSY)),
        None => Err(io::Error::other(format!("daemon: {s}"))),
    }
}

/// Wait for the commits queued so far and save every workspace.
pub fn flush(home: &Path) -> io::Result<()> {
    let out = request_t(home, "flush", Duration::from_secs(3600))?;
    let s = String::from_utf8_lossy(&out).trim().to_string();
    if s == "ok" { Ok(()) } else { Err(io::Error::other(format!("daemon: {s}"))) }
}

/// Dirty paths of many workspaces in one round trip, without counting as snapshot queries.
/// `qs`: (workspace, token); answers in the same order (`Err` for a workspace the daemon doesn't
/// know).
pub fn peek_many(home: &Path, qs: &[(String, (u64, u64))]) -> io::Result<Vec<Result<Dirty, String>>> {
    let mut req = format!("peek {}\n", qs.len());
    for (ws, (i, s)) in qs {
        req.push_str(&format!("{i} {s} {ws}\n"));
    }
    let req = req.trim_end_matches('\n').to_string();
    let out = request_t(home, &req, Duration::from_secs(30))?;
    let mut pos = 0usize;
    let mut res = Vec::with_capacity(qs.len());
    for _ in qs {
        let nl = out[pos..].iter().position(|&b| b == b'\n').ok_or_else(|| io::Error::other("short answer"))?;
        let head = String::from_utf8_lossy(&out[pos..pos + nl]).to_string();
        pos += nl + 1;
        let f: Vec<&str> = head.split_whitespace().collect();
        let num = |x: &str| x.parse::<u64>().map_err(|_| io::Error::other(format!("bad answer {head:?}")));
        match f.as_slice() {
            ["ok", inst, seq, "full"] => res.push(Ok(Dirty { instance: num(inst)?, seq: num(seq)?, paths: None })),
            ["ok", inst, seq, "paths", n] => {
                let n = num(n)? as usize;
                let mut paths = Vec::with_capacity(n);
                for _ in 0..n {
                    let z = out[pos..].iter().position(|&b| b == 0).ok_or_else(|| io::Error::other("truncated answer"))?;
                    paths.push(String::from_utf8_lossy(&out[pos..pos + z]).to_string());
                    pos += z + 1;
                }
                res.push(Ok(Dirty { instance: num(inst)?, seq: num(seq)?, paths: Some(paths) }));
            }
            _ => res.push(Err(head)),
        }
    }
    Ok(res)
}

/// The daemon's current (instance, sequence number) for a workspace, without counting as a query.
pub fn dirty_position(home: &Path, ws: &str) -> io::Result<(u64, u64)> {
    let r = peek_many(home, &[(ws.to_string(), (0, u64::MAX))])?;
    match r.into_iter().next() {
        Some(Ok(d)) => Ok((d.instance, d.seq)),
        Some(Err(e)) => Err(io::Error::other(e)),
        None => Err(io::Error::other("no answer")),
    }
}
