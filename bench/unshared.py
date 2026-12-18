#!/usr/bin/env python3
"""What in the workspaces is stored only once on disk, by category (APFS, macOS).

    unshared.py CHECKOUT HOME

A file "shares" when its physical extent list (fcntl F_LOG2PHYS_EXT) equals that of some other file
in the checkout, the bases, the warm builds or the workspaces (a clone, or a deduplicated copy).
Reports, for the workspaces only, the bytes in files that share nothing, by category, and how many
of those bytes are identical by content to some other file (a duplicate dedup left: which category
says why) versus unique content.
"""
import collections, fcntl, hashlib, os, struct, sys

F_LOG2PHYS_EXT, FMT = 65, "=Iqq"


def extents(p, size):
    if size == 0:
        return ()
    out, off = [], 0
    try:
        fd = os.open(p, os.O_RDONLY | os.O_NOFOLLOW)
    except OSError:
        return None
    try:
        while off < size and len(out) < 4096:
            r = fcntl.fcntl(fd, F_LOG2PHYS_EXT, struct.pack(FMT, 0, size - off, off))
            _, n, dev = struct.unpack(FMT, r)
            if n <= 0:
                return None
            out.append((dev, n))
            off += n
    except OSError:
        return None
    finally:
        os.close(fd)
    return tuple(out)


def walk(root):
    for d, dirs, files in os.walk(root):
        dirs[:] = [x for x in dirs if x not in (".jj", ".git")]
        for f in files:
            p = os.path.join(d, f)
            try:
                st = os.lstat(p)
            except OSError:
                continue
            if st.st_mode & 0o170000 == 0o100000:
                yield p, st


def category(rel, st):
    parts = rel.split("/")
    if st.st_size < 4096:
        return "files < 4 KiB (below the dedup minimum; a block each at most)"
    if st.st_nlink > 1:
        return "hard-linked (cargo links binaries and build scripts; dedup never replaces those)"
    if "incremental" in parts:
        return "incremental cache of workspace crates"
    if "build" in parts and len(parts) > parts.index("build") + 1:
        pkg = parts[parts.index("build") + 1]
        return "workspace crate (incremental, edited) outputs" if pkg in WS_CRATES else "dependency units (registry/git)"
    if parts[0] == "target":
        return "other target/ files (binaries, deps/, .fingerprint)"
    return "sources and other files"


WS_CRATES = set()


def main():
    checkout, home = sys.argv[1], sys.argv[2]
    WS_CRATES.update(os.environ.get("WS_CRATES", "aivs").split(","))
    roots = [("checkout", checkout)]
    bases = os.path.join(home, "bases")
    if os.path.isdir(bases):
        roots += [("base", os.path.join(bases, b)) for b in sorted(os.listdir(bases)) if os.path.isdir(os.path.join(bases, b))]
    wsdir = os.path.join(home, "workspaces")
    ws = [os.path.join(wsdir, w) for w in sorted(os.listdir(wsdir)) if not w.startswith(".") and os.path.isdir(os.path.join(wsdir, w))]
    roots += [("workspace", w) for w in ws]
    count = collections.Counter()
    files = []
    seen = set()
    for kind, r in roots:
        for p, st in walk(r):
            if kind == "checkout" and p.startswith(home):
                continue
            key = (st.st_dev, st.st_ino)
            e = extents(p, st.st_size)
            if key not in seen:
                seen.add(key)
                if e:
                    count[e] += 1
            files.append((kind, r, p, st, e))
    total = collections.Counter()
    uniq = collections.Counter()
    dup_content = collections.Counter()
    by_hash = collections.defaultdict(list)
    logical = 0
    done = set()
    for kind, r, p, st, e in files:
        if kind != "workspace" or (st.st_dev, st.st_ino) in done:
            continue
        done.add((st.st_dev, st.st_ino))
        logical += st.st_size
        if e and count[e] > 1:
            continue
        c = category(os.path.relpath(p, r), st)
        uniq[c] += st.st_size
        total["unshared"] += st.st_size
        if st.st_size >= 4096:
            by_hash[(st.st_size, hashlib.sha256(open(p, "rb").read()).hexdigest())].append(c)
    # identical copies among the unshared workspace files: duplicates dedup left (category says why)
    for (size, h), cats in by_hash.items():
        if len(cats) > 1:
            for c in cats[1:]:
                dup_content[c] += size
    M = 1 << 20
    print("workspaces: %d, logical size %.0f MiB, in files sharing no blocks with anything: %.0f MiB" % (len(ws), logical / M, total["unshared"] / M))
    for c, b in uniq.most_common():
        print("  %8.1f MiB  %s%s" % (b / M, c, ("  (identical copies among them: %.1f MiB)" % (dup_content[c] / M)) if dup_content[c] else ""))


if __name__ == "__main__":
    main()
