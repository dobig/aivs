#!/usr/bin/env python3
"""Offline breakdown of an aivs store: per-workspace exclusive blobs by file type.

usage: analyze.py <AIVS_HOME>
Reads bases/*.json and ws/*.json (run after `aivs du --mnt` / unmount so the JSON is flushed),
walks every workspace tree, and reports for each workspace the blobs referenced by it alone
(not by any base or other workspace), classified by path, with content bytes and allocated
bytes (st_blocks*512) of the blob files, plus the overlay JSON. Also: whole-store totals by class.
"""
import json, os, re, sys
from collections import defaultdict

OWN_START = 1 << 39
H = sys.argv[1]
OBJ = os.path.join(H, "store", "objects")


def alloc(h):
    try:
        st = os.stat(os.path.join(OBJ, h[:2], h[2:]))
        return st.st_size, st.st_blocks * 512
    except FileNotFoundError:
        return 0, 0


def classify(p):
    if "/incremental/" in p: return "incremental cache"
    if "/.fingerprint/" in p: return "fingerprint"
    if p.endswith(".d"): return "dep-info .d"
    if p.endswith(".rlib"): return "rlib"
    if p.endswith(".rmeta"): return "rmeta"
    if p.endswith(".so"): return "proc-macro .so"
    if p.endswith(".o"): return "object .o"
    if "/target/" in p or p.startswith("target/"):
        if "/build/" in p: return "build scripts + OUT_DIR"
        base = p.rsplit("/", 1)[-1]
        if "." not in base: return "binary (deps/ + uplifted)"
        return "target other"
    if p.startswith(".jj/") or "/.jj/" in p: return ".jj (ws)"
    return "source/other"


bases = {}
for f in os.listdir(os.path.join(H, "bases")):
    if f.endswith(".json"):
        d = json.load(open(os.path.join(H, "bases", f)))
        bases[d["name"]] = d


def walk_base(b, i, path, out):
    n = b["nodes"][i]
    if n["kind"] == 1 and n.get("hash"):
        out[n["hash"]].append(path)
    for c in n.get("children", []):
        walk_base(b, c, path + "/" + b["nodes"][c]["name"], out)


base_refs = defaultdict(list)
for b in bases.values():
    walk_base(b, 0, "", base_refs)

wss = {}
for f in sorted(os.listdir(os.path.join(H, "ws"))):
    if not f.endswith(".json"): continue
    d = json.load(open(os.path.join(H, "ws", f)))
    nodes = {int(k): v for k, v in d["nodes"]}
    b = bases.get(d.get("base"))
    refs = defaultdict(list)

    def walk(idx, path):
        if idx in nodes:
            n = nodes[idx]
            if n.get("blob"): refs[n["blob"]].append(path)
            for name, c in (n.get("dir") or {}).items():
                walk(c, path + "/" + name)
        elif idx < OWN_START and b is not None:
            bn = b["nodes"][idx]
            if bn["kind"] == 1 and bn.get("hash"): refs[bn["hash"]].append(path)
            for c in bn.get("children", []):
                walk(c, path + "/" + b["nodes"][c]["name"])
    walk(0, "")
    jsz = os.stat(os.path.join(H, "ws", f))
    wss[d["name"]] = (refs, len(nodes), jsz.st_size, jsz.st_blocks * 512)

owners = defaultdict(set)
for name, (refs, *_ ) in wss.items():
    for h in refs: owners[h].add(name)

GB = 1e9
for name, (refs, nnodes, jsize, jalloc) in wss.items():
    cls = defaultdict(lambda: [0, 0, 0])
    for h, paths in refs.items():
        if h in base_refs or len(owners[h]) > 1: continue
        sz, al = alloc(h)
        c = cls[classify(paths[0])]
        c[0] += 1; c[1] += sz; c[2] += al
    tot = [sum(v[i] for v in cls.values()) for i in range(3)]
    print(f"== {name}: overlay nodes {nnodes}, overlay JSON {jsize} B ({jalloc} B allocated)")
    print(f"   exclusive blobs {tot[0]}  content {tot[1]/1e6:.1f} MB  allocated {tot[2]/1e6:.1f} MB  (block rounding {(tot[2]-tot[1])/1e6:.2f} MB)")
    for k, v in sorted(cls.items(), key=lambda kv: -kv[1][2]):
        print(f"     {k:28s} {v[0]:6d} files  {v[1]/1e6:9.1f} MB content  {v[2]/1e6:9.1f} MB alloc")

# blobs shared by >=2 workspaces but not in a base
shared = [h for h, o in owners.items() if len(o) > 1 and h not in base_refs]
s = [alloc(h) for h in shared]
print(f"== blobs shared by >=2 workspaces, not in base: {len(shared)}  content {sum(x[0] for x in s)/1e6:.1f} MB  alloc {sum(x[1] for x in s)/1e6:.1f} MB")

# whole store by class (first path seen; base paths first)
allpaths = dict(base_refs)
for refs, *_ in wss.values():
    for h, p in refs.items(): allpaths.setdefault(h, p)
cls = defaultdict(lambda: [0, 0, 0]); seen = set(); orphan = [0, 0, 0]
for sub in os.listdir(OBJ):
    for f in os.listdir(os.path.join(OBJ, sub)):
        h = sub + f; seen.add(h)
        sz, al = alloc(h)
        c = cls[classify(allpaths[h][0])] if h in allpaths else orphan
        c[0] += 1; c[1] += sz; c[2] += al
print("== whole store by class (blobs, content MB, allocated MB)")
for k, v in sorted(cls.items(), key=lambda kv: -kv[1][2]):
    print(f"     {k:28s} {v[0]:6d}  {v[1]/1e6:9.1f}  {v[2]/1e6:9.1f}")
print(f"     {'unreferenced (garbage)':28s} {orphan[0]:6d}  {orphan[1]/1e6:9.1f}  {orphan[2]/1e6:9.1f}")
t = [sum(v[i] for v in cls.values()) + orphan[i] for i in range(3)]
print(f"     {'TOTAL':28s} {t[0]:6d}  {t[1]/1e6:9.1f}  {t[2]/1e6:9.1f}   block rounding {(t[2]-t[1])/1e6:.1f} MB")
