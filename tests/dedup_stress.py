#!/usr/bin/env python3
"""Randomized writers against a running dedup (tests/reflink-dedup-safety.sh, the stress oracle).

    dedup_stress.py run WS_ROOT WORKSPACES NWORKERS SECONDS SEED OUT.json
    dedup_stress.py verify OUT.json

A pool of files under <WS_ROOT>/<ws>/stress/ for each workspace in WORKSPACES (comma-separated),
whose contents are drawn from a few templates, so most of them are duplicates across workspaces
all the time: the maintenance daemon keeps replacing them. NWORKERS processes do random operations
on them for SECONDS: writes through file descriptors opened earlier and held for a while (O_RDWR,
O_WRONLY, O_APPEND, O_TRUNC), same-size overwrites that restore the mtime, writes through shared
mappings whose fd was closed, editor-style atomic saves, truncation, chmod, hard links that come
and go, and setting a file back to a template (a fresh duplicate). Each path belongs to one worker,
so every operation's effect is known: the worker keeps the intended content and mode of each of its
paths (the oracle). `verify` compares every path with the oracle (SHA-256 and mode) and checks that
no other file exists in the pool directories. Exit 0 iff everything matches.
"""
import ctypes, ctypes.util, hashlib, json, os, random, sys, time

libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
libc.msync.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]

SLOTS = 16
MODES = [0o644, 0o664, 0o640, 0o600]


def sha(b):
    return hashlib.sha256(b).hexdigest()


def templates(seed):
    r = random.Random(seed * 7919)
    sizes = [4096, 4096 * 3, 20000, 65536, 100003, 262144]
    return [r.randbytes(s) if hasattr(r, "randbytes") else bytes(r.getrandbits(8) for _ in range(s)) for s in sizes]


def write_all(path, data, mode=None):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, mode or 0o644)
    try:
        os.write(fd, data)
    finally:
        os.close(fd)


def worker(wi, paths, tpl, deadline, seed, out, stats):
    r = random.Random(seed * 1000003 + wi)
    oplog = open(out + ".ops", "w", buffering=1)

    def note(*a):
        oplog.write("%.3f %s\n" % (time.time(), " ".join(str(x) for x in a)))
    model = {}
    for p in paths:
        model[p] = {"data": open(p, "rb").read(), "mode": os.stat(p).st_mode & 0o7777}
    ops = ["template"] * 4 + ["save"] * 2 + ["held"] * 4 + ["same"] * 2 + ["mmap"] * 2 + ["trunc"] + ["chmod"] + ["link"] + ["sleep"] * 2
    while time.time() < deadline:
        p = r.choice(paths)
        m = model[p]
        op = r.choice(ops)
        stats[op] = stats.get(op, 0) + 1
        note("begin", op, p)
        hold = r.random() * 1.2
        if op == "template":
            d = r.choice(tpl)
            # Through the existing inode, as a build tool rewriting an output would.
            write_all(p, d)
            m["data"] = d
        elif op == "save":
            d = r.choice(tpl) if r.random() < 0.7 else r.randbytes(r.randint(4096, 50000))
            tmp = p + ".tmp~"
            write_all(tmp, d, m["mode"])
            os.chmod(tmp, m["mode"])
            os.rename(tmp, p)
            m["data"] = d
        elif op == "held":
            kind = r.choice(["rw", "w", "a", "t"])
            fl = {"rw": os.O_RDWR, "w": os.O_WRONLY, "a": os.O_WRONLY | os.O_APPEND, "t": os.O_WRONLY | os.O_TRUNC}[kind]
            fd = os.open(p, fl)
            note("opened", kind, os.fstat(fd).st_ino)
            d = bytearray(m["data"]) if kind != "t" else bytearray()
            time.sleep(hold)
            chunk = r.randbytes(r.randint(1, 3000))
            if kind == "a":
                os.write(fd, chunk)
                d += chunk
            elif kind == "t":
                os.write(fd, chunk)
                d = bytearray(chunk)
            else:
                off = r.randint(0, max(0, len(d) - 1))
                os.pwrite(fd, chunk, off)
                if off + len(chunk) > len(d):
                    d += b"\0" * (off + len(chunk) - len(d))
                d[off:off + len(chunk)] = chunk
            os.close(fd)
            m["data"] = bytes(d)
        elif op == "same":
            if not m["data"]:
                continue
            fd = os.open(p, os.O_RDWR)
            st = os.fstat(fd)
            note("opened same", st.st_ino)
            time.sleep(hold)
            off = r.randrange(len(m["data"]))
            b = bytes([m["data"][off] ^ 0x5A])
            os.pwrite(fd, b, off)
            os.utime(fd, ns=(st.st_atime_ns, st.st_mtime_ns))
            os.close(fd)
            d = bytearray(m["data"])
            d[off] = b[0]
            m["data"] = bytes(d)
        elif op == "mmap":
            n = len(m["data"])
            if n == 0:
                continue
            fd = os.open(p, os.O_RDWR)
            note("mapped", os.fstat(fd).st_ino)
            a = libc.mmap(None, n, 3, 1, fd, 0)  # PROT_READ|PROT_WRITE, MAP_SHARED
            os.close(fd)
            if a in (None, ctypes.c_void_p(-1).value):
                raise OSError(ctypes.get_errno(), "mmap")
            time.sleep(hold)
            off = r.randrange(n)
            chunk = r.randbytes(min(r.randint(1, 2000), n - off))
            ctypes.memmove(a + off, chunk, len(chunk))
            libc.msync(a, n, 0x10)
            libc.munmap(a, n)
            d = bytearray(m["data"])
            d[off:off + len(chunk)] = chunk
            m["data"] = bytes(d)
        elif op == "trunc":
            n = r.randint(0, len(m["data"]))
            os.truncate(p, n)
            m["data"] = m["data"][:n]
        elif op == "chmod":
            mode = r.choice(MODES)
            os.chmod(p, mode)
            m["mode"] = mode
        elif op == "link":
            l = p + ".lnk"
            os.link(p, l)
            time.sleep(hold)
            os.unlink(l)
        else:
            time.sleep(r.random() * 0.3)
        note("end", op, p, len(m["data"]), sha(m["data"])[:12])
    res = {p: {"sha": sha(v["data"]), "size": len(v["data"]), "mode": v["mode"]} for p, v in model.items()}
    json.dump({"paths": res, "stats": stats}, open(out, "w"))


def run(root, wss, nw, secs, seed, out):
    tpl = templates(seed)
    r = random.Random(seed)
    paths = []
    for ws in wss:
        d = os.path.join(root, ws, "stress")
        os.makedirs(d, exist_ok=True)
        for i in range(SLOTS):
            p = os.path.join(d, "f%02d.bin" % i)
            write_all(p, tpl[i % len(tpl)] if r.random() < 0.9 else r.choice(tpl))
            paths.append(p)
    # Let the first ones become quiet and be deduplicated while the workers start.
    time.sleep(1.0)
    deadline = time.time() + secs
    pids = []
    for wi in range(nw):
        mine = [p for i, p in enumerate(paths) if i % nw == wi]
        pid = os.fork()
        if pid == 0:
            code = 0
            try:
                worker(wi, mine, tpl, deadline, seed, "%s.w%d" % (out, wi), {})
            except Exception as e:
                import traceback
                traceback.print_exc()
                code = 1
            os._exit(code)
        pids.append(pid)
    bad = 0
    for pid in pids:
        _, st = os.waitpid(pid, 0)
        bad += st != 0
    allp, stats = {}, {}
    for wi in range(nw):
        d = json.load(open("%s.w%d" % (out, wi)))
        allp.update(d["paths"])
        for k, v in d["stats"].items():
            stats[k] = stats.get(k, 0) + v
        os.unlink("%s.w%d" % (out, wi))
        os.rename("%s.w%d.ops" % (out, wi), "%s.ops%d" % (out, wi))
    json.dump({"paths": allp, "stats": stats, "dirs": sorted({os.path.dirname(p) for p in paths}), "workers_failed": bad}, open(out, "w"))
    print("stress: %d paths, %d workers, %d s, seed %d; operations %s" % (len(paths), nw, secs, seed, json.dumps(stats, sort_keys=True)))
    return 1 if bad else 0


def verify(out):
    d = json.load(open(out))
    bad = []
    for p, want in sorted(d["paths"].items()):
        try:
            b = open(p, "rb").read()
            mode = os.stat(p).st_mode & 0o7777
        except OSError as e:
            bad.append("%s: %s" % (p, e))
            continue
        if sha(b) != want["sha"] or mode != want["mode"]:
            bad.append("%s: size %d mode %o, want size %d mode %o%s" % (p, len(b), mode, want["size"], want["mode"], "" if sha(b) == want["sha"] else " (content differs)"))
    for dd in d["dirs"]:
        for n in os.listdir(dd):
            p = os.path.join(dd, n)
            if p not in d["paths"]:
                bad.append("unexpected file %s" % p)
    if d.get("workers_failed"):
        bad.append("%d workers failed" % d["workers_failed"])
    for b in bad:
        print("MISMATCH " + b)
    print("verify: %d paths, %d mismatches" % (len(d["paths"]), len(bad)))
    return 1 if bad else 0


if __name__ == "__main__":
    a = sys.argv[1:]
    if a[0] == "run":
        sys.exit(run(a[1], a[2].split(","), int(a[3]), float(a[4]), int(a[5]), a[6]))
    else:
        sys.exit(verify(a[1]))
