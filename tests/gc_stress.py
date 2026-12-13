#!/usr/bin/env python3
"""gc under nonstop writes: progress, latency, and no lost or corrupt blobs.

usage: tests/gc_stress.py <workdir> [seconds]      (run via tests/gc-stress.sh)

A daemon (auto-gc every 1 s; hashing runs for real, so commits are pending all the time)
serves 4 workspaces. In each, a writer thread runs nonstop for the whole test:
create / overwrite / rename(-over) / unlink of files, both packed (< 64 KiB) and loose sizes,
with contents drawn from a *small pool*, so writes constantly re-create content that has just
become garbage (a dedup hit on an object the sweep is about to delete: the race the gc epoch
must win). Each writer also keeps a few read-only handles open on files it then unlinks or
renames over, and re-reads them (page cache dropped) to check they still return their bytes.
Meanwhile:
  * a gc loop runs `gc --full` through the control socket back to back (every gc must finish,
    each in bounded time, while the writers never pause);
  * a probe times `ls <mnt>` and `stat <mnt>/<ws>` every 20 ms (must stay low during gc).
Afterwards the writers stop and every file is compared with the writer's model of what it
must contain; then flush + gc + `aivs verify` (full re-hash, no dangling refs) must pass.
Exit code = number of failures.
"""
import hashlib, json, os, random, socket, statistics, subprocess, sys, threading, time

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AIVS = os.environ.get("AIVS_BIN", os.path.join(HERE, "target/release/aivs"))
W = os.path.abspath(sys.argv[1])
SECS = float(sys.argv[2]) if len(sys.argv) > 2 else 30.0
HOME = os.path.join(W, "home")
M = os.path.join(W, "mnt")
ENV = dict(os.environ, AIVS_HOME=HOME)
WSS = ["s1", "s2", "s3", "s4"]
GC_BOUND_S = float(os.environ.get("GC_BOUND_S", "3"))
FAILS, RESULTS = [], []


def log(s):
    print(s, flush=True)


def check(name, cond, detail=""):
    RESULTS.append((name, bool(cond)))
    log(f"  {'ok  ' if cond else 'FAIL'} {name}" + ("" if cond else f" {detail}"))
    if not cond:
        FAILS.append(name)


def ctl(req, timeout=600):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(timeout)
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


# Content pool: few distinct contents per size class, so garbage is constantly re-created.
POOL = []
for i in range(24):
    r = random.Random(i)
    size = r.choice([100, 3000, 40_000, 70_000, 300_000, 2_000_000])
    POOL.append(r.randbytes(size))


def setup():
    src = os.path.join(W, "src")
    os.makedirs(os.path.join(src, "d"), exist_ok=True)
    for i in range(50):
        open(os.path.join(src, "d", f"base{i}.txt"), "wb").write(POOL[i % len(POOL)][: 1000 + i])
    subprocess.run([AIVS, "aivs", "import", "b", src], env=ENV, check=True, capture_output=True)
    os.makedirs(M, exist_ok=True)
    d = subprocess.Popen([AIVS, "aivs", "mount", M, "--foreground", "--gc-interval", "1"],
                         env=dict(ENV, AIVS_TEST_COMMIT_DELAY_MS=os.environ.get("AIVS_TEST_COMMIT_DELAY_MS", "0")),
                         stdout=open(os.path.join(W, "daemon.log"), "a"), stderr=subprocess.STDOUT)
    for _ in range(200):
        if os.path.ismount(M):
            break
        time.sleep(0.05)
    for w in WSS:
        subprocess.run([AIVS, "aivs", "new", w, "--mnt", M, "--base", "b"], env=ENV, check=True, capture_output=True)
    return d


def drop_read(fd, n):
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    return os.pread(fd, n + 10, 0)


class Writer(threading.Thread):
    def __init__(self, ws, seed, stop):
        super().__init__()
        self.ws, self.r, self.stop = ws, random.Random(seed), stop
        self.root = f"{M}/{ws}/w"
        self.model = {}  # name -> pool index
        self.held = []  # (fd, pool index)
        self.ops = 0
        self.errors = []
        self.held_checks = 0

    def path(self, n):
        return f"{self.root}/{n}"

    def write(self, name, k):
        tmp = self.path(name + ".tmp")
        with open(tmp, "wb") as f:
            f.write(POOL[k])
        os.rename(tmp, self.path(name))
        self.model[name] = k

    def run(self):
        os.makedirs(self.root, exist_ok=True)
        names = [f"f{i}" for i in range(40)]
        while not self.stop.is_set():
            try:
                self.step(names)
                self.ops += 1
            except Exception as e:
                self.errors.append(repr(e))
                if len(self.errors) > 20:
                    return
        for fd, k in self.held:
            d = drop_read(fd, len(POOL[k]))
            if d != POOL[k]:
                self.errors.append(f"held handle content changed at end (pool {k})")
            os.close(fd)
        self.held = []

    def step(self, names):
        r = self.r
        op = r.random()
        name = r.choice(names)
        if op < 0.40:  # create/overwrite in place (O_TRUNC) or via rename-over
            k = r.randrange(len(POOL))
            if r.random() < 0.5:
                with open(self.path(name), "wb") as f:
                    f.write(POOL[k])
                self.model[name] = k
            else:
                self.write(name, k)
        elif op < 0.55:  # rename to another name (over it, if present)
            if name in self.model:
                dst = r.choice(names)
                os.rename(self.path(name), self.path(dst))
                if dst != name:
                    self.model[dst] = self.model.pop(name)
        elif op < 0.70:  # unlink
            if name in self.model:
                os.unlink(self.path(name))
                del self.model[name]
        elif op < 0.85:  # open a read handle, then make its name go away
            if name in self.model and len(self.held) < 6:
                k = self.model[name]
                fd = os.open(self.path(name), os.O_RDONLY)
                self.held.append((fd, k))
                if r.random() < 0.5:
                    os.unlink(self.path(name))
                    del self.model[name]
                else:
                    self.write(name, r.randrange(len(POOL)))
        elif op < 0.95:  # re-read a held handle
            if self.held:
                i = r.randrange(len(self.held))
                fd, k = self.held[i]
                d = drop_read(fd, len(POOL[k]))
                self.held_checks += 1
                if d != POOL[k]:
                    self.errors.append(f"held handle read wrong bytes (pool {k}, got {len(d)} bytes)")
                if r.random() < 0.3:
                    os.close(fd)
                    self.held.pop(i)
        else:  # read a file through its name
            if name in self.model:
                d = open(self.path(name), "rb").read()
                if d != POOL[self.model[name]]:
                    self.errors.append(f"{name}: read wrong bytes")


def main():
    daemon = setup()
    stop = threading.Event()
    try:
        writers = [Writer(w, 100 + i, stop) for i, w in enumerate(WSS)]
        for t in writers:
            t.start()
        gc_times, gc_errs, gc_stats = [], [], []
        lat = {"ls": [], "stat": []}

        def gc_loop():
            while not stop.is_set():
                t = time.monotonic()
                try:
                    if os.environ.get("GC_VIA_XATTR"):  # (to measure builds without the ctl `gc`)
                        os.setxattr(M, "user.aivs.gc", b"0")
                        r = "ok " + open(os.path.join(HOME, "last-gc.json")).read()
                    else:
                        r = ctl("gc 0")
                    if not r.startswith("ok "):
                        gc_errs.append(r.strip())
                    else:
                        gc_stats.append(json.loads(r[3:]))
                except Exception as e:
                    gc_errs.append(repr(e))
                gc_times.append(time.monotonic() - t)

        def probe():
            while not stop.is_set():
                t = time.monotonic()
                os.listdir(M)
                lat["ls"].append(time.monotonic() - t)
                t = time.monotonic()
                os.stat(f"{M}/{WSS[0]}")
                lat["stat"].append(time.monotonic() - t)
                time.sleep(0.02)

        gt, pt = threading.Thread(target=gc_loop), threading.Thread(target=probe)
        gt.start(); pt.start()
        time.sleep(SECS)
        # The writers must still be running (they never paused) while gc made progress.
        pending = json.load(open(os.path.join(HOME, "daemon-stats.json"))).get("pending_commits", 0)
        stop.set()
        for t in writers + [gt, pt]:
            t.join()
        check("daemon alive after the write phase", daemon.poll() is None, f"exit status {daemon.poll()}")
        ops = sum(w.ops for w in writers)
        log(f"writer ops: {ops} ({ops / SECS:.0f}/s), held-handle re-reads: {sum(w.held_checks for w in writers)}, "
            f"pending commits at the end of the write phase: {pending}")
        n = len(gc_times)
        if n:
            q = sorted(gc_times)
            log(f"gc --full runs: {n}; duration ms: median {statistics.median(q) * 1000:.0f}, p95 {q[int(n * 0.95) - 1 if n > 1 else 0] * 1000:.0f}, max {q[-1] * 1000:.0f}")
            removed = sum(s.get("objects", 0) for s in gc_stats)
            touched = sum(s.get("touched_during_gc", 0) for s in gc_stats)
            log(f"gc removed {removed} objects in total; {touched} objects touched during a gc (kept by the epoch)")
        for k, v in lat.items():
            if v:
                q = sorted(v)
                log(f"{k} <mnt> latency during gc ms: median {statistics.median(q) * 1000:.2f}, p99 {q[int(len(q) * 0.99) - 1] * 1000:.2f}, max {q[-1] * 1000:.2f} ({len(q)} samples)")
        check(f"gc made progress under nonstop writes ({n} gc --full runs in {SECS:.0f} s)", n >= SECS / GC_BOUND_S and not gc_errs, str(gc_errs[:3]))
        check(f"every gc finished within {GC_BOUND_S} s (max {max(gc_times or [0]):.2f} s)", gc_times and max(gc_times) < GC_BOUND_S)
        check("writers kept writing during gc", all(w.ops > 100 for w in writers), str([w.ops for w in writers]))
        check("ls <mnt> stays fast during gc (max < 100 ms)", lat["ls"] and max(lat["ls"]) < 0.1, f"max {max(lat['ls'] or [0])}")
        check("stat <mnt>/<ws> stays fast during gc (max < 100 ms)", lat["stat"] and max(lat["stat"]) < 0.1, f"max {max(lat['stat'] or [0])}")
        check("no writer error, open handles always read their original bytes", all(not w.errors for w in writers),
              str([w.errors[:2] for w in writers]))
        # Every file has exactly the content the writer last gave it (perws path, then via a fresh daemon below).
        def compare(tag):
            bad = []
            for w in writers:
                names = set(os.listdir(w.root))
                if names != set(w.model):
                    bad.append(f"{w.ws}: names differ: extra {sorted(names - set(w.model))[:3]} missing {sorted(set(w.model) - names)[:3]}")
                for name, k in w.model.items():
                    try:
                        d = open(w.path(name), "rb").read()
                    except OSError as e:
                        bad.append(f"{w.ws}/{name}: {e}")
                        continue
                    if d != POOL[k]:
                        bad.append(f"{w.ws}/{name}: wrong content")
            check(f"{tag}: every file has its last written content ({sum(len(w.model) for w in writers)} files)", not bad, str(bad[:5]))
        compare("after the run")
        r = ctl("gc 0")
        check("final gc --full ok", r.startswith("ok "), r)
        r = subprocess.run([AIVS, "aivs", "verify", "--mnt", M], env=ENV, capture_output=True, text=True)
        check("aivs verify: invariant OK, no dangling refs (no lost or corrupt blob)",
              "INVARIANT OK" in r.stdout and "dangling refs:         0" in r.stdout, r.stdout[-800:] + r.stderr[-300:])
        # Remount: everything must load back from the store with identical contents.
        subprocess.run(["fusermount3", "-u", M], check=True)
        daemon.wait()
        daemon = subprocess.Popen([AIVS, "aivs", "mount", M, "--foreground"], env=ENV,
                                  stdout=open(os.path.join(W, "daemon.log"), "a"), stderr=subprocess.STDOUT)
        for _ in range(200):
            if os.path.ismount(M):
                break
            time.sleep(0.05)
        compare("after remount")
        r = subprocess.run([AIVS, "aivs", "verify", "--mnt", M], env=ENV, capture_output=True, text=True)
        check("aivs verify after remount", "INVARIANT OK" in r.stdout and "dangling refs:         0" in r.stdout, r.stdout[-800:])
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
