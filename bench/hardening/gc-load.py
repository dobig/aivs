#!/usr/bin/env python3
"""gc under nonstop writes on a real store (item 1 on t3code/Rust).

usage: bench/hardening/gc-load.py <home> <mnt> <ws>... [--gcs N] [--threads T]
Writers (T per workspace) copy real source files of the workspace into new paths, overwrite, rename
and unlink them without pause; meanwhile N full gcs run back to back through the ctl socket and a
prober times `ls <mnt>` and `stat <mnt>/<ws>/README.md`. Prints gc durations, write rate, probe
latencies, then `aivs verify` (after the writers stop).
"""
import os, random, socket, subprocess, sys, threading, time

args = sys.argv[1:]
gcs = int(args[args.index("--gcs") + 1]) if "--gcs" in args else 30
threads = int(args[args.index("--threads") + 1]) if "--threads" in args else 2
pos = [a for i, a in enumerate(args) if not a.startswith("--") and (i == 0 or not args[i - 1].startswith("--"))]
HOME, MNT, WSS = pos[0], pos[1], pos[2:]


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


stop = threading.Event()
writes = [0]
errors = []


def sources(ws):
    out = []
    for root, dirs, files in os.walk(os.path.join(MNT, ws)):
        dirs[:] = [d for d in dirs if d not in ("node_modules", ".git", ".jj", "target", "dist")]
        out += [os.path.join(root, f) for f in files if not f.startswith(".")]
        if len(out) > 3000:
            break
    return out


def writer(ws, k):
    rnd = random.Random(f"{ws}{k}")
    src = sources(ws)
    d = os.path.join(MNT, ws, f"gcload-{k}")
    os.makedirs(d, exist_ok=True)
    i = 0
    while not stop.is_set():
        try:
            data = open(rnd.choice(src), "rb").read()
            p = os.path.join(d, f"f{i % 50}")
            with open(p, "wb") as f:
                f.write(data + str(i).encode() * rnd.randint(0, 3))
            if i % 3 == 0:
                os.rename(p, p + ".r")
            if i % 5 == 0:
                for q in (p, p + ".r"):
                    if os.path.exists(q):
                        os.unlink(q)
            writes[0] += 1
            i += 1
        except Exception as e:
            errors.append(repr(e))


lat = {"ls": [], "stat": []}


def prober():
    while not stop.is_set():
        t = time.perf_counter()
        os.listdir(MNT)
        lat["ls"].append((time.perf_counter() - t) * 1000)
        t = time.perf_counter()
        os.stat(os.path.join(MNT, WSS[0], "README.md"))
        lat["stat"].append((time.perf_counter() - t) * 1000)
        time.sleep(0.01)


ths = [threading.Thread(target=writer, args=(w, k)) for w in WSS for k in range(threads)]
ths.append(threading.Thread(target=prober))
for t in ths:
    t.start()
time.sleep(2)
w0, t0 = writes[0], time.time()
durs, touched, removed = [], [], []
for _ in range(gcs):
    t = time.perf_counter()
    r = ctl("gc 0")
    durs.append((time.perf_counter() - t) * 1000)
    if not r.startswith("ok"):
        print("gc failed:", r)
    else:
        import json
        j = json.loads(r[3:])
        touched.append(j.get("touched_during_gc", 0))
        removed.append(j.get("objects", 0))
rate = (writes[0] - w0) / (time.time() - t0)
stop.set()
for t in ths:
    t.join()


def q(v, p):
    v = sorted(v)
    return v[min(len(v) - 1, int(len(v) * p))]


print(f"workspaces {WSS} x {threads} writers: {rate:.0f} file ops/s during gc, errors {len(errors)}")
print(f"{gcs} full gcs (incl. flush): median {q(durs, .5):.0f} ms, max {max(durs):.0f} ms; "
      f"objects removed per gc median {q(removed, .5)}, touched during gc median {q(touched, .5)}")
for k, v in lat.items():
    print(f"{k} latency ms: median {q(v, .5):.2f}, p99 {q(v, .99):.2f}, max {max(v):.2f} ({len(v)} samples)")
for w in WSS:
    for k in range(threads):
        subprocess.run(["rm", "-rf", os.path.join(MNT, w, f"gcload-{k}")])
ctl("gc 0")
p = subprocess.run([os.path.expanduser("~/.local/bin/aivs"), "aivs", "verify", "--home", HOME, "--mnt", MNT],
                   capture_output=True, text=True)
print("verify:", "OK" if p.returncode == 0 else "FAILED", (p.stdout + p.stderr).strip().splitlines()[-1:])
