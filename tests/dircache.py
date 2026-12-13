#!/usr/bin/env python3
"""Kernel caching of directory listings and failed lookups: every change is visible at once.

usage: tests/dircache.py <workdir>      (run via tests/dircache.sh)

For each daemon `--dir-cache` mode (perws: cached listings of per-workspace directories, pid mode
allowed; full: no OPENDIR, the kernel caches every listing, pid mode refused) and each access path
that may make a change (per-workspace `<mnt>/<ws>/…`, the pid-mode stable path `<mnt>/ws/…`, ns
mode's bind mount at `<mnt>/ws/…`): create, write, mkdir, symlink, hard link, rename (also
directories), unlink and rmdir, and after *each* step list the directory and look the names up
through every path of that workspace, from separate long-lived processes (their kernel caches are
warm: every listing/lookup is done before and after the change). The listing must be exactly the
model's. Also: names that differ in type between two workspaces (a directory here, a file there)
seen through each workspace's paths; a failed lookup (cached negative entry) followed by a create
through another path; a directory of 600 entries (listed in several chunks) with entries added and
removed; the mount root's listing after a workspace is added/removed.
Exit code = number of failures.
"""
import json, os, subprocess, sys, time

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AIVS = os.environ.get("AIVS_BIN", os.path.join(HERE, "target/release/aivs"))
AIVS_NS = os.environ.get("AIVS_NS_BIN", os.path.expanduser("~/.local/bin/aivs"))
W = os.path.abspath(sys.argv[1])
HOME = os.path.join(W, "home")
M = os.path.join(W, "mnt")
ENV = dict(os.environ, AIVS_HOME=HOME)
FAILS, RESULTS = [], []


def log(s):
    print(s, flush=True)


def check(name, cond, detail=""):
    RESULTS.append((name, bool(cond)))
    log(f"  {'ok  ' if cond else 'FAIL'} {name}" + ("" if cond else f" {detail}"))
    if not cond:
        FAILS.append(name)


AGENT = r'''
import json, os, sys
ns = {"os": os}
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
    def __init__(self, ws, kind):
        self.ws, self.kind = ws, kind
        cmd = [sys.executable, "-u", "-c", AGENT]
        if kind == "ns":
            cmd = [AIVS_NS, "aivs", "run", ws, "--mnt", M, "--mode", "ns", "--no-cd", "--"] + cmd
        elif kind == "stable":
            cmd = [AIVS, "aivs", "run", ws, "--mnt", M, "--mode", "pid", "--no-cd", "--"] + cmd
        self.p = subprocess.Popen(cmd, env=dict(ENV, AIVS_WORKSPACE=ws), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, text=True)

    def do(self, code):
        self.p.stdin.write(json.dumps({"code": code}) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        if not line:
            raise RuntimeError(f"agent {self.kind}/{self.ws} died: {self.p.stderr.read()[-400:]}")
        out = json.loads(line)
        if not out["ok"]:
            raise RuntimeError(out["err"])
        return out["r"]

    def close(self):
        try:
            self.p.stdin.close()
        except Exception:
            pass
        self.p.wait()

    def root(self):
        return f"{M}/{self.ws}" if self.kind == "perws" else f"{M}/ws"


def start(mode):
    os.makedirs(M, exist_ok=True)
    d = subprocess.Popen([AIVS, "aivs", "mount", M, "--foreground", "--dir-cache", mode],
                         env=ENV, stdout=open(os.path.join(W, f"daemon-{mode}.log"), "a"), stderr=subprocess.STDOUT)
    for _ in range(200):
        if os.path.ismount(M):
            break
        time.sleep(0.05)
    return d


def stop(d):
    subprocess.run(["fusermount3", "-u", M])
    d.wait()


def view(a, rel):
    """(sorted listing, {name: kind}) of directory `rel` as agent `a` sees it."""
    return a.do(f"""
p = {a.root()!r} + "/" + {rel!r}
names = sorted(os.listdir(p))
kinds = {{}}
for n in names:
    q = p + "/" + n
    kinds[n] = "l" if os.path.islink(q) else "d" if os.path.isdir(q) else "f"
r = [names, kinds]
""")


def lookup(a, rel):
    return a.do(f"r = os.path.lexists({a.root()!r} + '/' + {rel!r})")


def run_mode(mode, kinds):
    log(f"== --dir-cache {mode}: paths {kinds}")
    d = start(mode)
    try:
        for w in ("w1", "w2"):
            subprocess.run([AIVS, "aivs", "new", w, "--mnt", M, "--base", "b"], env=ENV, check=True, capture_output=True)
        agents = {(w, k): Agent(w, k) for w in ("w1", "w2") for k in kinds}
        if mode == "full":
            a = Agent("w1", "stable")
            try:
                a.do("r = 1")
                check("full: pid mode is refused", False, "pid agent started")
            except RuntimeError as e:
                check("full: pid mode is refused with a clear message", "pid mode is unavailable" in str(e), str(e)[-300:])
            a.close()

        def views_ok(ws, rel, model, step):
            bad = []
            for k in kinds:
                names, kk = view(agents[(ws, k)], rel)
                if names != sorted(model) or kk != model:
                    bad.append(f"{k}: {names} {kk} != {sorted(model)} {model}")
                for n in ("new-x", "gone-y"):
                    if lookup(agents[(ws, k)], f"{rel}/{n}") != (n in model):
                        bad.append(f"{k}: lookup {n} wrong")
            check(f"{mode}/{ws}: {step}", not bad, "; ".join(bad))

        for maker in kinds:
            a = agents[("w1", maker)]
            rel = f"dir-{maker}"
            a.do(f"os.makedirs({a.root()!r} + '/' + {rel!r}, exist_ok=True)")
            base = {}
            for i in range(3):
                a.do(f"open({a.root()!r} + '/{rel}/f{i}', 'w').write('x')")
                base[f"f{i}"] = "f"
            views_ok("w1", rel, base, f"via {maker}: initial (warms every cache)")
            m = dict(base)
            steps = [
                ("create new-x", "open(P + '/new-x', 'w').write('1')", {"new-x": "f"}, []),
                ("unlink new-x", "os.unlink(P + '/new-x')", {}, ["new-x"]),
                ("mkdir new-x", "os.mkdir(P + '/new-x')", {"new-x": "d"}, []),
                ("rmdir new-x", "os.rmdir(P + '/new-x')", {}, ["new-x"]),
                ("symlink new-x", "os.symlink('f0', P + '/new-x')", {"new-x": "l"}, []),
                ("rename new-x -> gone-y", "os.rename(P + '/new-x', P + '/gone-y')", {"gone-y": "l"}, ["new-x"]),
                ("unlink gone-y", "os.unlink(P + '/gone-y')", {}, ["gone-y"]),
                ("hard link f0 -> new-x", "os.link(P + '/f0', P + '/new-x')", {"new-x": "f"}, []),
                ("rename f1 over new-x", "os.rename(P + '/f1', P + '/new-x')", {"new-x": "f"}, ["f1"]),
                ("mkdir d + rename to gone-y", "os.mkdir(P + '/d'); open(P + '/d/in', 'w').write('1'); os.rename(P + '/d', P + '/gone-y')", {"gone-y": "d"}, ["new-x"] if False else []),
                ("rename dir gone-y -> new-x (replacing the file)", "os.unlink(P + '/new-x'); os.rename(P + '/gone-y', P + '/new-x')", {"new-x": "d"}, ["gone-y"]),
            ]
            for name, code, add, rm in steps:
                a.do(f"P = {a.root()!r} + '/' + {rel!r}; " + code)
                for n in rm:
                    m.pop(n, None)
                m.update(add)
                views_ok("w1", rel, m, f"via {maker}: {name}")
            # contents of the renamed directory, listed through every path
            views_ok("w1", f"{rel}/new-x", {"in": "f"}, f"via {maker}: renamed directory's own listing")
            # w2 never saw any of it
            for k in kinds:
                check(f"{mode}/w2 via {k}: {rel} absent (made in w1 via {maker})", lookup(agents[("w2", k)], rel) is False)

        # same name, different type in w1 and w2; each workspace's paths see their own
        for k in kinds:
            ag1, ag2 = agents[("w1", k)], agents[("w2", k)]
        a1, a2 = agents[("w1", kinds[0])], agents[("w2", kinds[-1])]
        a1.do(f"os.mkdir({a1.root()!r} + '/same'); open({a1.root()!r} + '/same/inner', 'w').write('1')")
        a2.do(f"open({a2.root()!r} + '/same', 'w').write('file')")
        bad = []
        for k in kinds:
            if view(agents[("w1", k)], ".")[1].get("same") != "d":
                bad.append(f"w1/{k}")
            if view(agents[("w2", k)], ".")[1].get("same") != "f":
                bad.append(f"w2/{k}")
        check(f"{mode}: 'same' is a directory in w1 and a file in w2, through every path", not bad, str(bad))
        a1.do(f"os.unlink({a1.root()!r} + '/same/inner'); os.rmdir({a1.root()!r} + '/same')")
        a2.do(f"os.unlink({a2.root()!r} + '/same'); os.mkdir({a2.root()!r} + '/same')")
        bad = []
        for k in kinds:
            if "same" in view(agents[("w1", k)], ".")[0]:
                bad.append(f"w1/{k}")
            if view(agents[("w2", k)], ".")[1].get("same") != "d":
                bad.append(f"w2/{k}")
        check(f"{mode}: types swapped (w1: gone, w2: directory), through every path", not bad, str(bad))

        # negative entries: a failed lookup through one path, then a create through another
        for k1 in kinds:
            for k2 in kinds:
                n = f"neg-{k1}-{k2}"
                r1 = lookup(agents[("w1", k1)], n)
                agents[("w1", k2)].do(f"open({agents[('w1', k2)].root()!r} + '/{n}', 'w').write('1')")
                r2 = lookup(agents[("w1", k1)], n)
                check(f"{mode}: missing via {k1}, created via {k2}, then found via {k1}", r1 is False and r2 is True)

        # a big directory (several readdir chunks)
        a = agents[("w1", kinds[0])]
        a.do(f"P = {a.root()!r} + '/big'; os.mkdir(P)\nfor i in range(600): open(P + '/file-with-a-longish-name-%04d' % i, 'w').close()")
        big = {f"file-with-a-longish-name-{i:04d}": "f" for i in range(600)}
        views_ok("w1", "big", big, "600-entry directory")
        last = agents[("w1", kinds[-1])]
        last.do(f"P = {last.root()!r} + '/big'; os.unlink(P + '/file-with-a-longish-name-0300'); open(P + '/new-x', 'w').close()")
        big.pop("file-with-a-longish-name-0300"); big["new-x"] = "f"
        views_ok("w1", "big", big, f"600-entry directory after a change via {kinds[-1]}")

        # mount root listing
        root0 = sorted(os.listdir(M))
        subprocess.run([AIVS, "aivs", "new", "w3", "--mnt", M, "--base", "b"], env=ENV, check=True, capture_output=True)
        root1 = sorted(os.listdir(M))
        subprocess.run([AIVS, "aivs", "rm", "w3", "--mnt", M], env=ENV, check=True, capture_output=True)
        root2 = sorted(os.listdir(M))
        check(f"{mode}: <mnt> listing follows workspace add/remove", "w3" not in root0 and "w3" in root1 and root2 == root0, f"{root0} {root1} {root2}")
        for a in agents.values():
            a.close()
        r = subprocess.run([AIVS, "aivs", "verify", "--mnt", M], env=ENV, capture_output=True, text=True)
        check(f"{mode}: aivs verify", "INVARIANT OK" in r.stdout, r.stdout[-400:])
        for w in ("w1", "w2"):
            subprocess.run([AIVS, "aivs", "rm", w, "--mnt", M], env=ENV, check=True, capture_output=True)
    finally:
        stop(d)


def main():
    src = os.path.join(W, "src")
    os.makedirs(os.path.join(src, "sub"), exist_ok=True)
    open(os.path.join(src, "sub", "a.txt"), "w").write("a\n")
    subprocess.run([AIVS, "aivs", "import", "b", src], env=ENV, check=True, capture_output=True)
    ns_ok = os.path.exists(AIVS_NS)
    d = start("perws")
    subprocess.run([AIVS, "aivs", "new", "probe", "--mnt", M, "--base", "b"], env=ENV, check=True, capture_output=True)
    if ns_ok:
        ns_ok = subprocess.run([AIVS_NS, "aivs", "run", "probe", "--mnt", M, "--mode", "ns", "--", "true"], env=ENV,
                               capture_output=True).returncode == 0
    subprocess.run([AIVS, "aivs", "rm", "probe", "--mnt", M], env=ENV, capture_output=True)
    stop(d)
    if not ns_ok:
        log("!! namespace mode unavailable: ns path NOT tested")
        if os.environ.get("AIVS_REQUIRE_NS"):
            check("namespace mode available", False)
    ns = ["ns"] if ns_ok else []
    run_mode("perws", ["perws", "stable"] + ns)
    run_mode("full", ["perws"] + ns)
    run_mode("off", ["perws", "stable"] + ns)
    n = len(RESULTS)
    log(f"\nRESULT: {n - len(FAILS)}/{n} checks passed")
    for f in FAILS:
        log(f"  failed: {f}")
    sys.exit(len(FAILS))


if __name__ == "__main__":
    main()
