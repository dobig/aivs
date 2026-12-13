#!/usr/bin/env python3
"""Same-path isolation suite: different workspaces modifying the SAME file (same path).

usage: tests/isolation.py <workdir>       (run via tests/isolation.sh, which builds aivs first)

Every scenario runs through both the per-workspace path (<mnt>/wsN/...) and the stable
per-process path (<mnt>/ws/..., resolved from AIVS_WORKSPACE). Processes "in" a workspace are
long-lived agents (python subprocesses with AIVS_WORKSPACE set) so open handles, mmaps and the
kernel page cache are exercised across workspace switches. Exit code = number of failures.
"""
import hashlib, json, mmap, os, random, subprocess, sys, threading, time

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AIVS = os.environ.get("AIVS_BIN", os.path.join(HERE, "target/release/aivs"))
# Namespace mode needs the binary that the AppArmor userns profile is attached to.
AIVS_NS = os.environ.get("AIVS_NS_BIN", os.path.expanduser("~/.local/bin/aivs"))
W = os.path.abspath(sys.argv[1])
HOME = os.path.join(W, "home")
M = os.path.join(W, "mnt")
ENV = dict(os.environ, AIVS_HOME=HOME, JJ_USER="iso", JJ_EMAIL="iso@localhost")
# `jj` is this jj distribution (upstream jj cannot open aivs working copies).
JJBIN = os.path.join(W, "bin")
os.makedirs(JJBIN, exist_ok=True)
if not os.path.exists(os.path.join(JJBIN, "jj")):
    os.symlink(AIVS_NS, os.path.join(JJBIN, "jj"))
ENV["PATH"] = JJBIN + ":" + ENV["PATH"]
FAILS = []
RESULTS = []
# AIVS_TEST_COLOCATE=1: the jj repo of case 7 is git-colocated, so its aivs workspaces are git worktrees.
COLOC = os.environ.get("AIVS_TEST_COLOCATE") == "1"
COLOC_FLAG = "--colocate" if COLOC else "--no-colocate"
KINDS = ["perws", "stable"]  # + "ns" when the namespace mode is available (see main)


def log(s):
    print(s, flush=True)


def check(name, cond, detail=""):
    RESULTS.append((name, bool(cond)))
    if cond:
        log(f"  ok   {name}")
    else:
        FAILS.append(name)
        log(f"  FAIL {name} {detail}")


def sh(*cmd, env=None, cwd=None, check_rc=True):
    r = subprocess.run(cmd, env=env or ENV, cwd=cwd, capture_output=True, text=True)
    if check_rc and r.returncode != 0:
        raise RuntimeError(f"{cmd} failed: {r.stderr}")
    return r.stdout


def sha(b):
    return hashlib.sha256(b).hexdigest()[:16]


def rnd(seed, n):
    return random.Random(seed).randbytes(n)


def tagged(ws, it, n):
    """Content made of 16-byte records that name their writer (detects cross-talk/torn mixes)."""
    rec = f"w{ws:02d}:{it:07d}:".encode().ljust(15, b"-") + b"\n"
    return (rec * (n // 16 + 1))[:n]


def foreign_records(data, ws):
    own = f"w{ws:02d}:".encode()
    bad = 0
    for i in range(0, len(data) - 15, 16):
        if data[i:i + 4] != own:
            bad += 1
    return bad


AGENT = r'''
import json, os, sys, hashlib, mmap
ns = {"os": os, "mmap": mmap, "hashlib": hashlib}
for line in sys.stdin:
    req = json.loads(line)
    try:
        exec(req["code"], ns)
        out = {"ok": True, "r": ns.get("r")}
    except Exception as e:
        out = {"ok": False, "err": f"{type(e).__name__}: {e}"}
    ns.pop("r", None)
    sys.stdout.write(json.dumps(out) + "\n"); sys.stdout.flush()
'''


class Agent:
    """A long-lived process whose stable path <mnt>/ws is workspace `ws`."""

    def __init__(self, ws, kind="stable"):
        self.ws = ws
        env = dict(ENV, AIVS_WORKSPACE=ws)
        cmd = [sys.executable, "-u", "-c", AGENT]
        if kind == "ns":
            # <mnt>/ws is a bind mount of <mnt>/<ws> in a private user+mount namespace
            cmd = [AIVS_NS, "aivs", "run", ws, "--mnt", M, "--mode", "ns", "--no-cd", "--"] + cmd
        self.p = subprocess.Popen(cmd, env=env, stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, text=True)

    def do(self, code):
        self.p.stdin.write(json.dumps({"code": code}) + "\n")
        self.p.stdin.flush()
        out = json.loads(self.p.stdout.readline())
        if not out["ok"]:
            raise RuntimeError(f"agent {self.ws}: {out['err']}")
        return out["r"]

    def close(self):
        self.p.stdin.close()
        self.p.wait()


def flush():
    os.setxattr(M, "user.aivs.flush", b"1")


def gc_full():
    """Synchronous gc --full through the daemon's control socket."""
    import socket
    s = socket.socket(socket.AF_UNIX)
    s.connect(os.path.join(HOME, "ctl.sock"))
    s.sendall(b"gc 0\n")
    out = b""
    while True:
        c = s.recv(65536)
        if not c:
            break
        out += c
    s.close()
    if not out.startswith(b"ok "):
        raise OSError(5, out.decode())


def path(kind, ws, rel):
    return f"{M}/{ws}/{rel}" if kind == "perws" else f"{M}/ws/{rel}"


def read(kind, ws, rel):
    if kind != "perws":
        a = Agent(ws, kind)
        try:
            return bytes.fromhex(a.do(f"r = open({path(kind, ws, rel)!r},'rb').read().hex()"))
        finally:
            a.close()
    return open(path(kind, ws, rel), "rb").read()


def write(kind, ws, rel, data):
    if kind != "perws":
        a = Agent(ws, kind)
        try:
            a.do(f"open({path(kind, ws, rel)!r},'wb').write(bytes.fromhex({data.hex()!r}))")
        finally:
            a.close()
    else:
        with open(path(kind, ws, rel), "wb") as f:
            f.write(data)


def verify_ok(tag):
    r = subprocess.run([AIVS, "aivs", "verify", "--mnt", M], env=ENV, capture_output=True, text=True)
    ok = r.returncode == 0 and "INVARIANT OK" in r.stdout
    check(f"{tag}: aivs verify passes (re-hash, no duplicates, no dangling refs)", ok, r.stdout[-600:] + r.stderr[-300:])
    return r.stdout


ORIG_P = rnd(1, 10_000)          # small -> packed object
ORIG_Q = rnd(2, 3_000_000)       # large -> loose object


def setup():
    src = os.path.join(W, "src")
    os.makedirs(os.path.join(src, "sub"), exist_ok=True)
    open(os.path.join(src, "p.txt"), "wb").write(ORIG_P)
    open(os.path.join(src, "q.bin"), "wb").write(ORIG_Q)
    open(os.path.join(src, "sub/r.txt"), "wb").write(b"r\n")
    sh(AIVS, "aivs", "import", "iso", src)
    os.makedirs(M, exist_ok=True)
    daemon = subprocess.Popen([AIVS, "aivs", "mount", M, "--foreground", "--gc-interval", "1"], env=ENV,
                              stdout=open(os.path.join(W, "daemon.log"), "a"), stderr=subprocess.STDOUT)
    for _ in range(200):
        if os.path.ismount(M):
            break
        time.sleep(0.05)
    for i in range(1, 11):
        sh(AIVS, "aivs", "new", f"w{i}", "--mnt", M, "--base", "iso")
    return daemon


def t1_sequential():
    log("== 1. sequential: w1 writes X, then w2 writes Y")
    for kind in KINDS:
        f = f"seq-{kind}.txt" if False else "p.txt"
        X, Y = rnd(11, 5000), rnd(12, 7000)
        # restore originals first (previous kind's round)
        for w in ("w1", "w2"):
            write("perws", w, "p.txt", ORIG_P)
        write(kind, "w1", f, X)
        write(kind, "w2", f, Y)
        for k2 in KINDS:
            check(f"1/{kind}: w1 sees X via {k2}", read(k2, "w1", f) == X)
            check(f"1/{kind}: w2 sees Y via {k2}", read(k2, "w2", f) == Y)
            check(f"1/{kind}: w3 (untouched) sees original via {k2}", read(k2, "w3", f) == ORIG_P)
    sh(AIVS, "aivs", "new", "fresh1", "--mnt", M, "--base", "iso")
    check("1: a new workspace from the base sees the original", read("perws", "fresh1", "p.txt") == ORIG_P)
    verify_ok("1")


def t2_concurrent():
    log("== 2. concurrent: 8 workspaces write the same path at the same time")
    ws_ids = list(range(1, 9))
    errors = []

    def worker(i, kind, rel, size, iters):
        ws = f"w{i}"
        a = Agent(ws, kind)
        p = path(kind, ws, rel)
        try:
            last = None
            for it in range(iters):
                data = tagged(i, it, size)
                a.do(f"open({p!r},'wb').write({data[:16]!r} * {size // 16} + {data[:size % 16]!r})")
                got = a.do(f"d = open({p!r},'rb').read(); r = [len(d), hashlib.sha256(d).hexdigest()[:16], "
                           f"sum(1 for k in range(0, len(d) - 15, 16) if d[k:k+4] != {('w%02d:' % i).encode()!r})]")
                if got[0] != size or got[1] != sha(data) or got[2] != 0:
                    errors.append((ws, kind, rel, it, got))
                last = data
            final = a.do(f"d = open({p!r},'rb').read(); r = hashlib.sha256(d).hexdigest()[:16]")
            if final != sha(last):
                errors.append((ws, kind, rel, "final", final))
        finally:
            a.close()

    for rel, size, iters in (("p.txt", 3000, 150), ("q.bin", 70_000, 60), ("big.bin", 100 * 1024 * 1024, 3)):
        errors.clear()
        ts = []
        for i in ws_ids:
            kind = KINDS[i % len(KINDS)]
            t = threading.Thread(target=worker, args=(i, kind, rel, size, iters))
            t.start()
            ts.append(t)
        for t in ts:
            t.join()
        check(f"2: {len(ws_ids)} workspaces x {iters} concurrent writes of {size} B to {rel}: no torn/mixed/foreign content",
              not errors, str(errors[:3]))
        # cross-check every workspace through both path kinds after everything settled
        flush()
        bad = []
        for i in ws_ids:
            want = sha(tagged(i, iters - 1, size))
            for kind in KINDS:
                got = read(kind, f"w{i}", rel) if size < 1_000_000 else None
                if got is None:
                    a = Agent(f"w{i}", kind)
                    got_h = a.do(f"r = hashlib.sha256(open({path(kind, f'w{i}', rel)!r},'rb').read()).hexdigest()[:16]")
                    a.close()
                else:
                    got_h = sha(got)
                if got_h != want:
                    bad.append((i, kind))
        check(f"2: after settling, each workspace has exactly its own last {rel} (both path kinds)", not bad, str(bad))
    check("2: untouched workspace w9 still has the original p.txt", read("stable", "w9", "p.txt") == ORIG_P)
    verify_ok("2")


def t3_same_content():
    log("== 3. same content written by two workspaces")
    S = rnd(31, 200_000)  # loose object
    s = rnd(32, 2_000)    # packed object
    for kind in KINDS:
        write(kind, "w1", "same.bin", S)
        write(kind, "w2", "same.bin", S)
        write(kind, "w1", "same.txt", s)
        write(kind, "w2", "same.txt", s)
        flush()
        out1 = sh(AIVS, "aivs", "du", "--paths", "w1")
        out2 = sh(AIVS, "aivs", "du", "--paths", "w2")
        for nm in ("same.bin", "same.txt"):
            check(f"3/{kind}: both see {nm}", read(kind, "w1", nm) == read(kind, "w2", nm) == (S if nm.endswith("bin") else s))
            check(f"3/{kind}: {nm} is stored once (shared, exclusive to neither)",
                  f"/{nm}\tblob" not in out1 and f"/{nm}\tblob" not in out2)
        write(kind, "w1", "same.bin", b"changed by w1")
        check(f"3/{kind}: w1 changed same.bin, w2 unaffected", read(kind, "w2", "same.bin") == S and read(kind, "w1", "same.bin") == b"changed by w1")
        flush()
        out2 = sh(AIVS, "aivs", "du", "--paths", "w2")
        check(f"3/{kind}: after the change the old content is now exclusive to w2 (still stored once)", "/same.bin\tblob" in out2)
    verify_ok("3")


def t4_write_patterns():
    log("== 4. write patterns, each isolated per workspace")
    for kind in KINDS:
        for base_rel, orig in (("p.txt", None), ("q.bin", ORIG_Q)):
            # w4 mutates, w5 holds different content, w9 untouched (w6 was used by test 2)
            other = rnd(41, 12345)
            write("perws", "w5", base_rel, other)
            ws = "w4"
            write("perws", ws, base_rel, ORIG_P if base_rel == "p.txt" else ORIG_Q)
            cur = ORIG_P if base_rel == "p.txt" else ORIG_Q
            a = Agent(ws, kind)
            p = path(kind, ws, base_rel)
            pats = []
            # O_TRUNC overwrite
            a.do(f"f = os.open({p!r}, os.O_WRONLY|os.O_TRUNC); os.write(f, b'trunc-overwrite'); os.close(f)")
            cur = b"trunc-overwrite"; pats.append(("O_TRUNC overwrite", cur))
            # append
            a.do(f"open({p!r},'ab').write(b'+appended')")
            cur += b"+appended"; pats.append(("append", cur))
            # grow then pwrite in the middle
            big = rnd(42, 300_000)
            a.do(f"open({p!r},'wb').write(bytes.fromhex({big.hex()!r}))")
            a.do(f"f = os.open({p!r}, os.O_WRONLY); os.pwrite(f, b'MIDDLE', 150000); os.close(f)")
            cur = big[:150000] + b"MIDDLE" + big[150006:]; pats.append(("pwrite in the middle", cur))
            # mmap write
            a.do(f"f = open({p!r},'r+b'); mm = mmap.mmap(f.fileno(), 0); mm[10:14] = b'MMAP'; mm.flush(); mm.close(); f.close()")
            cur = cur[:10] + b"MMAP" + cur[14:]; pats.append(("mmap write", cur))
            # atomic replace: tmp + rename over P
            d = os.path.dirname(p)
            a.do(f"open({d + '/.tmp-replace'!r},'wb').write(b'atomically replaced'); os.rename({d + '/.tmp-replace'!r}, {p!r})")
            cur = b"atomically replaced"; pats.append(("atomic replace (tmp + rename)", cur))
            # truncate (shrink, then extend with zeros)
            a.do(f"os.truncate({p!r}, 8)"); cur = cur[:8]; pats.append(("truncate shrink", cur))
            a.do(f"os.truncate({p!r}, 20)"); cur = cur + b"\0" * 12; pats.append(("truncate extend", cur))
            # chmod + mtime
            a.do(f"os.chmod({p!r}, 0o600); os.utime({p!r}, (1000000000, 1000000000))")
            got = a.do(f"s = os.stat({p!r}); r = [oct(s.st_mode & 0o777), int(s.st_mtime), open({p!r},'rb').read().hex()]")
            a.close()
            check(f"4/{kind}/{base_rel}: final content after all patterns", bytes.fromhex(got[2]) == cur)
            check(f"4/{kind}/{base_rel}: chmod/mtime applied in w4", got[0] == "0o600" and got[1] == 1000000000, str(got[:2]))
            for k2 in KINDS:
                check(f"4/{kind}/{base_rel}: w5 keeps its own content (via {k2})", read(k2, "w5", base_rel) == other)
                check(f"4/{kind}/{base_rel}: w9 untouched (via {k2})", read(k2, "w9", base_rel) == (ORIG_P if base_rel == "p.txt" else ORIG_Q))
            st6 = os.stat(path("perws", "w9", base_rel))
            check(f"4/{kind}/{base_rel}: w9 mode/mtime untouched", oct(st6.st_mode & 0o777) != "0o600" and int(st6.st_mtime) != 1000000000)
            # restore mode for later tests
            os.chmod(path("perws", "w4", base_rel), 0o644)
        # delete P in w4 while w5 (and w4 itself) keep it open and read
        write("perws", "w5", "p.txt", b"w5 data that stays readable")
        write("perws", "w4", "p.txt", b"w4 data, unlinked while open")
        a4, a5 = Agent("w4", kind), Agent("w5", kind)
        a5.do(f"fh = open({path(kind, 'w5', 'p.txt')!r},'rb')")
        a4.do(f"fh = open({path(kind, 'w4', 'p.txt')!r},'rb')")
        a4.do(f"os.unlink({path(kind, 'w4', 'p.txt')!r})")
        r5 = a5.do("fh.seek(0); r = fh.read().decode()")
        r4 = a4.do("fh.seek(0); r = fh.read().decode()")
        ex = a4.do(f"r = os.path.exists({path(kind, 'w4', 'p.txt')!r})")
        a4.close(); a5.close()
        check(f"4/{kind}: delete in w4 while w5 keeps P open: w5 reads its data", r5 == "w5 data that stays readable")
        check(f"4/{kind}: w4's own unlinked-but-open handle still reads", r4 == "w4 data, unlinked while open")
        check(f"4/{kind}: P is gone in w4 only", ex is False and read("perws", "w5", "p.txt") == b"w5 data that stays readable")
        # Regression: close() of an unlinked handle used to return EIO once the file had been
        # committed to a blob (the kernel's SETATTR on close hit the dropped node -> ENOENT).
        for committed in (False, True):
            write("perws", "w4", "u.txt", b"unlink me")
            if committed:
                time.sleep(3)  # let the background hasher commit it
            a4 = Agent("w4", kind)
            res = a4.do(f"fd = os.open({path(kind, 'w4', 'u.txt')!r}, os.O_RDWR); os.unlink({path(kind, 'w4', 'u.txt')!r});"
                        f" os.ftruncate(fd, 2); os.lseek(fd, 0, 0); d = os.read(fd, 10); os.close(fd); r = d.decode()")
            a4.close()
            check(f"4/{kind}: unlink-while-open ({'committed' if committed else 'dirty'}): ftruncate+read+close succeed", res == "un", res)
        write("perws", "w4", "p.txt", ORIG_P)
    verify_ok("4")


def t5_open_handles_and_page_cache():
    log("== 5. open handles and page cache across workspaces")
    for kind in KINDS:
        for rel in ("p.txt", "q.bin"):
            d1, d2 = rnd(51, 40_000 if rel == "p.txt" else 2_000_000), rnd(52, 40_000 if rel == "p.txt" else 2_000_000)
            write("perws", "w7", rel, d1)
            write("perws", "w8", rel, ORIG_P)
            a7, a8 = Agent("w7", kind), Agent("w8", kind)
            p7, p8 = path(kind, "w7", rel), path(kind, "w8", rel)
            a7.do(f"fh = open({p7!r},'rb'); first = fh.read(); f2 = open({p7!r},'rb'); mm = mmap.mmap(f2.fileno(), 0, prot=mmap.PROT_READ)")
            a8.do(f"open({p8!r},'wb').write(bytes.fromhex({d2.hex()!r}))")
            h_handle = a7.do("fh.seek(0); r = hashlib.sha256(fh.read()).hexdigest()[:16]")
            h_mmap = a7.do("r = hashlib.sha256(mm[:]).hexdigest()[:16]")
            h_reopen = a7.do(f"r = hashlib.sha256(open({p7!r},'rb').read()).hexdigest()[:16]")
            h8 = a8.do(f"r = hashlib.sha256(open({p8!r},'rb').read()).hexdigest()[:16]")
            # and the other direction: w8 modifies again while w7 re-reads through the cache
            a8.do(f"open({p8!r},'wb').write(b'w8 second version')")
            h_again = a7.do(f"r = hashlib.sha256(open({p7!r},'rb').read()).hexdigest()[:16]")
            a7.do("mm.close(); f2.close(); fh.close()")
            a7.close(); a8.close()
            check(f"5/{kind}/{rel}: w7's open handle keeps w7's data after w8 modifies P", h_handle == sha(d1))
            check(f"5/{kind}/{rel}: w7's mmap keeps w7's data", h_mmap == sha(d1))
            check(f"5/{kind}/{rel}: w7 re-open after w8's write: no stale/leaked page cache", h_reopen == sha(d1) and h_again == sha(d1))
            check(f"5/{kind}/{rel}: w8 sees its own write", h8 == sha(d2))
        # page cache in the other direction: w8 reads (fills cache), w7 writes, w8 re-reads
        write("perws", "w7", "p.txt", b"w7 v1"); write("perws", "w8", "p.txt", b"w8 v1")
        a7, a8 = Agent("w7", kind), Agent("w8", kind)
        r1 = a8.do(f"r = open({path(kind, 'w8', 'p.txt')!r},'rb').read().decode()")
        a7.do(f"open({path(kind, 'w7', 'p.txt')!r},'wb').write(b'w7 v2 longer content')")
        r2 = a8.do(f"r = open({path(kind, 'w8', 'p.txt')!r},'rb').read().decode()")
        r3 = a7.do(f"r = open({path(kind, 'w7', 'p.txt')!r},'rb').read().decode()")
        a7.close(); a8.close()
        check(f"5/{kind}: cached read in w8, write in w7, re-read in w8 shows w8's data", r1 == r2 == "w8 v1", f"{r1!r} {r2!r}")
        check(f"5/{kind}: w7 sees its new data", r3 == "w7 v2 longer content")
    # Mixed: the same process tree reads via the per-workspace path while another workspace writes via the stable path.
    write("perws", "w7", "p.txt", b"w7 per-ws"); write("perws", "w8", "p.txt", b"w8 per-ws")
    a8 = Agent("w8")
    a8.do(f"open({M + '/ws/p.txt'!r},'wb').write(b'w8 via stable')")
    a8.close()
    check("5/mixed: per-ws read of w7 unaffected by w8's stable-path write", read("perws", "w7", "p.txt") == b"w7 per-ws")
    check("5/mixed: per-ws read of w8 sees its stable-path write", read("perws", "w8", "p.txt") == b"w8 via stable")
    verify_ok("5")


def t6_hash_race_and_gc():
    log("== 6. background hashing race + concurrent gc")
    stop = threading.Event()
    gc_runs = [0]
    gc_err = []

    def gc_loop():
        while not stop.is_set():
            try:
                gc_full()
                gc_runs[0] += 1
            except OSError as e:
                if e.errno != 16:  # EBUSY = import lock held: fine
                    gc_err.append(str(e))

    t = threading.Thread(target=gc_loop)
    t.start()
    try:
        bad = []
        for kind in KINDS:
            for it in range(6):
                v1a, v2, v1b = rnd(600 + it, 32 << 20), rnd(700 + it, 32 << 20), rnd(800 + it, 5000)
                # w1 writes, then immediately w2 and w1 again (before the 32 MB hash can finish)
                write(kind, "w1", "race.bin", v1a)
                write(kind, "w2", "race.bin", v2)
                write(kind, "w1", "race.bin", v1b)
                write(kind, "w2", "race.txt", v1b)  # small, same bytes as w1's: dedup during the race
                g1, g2 = read(kind, "w1", "race.bin"), read(kind, "w2", "race.bin")
                if g1 != v1b or g2 != v2:
                    bad.append((kind, it, sha(g1), sha(g2)))
        # Let all commits finish while gc keeps running, then check again.
        flush()
        time.sleep(1.5)
        for kind in KINDS:
            g1, g2 = read(kind, "w1", "race.bin"), read(kind, "w2", "race.bin")
            if g1 != rnd(805, 5000) or g2 != rnd(705, 32 << 20):
                bad.append((kind, "final"))
    finally:
        stop.set()
        t.join()
    check(f"6: final contents correct after racing writes ({gc_runs[0]} gc runs in parallel)", not bad, str(bad))
    check("6: gc never failed", not gc_err, str(gc_err[:3]))
    check("6: untouched workspace still reads the original", read("stable", "w10", "q.bin") == ORIG_Q)
    out = verify_ok("6")
    check("6: no dangling references (gc deleted nothing in use)", "dangling refs:         0" in out)


def t7_jj():
    log("== 7. jj: two workspaces change the same file differently")
    repo = os.path.join(W, "jjrepo")
    if not os.path.exists(repo):
        sh("jj", "git", "init", COLOC_FLAG, repo)
        open(os.path.join(repo, "P.txt"), "w").write("line1\nline2\nline3\n")
        sh("jj", "describe", "-m", "base", cwd=repo)
        sh("jj", "new", cwd=repo)
        sh("jj", "st", cwd=repo)
    sh(AIVS, "aivs", "import", "jjb", repo)
    # jj-dist: `jj workspace add` creates the aivs workspace (repo settings given with --config here).
    cfg = ["--config", "aivs.enabled=true", "--config", f"aivs.home={HOME}", "--config", f"aivs.mnt={M}"]
    for w in ("j1", "j2", "j3"):
        sh("jj", "-R", repo, *cfg, "workspace", "add", w, "--base", "jjb")
    sh("sed", "-i", "s/line2/line2 changed by j1/", f"{M}/j1/P.txt")
    a = Agent("j2")
    a.do(f"s = open({M + '/ws/P.txt'!r}).read().replace('line2', 'line2 changed by j2'); open({M + '/ws/P.txt'!r},'w').write(s)")
    a.close()
    d1 = sh("jj", "diff", "--git", cwd=f"{M}/j1")
    d2 = sh("jj", "diff", "--git", env=dict(ENV, AIVS_WORKSPACE="j2"), cwd=f"{M}/ws")
    d3 = sh("jj", "diff", "--stat", env=dict(ENV, AIVS_WORKSPACE="j3"), cwd=f"{M}/ws")
    if "ns" in KINDS:
        d2n = sh(AIVS_NS, "aivs", "run", "j2", "--mnt", M, "--mode", "ns", "--", "jj", "diff", "--git")
        d3n = sh(AIVS_NS, "aivs", "run", "j3", "--mnt", M, "--mode", "ns", "--", "jj", "diff", "--stat")
        check("7/ns: j2's jj diff in the namespace mode equals the pid-mode one", d2n == d2, d2n)
        check("7/ns: untouched j3 has no changes in the namespace mode", "0 files changed" in d3n or d3n.strip() == "", d3n)
    log("    jj diff in j1:\n      " + "\n      ".join(d1.strip().splitlines()))
    log("    jj diff in j2 (run at the stable path):\n      " + "\n      ".join(d2.strip().splitlines()))
    check("7: j1's jj diff shows only j1's change", "+line2 changed by j1" in d1 and "j2" not in d1 and d1.count("diff --git") == 1)
    check("7: j2's jj diff shows only j2's change", "+line2 changed by j2" in d2 and "j1" not in d2 and d2.count("diff --git") == 1)
    check("7: untouched j3 has no changes", "0 files changed" in d3 or d3.strip() == "", d3)
    if COLOC:
        g1 = sh("git", "diff", cwd=f"{M}/j1")
        g2 = sh("git", "diff", env=dict(ENV, AIVS_WORKSPACE="j2"), cwd=f"{M}/ws")
        g3 = sh("git", "status", "--porcelain", cwd=f"{M}/j3")
        check("7/git: j1's git diff shows only j1's change", "+line2 changed by j1" in g1 and "j2" not in g1, g1)
        check("7/git: j2's git diff (stable path) shows only j2's change", "+line2 changed by j2" in g2 and "j1" not in g2, g2)
        check("7/git: untouched j3 is clean for git", g3.strip() == "", g3)
        if "ns" in KINDS:
            g2n = sh(AIVS_NS, "aivs", "run", "j2", "--mnt", M, "--mode", "ns", "--", "git", "diff")
            check("7/git/ns: j2's git diff in the namespace mode equals the pid-mode one", g2n == g2, g2n)
    sh("jj", "describe", "-m", "j1 edit", cwd=f"{M}/j1")
    sh("jj", "describe", "-m", "j2 edit", cwd=f"{M}/j2")
    # Combine both changes in j3: a merge commit of the two working-copy commits.
    env3 = dict(ENV, AIVS_WORKSPACE="j3")
    out = subprocess.run(["jj", "new", "j1@", "j2@", "-m", "merge j1+j2"], env=env3, cwd=f"{M}/ws", capture_output=True, text=True)
    st = sh("jj", "st", env=env3, cwd=f"{M}/ws")
    content = open(f"{M}/j3/P.txt").read()
    log("    jj new j1@ j2@ (in j3): " + (out.stderr.strip().replace("\n", "\n      ")))
    log("    jj st:\n      " + "\n      ".join(st.strip().splitlines()))
    log("    P.txt in j3:\n      " + "\n      ".join(content.splitlines()))
    check("7: merging both changes reports a conflict on P.txt (nothing silently lost)",
          "conflict" in (out.stderr + st).lower() and "P.txt" in (out.stderr + st))
    check("7: conflict markers carry both sides", "changed by j1" in content and "changed by j2" in content)
    # Rebase j2's commit onto j1's: also a conflict.
    rb = subprocess.run(["jj", "rebase", "-r", "j2@", "-d", "j1@"], env=env3, cwd=f"{M}/ws", capture_output=True, text=True)
    log("    jj rebase -r j2@ -d j1@: " + rb.stderr.strip().replace("\n", "\n      "))
    lg = sh("jj", "log", "-r", "j2@", "-T", 'if(conflict, "CONFLICT ", "clean ") ++ description', "--no-graph", env=env3, cwd=f"{M}/ws")
    check("7: rebasing j2's change onto j1's marks j2's commit conflicted", "CONFLICT" in lg, lg)
    check("7: j1's file is untouched by all of this", "changed by j1" in open(f"{M}/j1/P.txt").read() and "j2" not in open(f"{M}/j1/P.txt").read())
    verify_ok("7")


NS_PROBE = r"""
import os, sys, json, hashlib
p = os.environ["AIVS_MNT"] + "/ws/p.txt"
st = os.stat(p)
print(json.dumps({"mode": os.environ.get("AIVS_MODE"), "cwd": os.getcwd(), "uid": os.getuid(), "gid": os.getgid(),
                  "st_uid": st.st_uid, "st_gid": st.st_gid, "data": open(p, "rb").read().hex(),
                  "userns": os.readlink("/proc/self/ns/user"), "mntns": os.readlink("/proc/self/ns/mnt")}))
"""


def ns_json(ws, *extra, binary=None, mode="ns"):
    r = subprocess.run([binary or AIVS_NS, "aivs", "run", ws, "--mnt", M, "--mode", mode, *extra, "--", sys.executable, "-c", NS_PROBE],
                       env=ENV, capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError(r.stderr)
    return json.loads(r.stdout.strip().splitlines()[-1]), r.stderr


def t8_ns():
    log("== 8. namespace mode: visibility, ownership, lifetime, nesting, fallback")
    if "ns" not in KINDS:
        check("8: namespace mode available", False, "aivs run --mode ns failed (AppArmor userns profile not loaded?)")
        return
    write("perws", "w1", "p.txt", b"w1 ns data"); write("perws", "w2", "p.txt", b"w2 ns data")
    j, _ = ns_json("w1")
    check("8: AIVS_MODE=ns, cwd is <mnt>/ws", j["mode"] == "ns" and j["cwd"] == f"{M}/ws", str(j))
    check("8: own uid/gid unchanged inside (1:1 map) and files owned by the caller",
          j["uid"] == os.getuid() and j["gid"] == os.getgid() and j["st_uid"] == os.getuid() and j["st_gid"] == os.getgid(), str(j))
    check("8: private user and mount namespaces", j["userns"] != os.readlink("/proc/self/ns/user") and j["mntns"] != os.readlink("/proc/self/ns/mnt"))
    check("8: w1 sees w1's data at <mnt>/ws", bytes.fromhex(j["data"]) == b"w1 ns data")
    # outside: no mount leaked, <mnt>/ws still pid-resolved (ENOENT for an unregistered process)
    a1 = Agent("w1", "ns")
    a1.do("r = 0")
    leaked = f" {M}/ws " in open("/proc/self/mountinfo").read()
    r = subprocess.run(["cat", f"{M}/ws/p.txt"], env={k: v for k, v in ENV.items() if k != "AIVS_WORKSPACE"}, capture_output=True)
    check("8: the bind mount is invisible outside (mountinfo) while a ns agent runs", not leaked)
    check("8: outside, an unregistered process gets ENOENT at <mnt>/ws (pid mode unchanged)", r.returncode != 0 and b"No such file" in r.stderr, r.stderr)
    check("8: outside, a pid-mode w2 process sees w2 at <mnt>/ws concurrently", read("stable", "w2", "p.txt") == b"w2 ns data")
    # two ns agents hammer the same path concurrently
    a2 = Agent("w2", "ns")
    errs = []

    def hammer(a, want, n=3000):
        got = a.do(f"r = sum(1 for _ in range({n}) if open({M + '/ws/p.txt'!r},'rb').read() != {want!r})")
        if got:
            errs.append((a.ws, got))
    ts = [threading.Thread(target=hammer, args=(a1, b"w1 ns data")), threading.Thread(target=hammer, args=(a2, b"w2 ns data"))]
    [t.start() for t in ts]
    [t.join() for t in ts]
    check("8: two ns agents (w1, w2) at the same stable path: 2 x 3000 concurrent reads, 0 foreign", not errs, str(errs))
    a1.do(f"open({M + '/ws/p.txt'!r},'wb').write(b'w1 rewrote in ns')")
    check("8: a write in ns w1 lands in w1 only", read("perws", "w1", "p.txt") == b"w1 rewrote in ns" and
          a2.do(f"r = open({M + '/ws/p.txt'!r},'rb').read().decode()") == "w2 ns data")
    a1.close(); a2.close()
    # nesting: inside ns w1, aivs run w2 sees w2; the outer view is unchanged afterwards
    out = subprocess.run([AIVS_NS, "aivs", "run", "w1", "--mnt", M, "--mode", "ns", "--", "sh", "-c",
                          f"cat {M}/ws/p.txt; echo; {AIVS_NS} aivs run w2 -- sh -c 'cat {M}/ws/p.txt; echo; echo $AIVS_MODE'; cat {M}/ws/p.txt; echo; echo $AIVS_MODE"],
                         env=ENV, capture_output=True, text=True)
    check("8: nested aivs run (w1 -> w2 -> back): each level sees its own workspace",
          out.stdout.split("\n")[:5] == ["w1 rewrote in ns", "w2 ns data", "ns", "w1 rewrote in ns", "ns"], out.stdout + out.stderr)
    # lifetime: a detached daemon keeps the namespace (and the workspace view) after aivs run exits
    res = os.path.join(W, "ns-daemon.out")
    if os.path.exists(res):
        os.unlink(res)
    subprocess.run([AIVS_NS, "aivs", "run", "w2", "--mnt", M, "--mode", "ns", "--", "sh", "-c",
                    f"setsid sh -c 'sleep 1.5; cat {M}/ws/p.txt > {res}.tmp; mv {res}.tmp {res}' </dev/null >/dev/null 2>&1 &"],
                   env=ENV, check=True)
    for _ in range(100):
        if os.path.exists(res):
            break
        time.sleep(0.1)
    check("8: a daemonized child (setsid, reparented) still sees its workspace after aivs run exited",
          os.path.exists(res) and open(res, "rb").read() == b"w2 ns data")
    # fallback: a binary the AppArmor profile does not cover falls back to pid mode, loudly
    if os.path.realpath(AIVS) != os.path.realpath(AIVS_NS):
        try:
            j, err = ns_json("w2", binary=AIVS, mode="auto")
            restricted = open("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").read().strip() == "1"
            if restricted:
                check("8: auto mode falls back to pid mode with a message when userns is denied",
                      j["mode"] == "pid" and "falling back to pid mode" in err and bytes.fromhex(j["data"]) == b"w2 ns data", err + str(j))
            else:
                log("    (userns unrestricted here: fallback not exercised)")
        except Exception as e:
            check("8: auto-mode fallback", False, repr(e))
    j, err = ns_json("w2", mode="pid")
    check("8: --mode pid still works", j["mode"] == "pid" and bytes.fromhex(j["data"]) == b"w2 ns data", err)
    r = subprocess.run([AIVS_NS, "aivs", "run", "w2", "--mnt", M, "--mode", "ns", "--", "sh", "-c", f"ls {M}/ws/ >/dev/null && {AIVS_NS} aivs gc --mnt {M} --full >/dev/null && echo ok"],
                       env=ENV, capture_output=True, text=True)
    check("8: daemon control (aivs gc) works from inside the namespace", r.stdout.strip() == "ok", r.stderr)
    write("perws", "w1", "p.txt", ORIG_P); write("perws", "w2", "p.txt", ORIG_P)
    verify_ok("8")


def main():
    daemon = setup()
    r = subprocess.run([AIVS_NS, "aivs", "run", "w1", "--mnt", M, "--mode", "ns", "--", "true"], env=ENV, capture_output=True, text=True)
    if r.returncode == 0:
        KINDS.append("ns")
        log(f"namespace mode available ({AIVS_NS}): access paths = {KINDS}")
    else:
        log(f"!! namespace mode NOT available: {r.stderr.strip()}")
    try:
        for t in (t1_sequential, t2_concurrent, t3_same_content, t4_write_patterns, t5_open_handles_and_page_cache,
                  t6_hash_race_and_gc, t7_jj, t8_ns):
            try:
                t()
            except Exception as e:
                check(f"{t.__name__} raised", False, repr(e))
    finally:
        subprocess.run(["fusermount3", "-u", M])
        daemon.wait()
    n = len(RESULTS)
    log(f"\nRESULT: {n - len(FAILS)}/{n} checks passed")
    for f in FAILS:
        log(f"  failed: {f}")
    sys.exit(len(FAILS))


if __name__ == "__main__":
    main()
