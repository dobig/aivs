#!/usr/bin/env python3
"""gc safety with open handles in the SAME workspace.

usage: tests/gc_safety.py <workdir>      (run via tests/gc-safety.sh)

A process opens file P; then P is unlinked or replaced via rename-over, while auto-gc (1 s) and
`aivs gc --full` (a tight loop) run. The open handle must keep reading P's original bytes until
it is closed (each read first drops the page cache, so it is served by the daemon), and gc must
not reclaim the stored object that the handle still reads. After close, the object must be
collected (no leak). Matrix: blob size (packed < 64 KiB / loose) x state when opened (committed /
still hashing / hashing, committed while open) x (unlink / rename-over) x access path
(per-workspace / stable pid mode / stable ns mode, when available).
The daemon runs with AIVS_TEST_COMMIT_DELAY_MS (for g1, the workspace of the cases) so the "still
hashing" window is wide and certain; the colocated git loop in g2 writes nonstop meanwhile.
Exit code = number of failures.
"""
import hashlib, json, os, random, socket, subprocess, sys, threading, time

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AIVS = os.environ.get("AIVS_BIN", os.path.join(HERE, "target/release/aivs"))
AIVS_NS = os.environ.get("AIVS_NS_BIN", os.path.expanduser("~/.local/bin/aivs"))
W = os.path.abspath(sys.argv[1])
HOME = os.path.join(W, "home")
M = os.path.join(W, "mnt")
STORE = os.path.join(HOME, "store")
ENV = dict(os.environ, AIVS_HOME=HOME)
# AIVS_TEST_COLOCATE=1: g1/g2 are `jj workspace add` workspaces of a git-colocated jj repo (git
# worktrees whose index is hard-linked to a store object), and a git loop commits in g2 while gc runs.
COLOC = os.environ.get("AIVS_TEST_COLOCATE") == "1"
JJBIN = os.path.join(W, "bin")
REPO = os.path.join(W, "src")
if COLOC:
    os.makedirs(JJBIN, exist_ok=True)
    if not os.path.exists(os.path.join(JJBIN, "jj")):
        os.symlink(AIVS_NS, os.path.join(JJBIN, "jj"))
    ENV.update(PATH=JJBIN + ":" + ENV["PATH"], JJ_USER="gcs", JJ_EMAIL="gcs@localhost", GIT_AUTHOR_NAME="gcs",
               GIT_AUTHOR_EMAIL="gcs@localhost", GIT_COMMITTER_NAME="gcs", GIT_COMMITTER_EMAIL="gcs@localhost",
               GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null")
DELAY_MS = 1500
FAILS, RESULTS = [], []


def log(s):
    print(s, flush=True)


def check(name, cond, detail=""):
    RESULTS.append((name, bool(cond)))
    log(f"  {'ok  ' if cond else 'FAIL'} {name}" + ("" if cond else f" {detail}"))
    if not cond:
        FAILS.append(name)


def sha(b):
    return hashlib.sha256(b).hexdigest()[:16]


AGENT = r'''
import json, os, sys, hashlib
ns = {"os": os, "hashlib": hashlib}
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
    def __init__(self, kind, ws):
        cmd = [sys.executable, "-u", "-c", AGENT]
        if kind == "ns":
            cmd = [AIVS_NS, "aivs", "run", ws, "--mnt", M, "--mode", "ns", "--no-cd", "--"] + cmd
        self.p = subprocess.Popen(cmd, env=dict(ENV, AIVS_WORKSPACE=ws), stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def do(self, code):
        self.p.stdin.write(json.dumps({"code": code}) + "\n")
        self.p.stdin.flush()
        out = json.loads(self.p.stdout.readline())
        if not out["ok"]:
            raise RuntimeError(out["err"])
        return out["r"]

    def close(self):
        self.p.stdin.close()
        self.p.wait()


def path(kind, ws, rel):
    return f"{M}/{ws}/{rel}" if kind == "perws" else f"{M}/ws/{rel}"


def flush():
    os.setxattr(M, "user.aivs.flush", b"1")  # waits for the commits queued so far


def ctl(req):
    """One request on the daemon's control socket."""
    s = socket.socket(socket.AF_UNIX)
    s.connect(os.path.join(HOME, "ctl.sock"))
    s.sendall((req + "\n").encode())
    out = b""
    while True:
        b = s.recv(65536)
        if not b:
            break
        out += b
    s.close()
    return out.decode()


def gc_full():
    """Synchronous `gc --full` (control socket; the mount root's xattr only starts one)."""
    r = ctl("gc 0")
    if not r.startswith("ok "):
        raise OSError(16 if "busy" in r else 5, r.strip())
    return json.loads(r[3:])


def in_store(data):
    """Where `data` is physically present in the store: 'loose', 'pack', 'tmp' (upper file) or None."""
    n = len(data)
    od = os.path.join(STORE, "objects")
    for d in os.listdir(od):
        for f in os.listdir(os.path.join(od, d)):
            p = os.path.join(od, d, f)
            if os.path.getsize(p) == n and open(p, "rb").read() == data:
                return "loose"
    pd = os.path.join(STORE, "packs")
    for f in os.listdir(pd):
        if f.endswith(".dat") and data in open(os.path.join(pd, f), "rb").read():
            return "pack"
    td = os.path.join(STORE, "tmp")
    for f in os.listdir(td):
        p = os.path.join(td, f)
        if os.path.getsize(p) == n and open(p, "rb").read() == data:
            return "tmp"
    return None


def setup():
    src = os.path.join(W, "src")
    os.makedirs(os.path.join(src, "gc"), exist_ok=True)
    open(os.path.join(src, "keep.txt"), "w").write("keep\n")
    if COLOC:
        for c in (["git", "init", "--colocate", src], ["commit", "-m", "base"],
                  ["aivs", "init", "--base", "gcb", "--home", HOME, "--mnt", M]):
            subprocess.run(["jj", *c], env=ENV, cwd=src if c[0] != "git" else W, check=True, capture_output=True)
        time.sleep(1.1)  # older than the git index generated at the first `workspace add` (racy git)
    else:
        subprocess.run([AIVS, "aivs", "import", "gcb", src], env=ENV, check=True, capture_output=True)
    os.makedirs(M, exist_ok=True)
    d = subprocess.Popen([AIVS, "aivs", "mount", M, "--foreground", "--gc-interval", "1"], env=dict(ENV, AIVS_TEST_COMMIT_DELAY_MS=str(DELAY_MS), AIVS_TEST_COMMIT_DELAY_WS="g1"),
                         stdout=open(os.path.join(W, "daemon.log"), "a"), stderr=subprocess.STDOUT)
    for _ in range(200):
        if os.path.ismount(M):
            break
        time.sleep(0.05)
    for w in ("g1", "g2"):
        if COLOC:
            subprocess.run(["jj", "workspace", "add", w], env=ENV, cwd=REPO, check=True, capture_output=True)
        else:
            subprocess.run([AIVS, "aivs", "new", w, "--mnt", M, "--base", "gcb"], env=ENV, check=True, capture_output=True)
    return d


def ns_available():
    if not os.path.exists(AIVS_NS):
        return False
    r = subprocess.run([AIVS_NS, "aivs", "run", "g1", "--mnt", M, "--mode", "ns", "--", "true"], env=ENV, capture_output=True)
    return r.returncode == 0


READ = ("os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED); d = os.pread(fd, {n} + 10, 0);"
        " r = hashlib.sha256(d).hexdigest()[:16]")


def one_case(kind, size, state, op, seed):
    tag = f"{kind}/{'packed' if size < 65536 else 'loose'}/{state}/{op}"
    rel = f"gc/{kind}-{size}-{state}-{op}.bin"
    X = random.Random(seed).randbytes(size)
    Y = random.Random(seed + 1).randbytes(size // 2 + 1)
    a = Agent(kind, "g1")
    p = path(kind, "g1", rel)
    try:
        a.do(f"open({p!r},'wb').write(bytes.fromhex({X.hex()!r}))")
        if state == "committed":
            flush()
        a.do(f"fd = os.open({p!r}, os.O_RDONLY)")
        first = a.do(READ.format(n=size))
        if state == "hashing-then-committed":
            flush()  # the commit lands while the handle is open (upper file becomes the object)
        if op == "unlink":
            a.do(f"os.unlink({p!r})")
        else:
            a.do(f"open({p + '.tmp'!r},'wb').write(bytes.fromhex({Y.hex()!r})); os.rename({p + '.tmp'!r}, {p!r})")
        bad = []
        t_end = time.time() + 3.0  # >= 2 auto-gc ticks plus the --full loop
        while time.time() < t_end:
            h = a.do(READ.format(n=size))
            if h != sha(X):
                bad.append(h)
            time.sleep(0.25)
        flush()
        gc_full()
        gc_full()
        h_after = a.do(READ.format(n=size))
        where = in_store(X)
        check(f"{tag}: open handle reads the original bytes throughout gc (first + {int(3 / 0.25)} reads + after 2x gc --full)",
              first == sha(X) and not bad and h_after == sha(X), f"first={first} bad={bad[:3]} after={h_after}")
        # Does the handle depend on a store object? Committed: it reads the object (hash pinned).
        # Loose + committed-while-open: the upper inode *became* the loose object (inode pinned).
        needs_store = state == "committed" or (state == "hashing-then-committed" and size >= 65536)
        if needs_store:
            check(f"{tag}: gc kept the object while the handle is open (found in store: {where})", where in ("loose", "pack"))
        cur = a.do(f"r = open({p!r},'rb').read().hex() if os.path.exists({p!r}) else None")
        if op == "unlink":
            check(f"{tag}: P is gone for new opens", cur is None)
        else:
            check(f"{tag}: new opens see the replacement", cur is not None and bytes.fromhex(cur) == Y)
        a.do("os.close(fd)")
    finally:
        a.close()
    flush()
    gc_full()
    check(f"{tag}: after close, gc --full reclaims the original (no leak)", in_store(X) is None, str(in_store(X)))
    if op == "rename":
        os.unlink(path("perws", "g1", rel))


def main():
    daemon = setup()
    stop = threading.Event()
    runs, errs = [0], []

    def gc_loop():
        while not stop.is_set():
            try:
                gc_full()
                runs[0] += 1
            except OSError as e:
                if e.errno != 16:
                    errs.append(str(e))
            time.sleep(0.02)

    try:
        kinds = ["perws", "stable"]
        if ns_available():
            kinds.append("ns")
        else:
            log("!! namespace mode unavailable: ns access path NOT tested")
            if os.environ.get("AIVS_REQUIRE_NS"):
                check("namespace mode available", False)
        t = threading.Thread(target=gc_loop)
        t.start()
        git_runs, git_errs = [0], []

        def git_loop():
            g2 = f"{M}/g2"
            i = 0
            while not stop.is_set():
                i += 1
                open(f"{g2}/c{i % 50}.txt", "w").write(f"{i}\n" * (i % 7 + 1) * 4000)
                for c in (["status", "--porcelain"], ["add", "-A"], ["commit", "-qm", f"c{i}"]):
                    r = subprocess.run(["git", *c], cwd=g2, env=ENV, capture_output=True, text=True)
                    if r.returncode != 0:
                        git_errs.append(f"git {c[0]}: {r.stderr.strip()}")
                git_runs[0] += 1
                time.sleep(0.05)

        if COLOC:
            gt = threading.Thread(target=git_loop)
            gt.start()
        seed = 1000
        for kind in kinds:
            log(f"== access path: {kind}")
            for size in (10_000, 3_000_000):
                for state in ("committed", "hashing", "hashing-then-committed"):
                    for op in ("unlink", "rename"):
                        seed += 10
                        try:
                            one_case(kind, size, state, op, seed)
                        except Exception as e:
                            check(f"{kind}/{size}/{state}/{op} raised", False, repr(e))
        stop.set()
        t.join()
        check(f"gc --full loop never failed ({runs[0]} runs)", not errs, str(errs[:3]))
        if COLOC:
            gt.join()
            check(f"git status/add/commit loop in g2 never failed during gc ({git_runs[0]} rounds)", not git_errs and git_runs[0] > 10, str(git_errs[:3]))
            h = open(os.path.join(HOME, "bases/gcb.git-index")).read().split()[0]
            obj = os.path.join(STORE, "objects", h[:2], h[2:])
            check("colocated: gc kept the base's git index object", os.path.exists(obj))
            adm = open(f"{M}/g1/.git").read().split("gitdir:")[1].strip()
            same = os.path.exists(obj) and os.stat(os.path.join(adm, "index")).st_ino == os.stat(obj).st_ino
            check("colocated: g1's index is still the shared (hard-linked) base index", same)
            r1 = subprocess.run(["git", "diff-files", "--name-only"], cwd=f"{M}/g1", env=ENV, capture_output=True, text=True)
            r2 = subprocess.run(["git", "status", "--porcelain", "--untracked-files=no"], cwd=f"{M}/g1", env=ENV, capture_output=True, text=True)
            check("colocated: git in g1 still clean (tracked files, stat data valid)", r1.returncode == 0 and r1.stdout == "" and r2.stdout == "", r1.stdout + r1.stderr + r2.stdout)
            r = subprocess.run(["git", "fsck", "--no-dangling"], cwd=f"{M}/g2", env=ENV, capture_output=True, text=True)
            check("colocated: git fsck in g2 OK after the commit loop", r.returncode == 0, r.stdout[-500:] + r.stderr[-500:])
            n = subprocess.run(["git", "rev-list", "--count", "HEAD"], cwd=f"{M}/g2", env=ENV, capture_output=True, text=True).stdout.strip()
            check("colocated: g2's commits are all there", n.isdigit() and int(n) == git_runs[0] + 1, n)
        r = subprocess.run([AIVS, "aivs", "verify", "--mnt", M], env=ENV, capture_output=True, text=True)
        check("aivs verify: invariant OK, no dangling refs", "INVARIANT OK" in r.stdout and "dangling refs:         0" in r.stdout,
              r.stdout[-500:])
        g2 = open(f"{M}/g2/keep.txt").read()
        check("untouched workspace g2 intact", g2 == "keep\n")
    finally:
        stop.set()
        subprocess.run(["fusermount3", "-u", M])
        daemon.wait()
    n = len(RESULTS)
    log(f"\nRESULT: {n - len(FAILS)}/{n} checks passed")
    for f in FAILS:
        log(f"  failed: {f}")
    sys.exit(len(FAILS))


if __name__ == "__main__":
    main()
