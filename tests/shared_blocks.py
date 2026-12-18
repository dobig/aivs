#!/usr/bin/env python3
"""Do identical files share their blocks? (APFS, macOS; independent of aivs' own dedup code.)

    shared_blocks.py [--min-size N] [--json] ROOT...

Walks every ROOT (never entering .jj or .git, not following symlinks), groups regular files of at
least --min-size bytes by size and SHA-256, and reads each file's physical extents with
fcntl(F_LOG2PHYS_EXT). A group of identical files is "shared" when every file that has a single
link lies in one extent cluster (files with several hard links can't be replaced by a clone, so
they only have to be in the cluster the others share, if any). Prints one line per unshared group
and a summary; exits 1 if any group is unshared.
"""
import fcntl, hashlib, json, os, struct, sys

F_LOG2PHYS_EXT = 65
FMT = "=Iqq"  # struct log2phys, #pragma pack(4): flags, contigbytes, devoffset


def extents(path, size):
    out, off = [], 0
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    try:
        while off < size and len(out) < 4096:
            buf = struct.pack(FMT, 0, size - off, off)
            r = fcntl.fcntl(fd, F_LOG2PHYS_EXT, buf)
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


def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def main():
    args = sys.argv[1:]
    min_size, as_json = 4096, False
    roots = []
    while args:
        a = args.pop(0)
        if a == "--min-size":
            min_size = int(args.pop(0))
        elif a == "--json":
            as_json = True
        else:
            roots.append(a)
    seen, by_size = set(), {}
    for root in roots:
        for d, dirs, files in os.walk(root):
            dirs[:] = [x for x in dirs if x not in (".jj", ".git")]
            for f in files:
                p = os.path.join(d, f)
                try:
                    st = os.lstat(p)
                except OSError:
                    continue
                if not (st.st_mode & 0o170000 == 0o100000) or st.st_size < min_size or p in seen:
                    continue
                seen.add(p)
                by_size.setdefault(st.st_size, []).append((p, st.st_nlink))
    groups = shared = 0
    unshared = []
    for size, fs in by_size.items():
        if len(fs) < 2:
            continue
        by_hash = {}
        for p, nl in fs:
            by_hash.setdefault(sha(p), []).append((p, nl))
        for h, members in by_hash.items():
            if len(members) < 2:
                continue
            groups += 1
            ext = {p: extents(p, size) for p, _ in members}
            single = [p for p, nl in members if nl == 1]
            clusters = {ext[p] for p in single}
            if None not in clusters and len(clusters) <= 1:
                shared += 1
            else:
                unshared.append({"size": size, "files": sorted(p for p, _ in members), "clusters": len(clusters)})
    wasted = sum(g["size"] * (g["clusters"] - 1) for g in unshared)
    if as_json:
        print(json.dumps({"groups": groups, "shared": shared, "unshared": unshared, "wasted_bytes": wasted}))
    else:
        for g in unshared:
            print("UNSHARED %d bytes x%d (%d clusters): %s" % (g["size"], len(g["files"]), g["clusters"], " ".join(g["files"])))
        print("identical-file groups: %d, sharing blocks: %d, not sharing: %d (%d bytes stored more than once)" % (groups, shared, len(unshared), wasted))
    sys.exit(1 if unshared else 0)


if __name__ == "__main__":
    main()
