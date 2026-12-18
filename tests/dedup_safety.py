#!/usr/bin/env python3
"""Helpers for tests/reflink-dedup-safety.sh: processes that hold a file the way a writer or reader
would, opened inside a replacement's window and used only later.

    dedup_safety.py hold MODE PATH DIR
        Open PATH as MODE, create DIR/ready, wait for DIR/go, act, create DIR/done, then wait for
        DIR/exit (at most 120 s) and exit. MODE:
          r       read only; the bytes read go to DIR/read.out
          rw      O_RDWR; write b"WRITTEN" at offset 0
          w       O_WRONLY; write b"WRITTEN" at offset 0
          a       O_WRONLY|O_APPEND; append b"APPENDED"
          t       O_WRONLY|O_TRUNC (truncates at open); write b"TRUNC"
          same    O_RDWR; overwrite byte 100 (same size), then restore atime/mtime (futimens)
          mmap    shared writable mapping (the fd is closed at once); write b"MMAPPED" at 0, msync
          mmapr   shared read-only mapping; the bytes go to DIR/read.out
          chmod   O_RDONLY; fchmod 0640
          xattr   O_RDONLY; fsetxattr user.aivs.safety = b"set-by-holder"
          flags   O_RDONLY; fchflags UF_NODUMP
          acl     O_RDONLY; acl_set_fd_np "everyone deny write"
    dedup_safety.py expect MODE ORIG OUT     the content the holder's action gives, from ORIG
    dedup_safety.py now                      (writes nothing)
"""
import ctypes, ctypes.util, os, sys, time

libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)


def wait_for(p, t=120):
    end = time.time() + t
    while not os.path.exists(p) and time.time() < end:
        time.sleep(0.005)


def touch(p):
    with open(p + ".tmp", "w") as f:
        f.write(str(os.getpid()))
    os.rename(p + ".tmp", p)


def hold(mode, path, d):
    flags = {
        "r": os.O_RDONLY, "rw": os.O_RDWR, "w": os.O_WRONLY, "a": os.O_WRONLY | os.O_APPEND,
        "t": os.O_WRONLY | os.O_TRUNC, "same": os.O_RDWR, "mmap": os.O_RDWR, "mmapr": os.O_RDONLY,
        "chmod": os.O_RDONLY, "xattr": os.O_RDONLY, "flags": os.O_RDONLY, "acl": os.O_RDONLY,
    }[mode]
    fd = os.open(path, flags)
    st = os.fstat(fd)
    m = None
    if mode in ("mmap", "mmapr"):
        # Raw mmap(2): Python's mmap module would keep a dup of the fd. Only the mapping holds it.
        libc.mmap.restype = ctypes.c_void_p
        libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
        libc.msync.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]
        prot = 1 | (2 if mode == "mmap" else 0)  # PROT_READ | PROT_WRITE
        m = libc.mmap(None, st.st_size, prot, 1, fd, 0)  # MAP_SHARED
        if m in (None, ctypes.c_void_p(-1).value):
            raise OSError(ctypes.get_errno(), "mmap")
        os.close(fd)
        fd = -1
    touch(os.path.join(d, "ready"))
    wait_for(os.path.join(d, "go"))
    if mode == "r":
        out = b""
        while True:
            b = os.pread(fd, 1 << 20, len(out))
            if not b:
                break
            out += b
        open(os.path.join(d, "read.out"), "wb").write(out)
    elif mode in ("rw", "w"):
        os.pwrite(fd, b"WRITTEN", 0)
    elif mode == "a":
        os.write(fd, b"APPENDED")
    elif mode == "t":
        os.write(fd, b"TRUNC")
    elif mode == "same":
        b = os.pread(fd, 1, 100)
        os.pwrite(fd, bytes([b[0] ^ 0xFF]), 100)
        os.utime(fd, ns=(st.st_atime_ns, st.st_mtime_ns))
    elif mode == "mmap":
        ctypes.memmove(m, b"MMAPPED", 7)
        libc.msync(m, st.st_size, 0x10)  # MS_SYNC
    elif mode == "mmapr":
        open(os.path.join(d, "read.out"), "wb").write(ctypes.string_at(m, st.st_size))
    elif mode == "chmod":
        os.fchmod(fd, 0o640)
    elif mode == "xattr":
        v = b"set-by-holder"
        if libc.fsetxattr(fd, b"user.aivs.safety", v, len(v), 0, 0) != 0:
            raise OSError(ctypes.get_errno(), "fsetxattr")
    elif mode == "flags":
        UF_NODUMP = 0x1
        if libc.fchflags(fd, st.st_flags | UF_NODUMP) != 0:
            raise OSError(ctypes.get_errno(), "fchflags")
    elif mode == "acl":
        libc.acl_from_text.restype = ctypes.c_void_p
        libc.acl_set_fd_np.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_int]
        a = libc.acl_from_text(b"!#acl 1\ngroup:ABCDEFAB-CDEF-ABCD-EFAB-CDEF0000000C:everyone:12:deny:write\n")
        if not a or libc.acl_set_fd_np(fd, ctypes.c_void_p(a), 0x100) != 0:
            raise OSError(ctypes.get_errno(), "acl_set_fd_np")
    touch(os.path.join(d, "done"))
    wait_for(os.path.join(d, "exit"))


def expect(mode, orig, out):
    b = bytearray(open(orig, "rb").read())
    if mode in ("rw", "w"):
        b[0:7] = b"WRITTEN"
    elif mode == "a":
        b += b"APPENDED"
    elif mode == "t":
        b = bytearray(b"TRUNC")
    elif mode == "same":
        b[100] ^= 0xFF
    elif mode == "mmap":
        b[0:7] = b"MMAPPED"
    open(out, "wb").write(bytes(b))


if __name__ == "__main__":
    a = sys.argv[1:]
    if a[0] == "hold":
        hold(a[1], a[2], a[3])
    elif a[0] == "expect":
        expect(a[1], a[2], a[3])
