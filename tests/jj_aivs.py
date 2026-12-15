#!/usr/bin/env python3
"""jj commands inside aivs workspaces (tests/jj-aivs.sh runs this).

Uses the installed binary as `jj` (a symlink to ~/.local/bin/aivs, so the namespace mode works),
an isolated jj config (XDG_CONFIG_HOME/JJ_CONFIG under the work dir) and the repo defaults
(home and mount under <repo>/.jj/aivs). Every check compares jj's output with what upstream jj
semantics require; `dirty == full` checks run the same command a second time with the dirty set
disabled (a full scan) and require identical results, i.e. the incremental snapshot missed nothing.
"""
import os, re, shutil, subprocess, sys, time

W = sys.argv[1]
AIVS = os.environ.get("AIVS_NS_BIN", os.path.expanduser("~/.local/bin/aivs"))
UPSTREAM_JJ = os.environ.get("UPSTREAM_JJ", os.path.expanduser("~/.local/bin/jj.upstream"))
BIN = os.path.join(W, "bin")
os.makedirs(BIN, exist_ok=True)
os.makedirs(os.path.join(W, "config/jj"), exist_ok=True)
if not os.path.exists(os.path.join(BIN, "jj")):
    os.symlink(AIVS, os.path.join(BIN, "jj"))
CFG = os.path.join(W, "config/jj/config.toml")
open(CFG, "w").write('[user]\nname = "Test"\nemail = "test@example.com"\n[ui]\npaginate = "never"\ncolor = "never"\n')
ENV = dict(os.environ, PATH=BIN + ":" + os.environ["PATH"], XDG_CONFIG_HOME=os.path.join(W, "config"), JJ_CONFIG=CFG)
for k in ("AIVS_HOME", "AIVS_MNT", "AIVS_WORKSPACE", "AIVS_MODE"):
    ENV.pop(k, None)
REPO = os.path.join(W, "repo")
# AIVS_TEST_COLOCATE=1: the repo is git-colocated, so every aivs workspace is also a git worktree.
COLOC = os.environ.get("AIVS_TEST_COLOCATE") == "1"
RESULTS, FAILS = [], []


def log(s):
    print(s, flush=True)


def check(name, cond, detail=""):
    RESULTS.append(name)
    if cond:
        log(f"  ok   {name}")
    else:
        FAILS.append(name)
        log(f"  FAIL {name}\n       {str(detail)[:2000]}")


def run(*cmd, cwd=None, env=None, ok=True):
    r = subprocess.run(cmd, cwd=cwd or REPO, env=env or ENV, capture_output=True, text=True)
    if ok and r.returncode != 0:
        raise RuntimeError(f"{cmd} in {cwd}: rc={r.returncode}\n{r.stdout}\n{r.stderr}")
    return r


def jj(*a, cwd=None, ok=True, env=None):
    return run("jj", *a, cwd=cwd, ok=ok, env=env)


def out(*a, cwd=None):
    return jj(*a, cwd=cwd).stdout


MNT = os.path.join(REPO, ".jj/aivs/mnt")


def ws(n):
    return os.path.join(MNT, n)


def write(path, data, mode="w"):
    with open(path, mode) as f:
        f.write(data)


def dirty_vs_full(name, cwd, *cmd):
    """Run `jj <cmd>` with the dirty set, then again with a full scan: results must match."""
    env = dict(ENV, AIVS_VERBOSE="1")
    a = jj(*cmd, cwd=cwd, env=env)
    b = jj("--config", "aivs.dirty-set=false", *cmd, cwd=cwd)
    used = re.findall(r"aivs-wc: dirty set: (\d+ paths|full scan)", a.stderr)
    check(f"{name}: dirty-set result == full-scan result", a.stdout == b.stdout, f"dirty:\n{a.stdout}\nfull:\n{b.stdout}")
    return a.stdout, used


def setup():
    log("== setup: clone-like repo with a build output, aivs init, 3 workspaces")
    if os.path.exists(REPO):
        shutil.rmtree(REPO)
    jj("git", "init", "--colocate" if COLOC else "--no-colocate", REPO, cwd=W)
    os.makedirs(f"{REPO}/src/sub")
    os.makedirs(f"{REPO}/target/debug")
    write(f"{REPO}/.gitignore", "target/\n")
    write(f"{REPO}/P.txt", "line1\nline2\nline3\n")
    write(f"{REPO}/src/lib.rs", "pub fn f() {}\n")
    write(f"{REPO}/src/sub/a.txt", "a\n")
    write(f"{REPO}/target/debug/app", "BUILD OUTPUT\n" * 1000)
    jj("commit", "-m", "base")
    jj("bookmark", "create", "main", "-r", "@-")
    r = jj("aivs", "init")
    check("aivs init imports the checkout as base 'main'", "imported base 'main'" in r.stdout, r.stdout + r.stderr)
    times = []
    for n in ("w1", "w2", "w3"):
        t = time.time()
        r = jj("workspace", "add", n)
        times.append(time.time() - t)
        check(f"workspace add {n}: aivs workspace created", "Created aivs workspace" in r.stderr, r.stderr)
    log(f"    workspace add wall times: {', '.join(f'{x*1000:.0f} ms' for x in times)} (first one starts the daemon)")
    check("workspace add is fast (< 300 ms after the daemon is up)", max(times[1:]) < 0.3, times)
    if COLOC:
        g = [subprocess.run(["git", "status", "--porcelain"], cwd=ws(n), env=ENV, capture_output=True, text=True) for n in ("w1", "w2", "w3")]
        check("colocated: each workspace is a clean git worktree", all(os.path.isfile(f"{ws(n)}/.git") for n in ("w1", "w2", "w3"))
              and all(r.returncode == 0 and r.stdout == "" for r in g), [(r.stdout, r.stderr) for r in g])
    lst = out("workspace", "list")
    check("jj workspace list shows the 3 aivs workspaces", all(f"{n}: .jj/aivs/mnt/{n}" in lst for n in ("w1", "w2", "w3")), lst)
    check("w1 has the build output (ignored file) from the base", open(f"{ws('w1')}/target/debug/app").read().startswith("BUILD OUTPUT"))
    typ = open(f"{ws('w1')}/.jj/working_copy/type").read().strip()
    check("working-copy type of an aivs workspace is 'aivs'", typ == "aivs", typ)
    parent = out("log", "-r", "w1@-", "--no-graph", "-T", "description", cwd=ws("w1"))
    check("new workspace's @ is on top of the base commit", parent.strip() == "base", parent)
    du = jj("aivs", "du").stdout
    m = re.search(r"workspace-exclusive bytes \(sum\): (.*)", du)
    check("3 fresh workspaces cost (almost) nothing exclusive", m and ("KB" in m.group(1)), du)


def t_status_diff():
    log("== st / diff (clean, then edits)")
    s = out("st", cwd=ws("w1"))
    check("st in a fresh workspace: no changes", "The working copy has no changes" in s, s)
    write(f"{ws('w1')}/P.txt", "line1\nline2 changed by w1\nline3\n")
    write(f"{ws('w1')}/new.txt", "new\n")
    os.remove(f"{ws('w1')}/src/sub/a.txt")
    st, used = dirty_vs_full("st after modify/add/delete", ws("w1"), "st")
    check("st lists M P.txt, A new.txt, D src/sub/a.txt", all(x in st for x in ("M P.txt", "A new.txt", "D src/sub/a.txt")), st)
    check("that snapshot used the daemon's dirty set (not a full walk)", used and used[0].endswith("paths"), used)
    d = out("diff", "--git", cwd=ws("w1"))
    check("diff --git shows w1's change", "+line2 changed by w1" in d, d)
    d2 = out("diff", "--git", cwd=ws("w2"))
    check("w2 is unaffected by w1's edits", d2.strip() == "", d2)
    # more kinds of changes
    w = ws("w1")
    os.rename(f"{w}/new.txt", f"{w}/renamed.txt")
    os.rename(f"{w}/src/sub", f"{w}/src/moved")
    os.chmod(f"{w}/src/lib.rs", 0o755)
    os.symlink("P.txt", f"{w}/link")
    os.makedirs(f"{w}/deep/a/b")
    write(f"{w}/deep/a/b/c.txt", "deep\n")
    write(f"{w}/target/debug/app2", "ignored\n")
    s, used = dirty_vs_full("summary after rename file/dir, chmod, symlink, nested dirs, ignored write", w, "diff", "--summary")
    check("rename/dir-rename/symlink/nested reported", all(x in s for x in ("A renamed.txt", "A link", "A deep/a/b/c.txt", "M src/lib.rs")), s)
    check("ignored build output not tracked", "target/" not in s, s)
    # write through an fd that stays open across snapshots
    f = open(f"{w}/P.txt", "a")
    f.write("x1\n")
    f.flush()
    s1, _ = dirty_vs_full("open fd: first write", w, "diff", "--git")
    f.write("x2\n")
    f.flush()
    s2, _ = dirty_vs_full("open fd: write after a snapshot, fd still open", w, "diff", "--git")
    f.close()
    check("a write through a long-open fd after a snapshot is seen", "+x2" in s2 and "+x2" not in s1, s2)
    jj("describe", "-m", "w1 work", cwd=w)


def t_commit_squash_rebase():
    log("== new / describe / commit / squash / rebase / abandon")
    w = ws("w2")
    write(f"{w}/b.txt", "first\n")
    jj("commit", "-m", "w2 first", cwd=w)
    write(f"{w}/a2.txt", "one\ntwo\n")
    jj("describe", "-m", "w2 second", cwd=w)
    jj("new", cwd=w)
    write(f"{w}/a2.txt", "one\ntwo\nthree\n")
    jj("squash", cwd=w)
    lg = out("log", "-r", "::@ ~ root()", "--no-graph", "-T", 'description.first_line() ++ "|"', cwd=w)
    check("commit/describe/squash produce the expected history", lg.startswith("|w2 second|w2 first|base|"), lg)
    check("squashed content is in w2 second", out("file", "show", "-r", "@-", "a2.txt", cwd=w) == "one\ntwo\nthree\n")
    st = out("st", cwd=w)
    check("after squash the working copy is clean", "The working copy has no changes" in st, st)
    jj("rebase", "-s", "@-", "-d", "main", cwd=w)
    lg = out("log", "-r", "::@ ~ root()", "--no-graph", "-T", 'description.first_line() ++ "|"', cwd=w)
    check("rebase -s @- -d main: 'w2 first' dropped out of @'s ancestry", lg.startswith("|w2 second|base|"), lg)
    check("files follow the rebase (checkout through the aivs working copy)",
          open(f"{w}/a2.txt").read() == "one\ntwo\nthree\n" and not os.path.exists(f"{w}/b.txt"))
    s, _ = dirty_vs_full("st after rebase checkout", w, "st")
    check("st clean after rebase", "The working copy has no changes" in s, s)
    jj("new", "main", cwd=w)
    check("jj new main: a2.txt gone from the working copy", not os.path.exists(f"{w}/a2.txt"))
    jj("edit", "description(glob:'w2 second*')", cwd=w)
    check("jj edit back: a2.txt restored", open(f"{w}/a2.txt").read() == "one\ntwo\nthree\n")


def t_conflict():
    log("== two workspaces edit the same file differently")
    write(f"{ws('w3')}/P.txt", "line1\nline2 changed by w3\nline3\n")
    jj("describe", "-m", "w3 work", cwd=ws("w3"))
    r = jj("new", "w1@", "w3@", "-m", "merge", cwd=ws("w3"))
    st = out("st", cwd=ws("w3"))
    check("merging w1@ and w3@ reports a conflict on P.txt", "conflict" in (r.stderr + st).lower() and "P.txt" in st, r.stderr + st)
    content = open(f"{ws('w3')}/P.txt").read()
    check("conflict markers carry both sides", "changed by w1" in content and "changed by w3" in content, content)
    write(f"{ws('w3')}/P.txt", "line1\nline2 changed by w1 and w3\nline3\n")
    st, _ = dirty_vs_full("st after resolving by editing", ws("w3"), "st")
    check("resolved by editing the file: no conflict left", "conflict" not in st.lower(), st)
    rb = jj("rebase", "-r", "description(glob:'w3 work*')", "-d", "w1@", cwd=ws("w2"), ok=False)
    lg = out("log", "-r", "description(glob:'w3 work*')", "--no-graph", "-T", 'if(conflict, "CONFLICT", "clean")', cwd=ws("w2"))
    check("rebase w3's change onto w1's from w2: commit conflicted", "CONFLICT" in lg, rb.stderr + lg)


def t_op_undo():
    log("== op log / undo")
    w = ws("w1")
    before = out("log", "-r", "@", "--no-graph", "-T", "description", cwd=w)
    jj("describe", "-m", "temporary", cwd=w)
    ol = out("op", "log", "--no-graph", "-T", 'description ++ "\n"', "-n", "3", cwd=w)
    check("op log records the describe", "describe commit" in ol, ol)
    jj("undo", cwd=w)
    after = out("log", "-r", "@", "--no-graph", "-T", "description", cwd=w)
    check("undo restores the description", after == before, (before, after))
    write(f"{w}/undo-me.txt", "x\n")
    out("st", cwd=w)
    jj("undo", cwd=w)
    check("undo of the snapshot that added a file removes it from the working copy", not os.path.exists(f"{w}/undo-me.txt"))
    s2, _ = dirty_vs_full("st after undo", w, "st")
    check("...and st no longer lists it", "undo-me.txt" not in s2, s2)


def t_stale():
    log("== update-stale after another workspace rewrites the working-copy commit")
    write(f"{ws('w2')}/from-w2.txt", "content from w2\n")
    jj("squash", "--into", "w1@", "from-w2.txt", cwd=ws("w2"))
    r = jj("st", cwd=ws("w1"), ok=False)
    check("w1 is stale after w2 rewrote w1@", "stale" in r.stderr.lower(), r.stderr)
    r = jj("workspace", "update-stale", cwd=ws("w1"))
    check("update-stale updates w1's files", open(f"{ws('w1')}/from-w2.txt").read() == "content from w2\n", r.stderr)
    s, _ = dirty_vs_full("st after update-stale", ws("w1"), "st")
    check("st after update-stale shows the new file as part of @", "from-w2.txt" in s, s)


def t_push():
    log("== git push to a local bare remote")
    bare = os.path.join(W, "remote.git")
    if os.path.exists(bare):
        shutil.rmtree(bare)
    run("git", "init", "-q", "--bare", bare, cwd=W)
    jj("git", "remote", "add", "origin", bare)
    w = ws("w2")
    jj("bookmark", "create", "feature", "-r", "description(glob:'w2 second*')", cwd=w)
    r = jj("git", "push", "-b", "feature", cwd=w, ok=False)
    if r.returncode != 0 and "--allow-new" in r.stderr:
        r = jj("git", "push", "-b", "feature", "--allow-new", cwd=w, ok=False)
    if r.returncode != 0:
        jj("bookmark", "track", "feature", "--remote", "origin", cwd=w, ok=False)
        r = jj("git", "push", "-b", "feature", cwd=w, ok=False)
    log("    " + r.stderr.strip().replace("\n", "\n    "))
    g = run("git", "--git-dir", bare, "log", "--format=%s", "feature", cwd=W, ok=False)
    check("git push from an aivs workspace reached the bare remote", r.returncode == 0 and "w2 second" in g.stdout, r.stderr + g.stdout + g.stderr)
    f = run("git", "--git-dir", bare, "show", "feature:a2.txt", cwd=W, ok=False)
    check("pushed tree has the workspace's file", f.stdout == "one\ntwo\nthree\n", f.stdout + f.stderr)


def t_run_ns():
    log("== jj workspace run / shell (stable path, namespace mode)")
    r = run("jj", "workspace", "run", "w1", "--", "sh", "-c", 'echo "$AIVS_MODE $PWD"; jj st', cwd=REPO)
    first = r.stdout.splitlines()[0]
    check("jj workspace run enters w1 at <mnt>/ws in ns mode", first == f"ns {MNT}/ws", first)
    check("jj st at the stable path is w1's", "from-w2.txt" in r.stdout or "P.txt" in r.stdout, r.stdout)
    pidrun = lambda: run("jj", "workspace", "run", "w2", "--mode", "pid", "--", "sh", "-c", 'echo "$AIVS_MODE"; jj log -r @ --no-graph -T description', cwd=REPO, ok=False)
    mode = re.search(r"dir_cache: (\w+)", open(f"{REPO}/.jj/aivs/daemon.log").read().split("aivs: mounting")[-1])
    mode = mode.group(1) if mode else "?"
    if mode == "Full":
        # The default when ns mode works: the kernel caches every listing, pid mode is refused.
        r2 = pidrun()
        check("dir-cache full (ns works): pid mode is refused with a hint", r2.returncode != 0 and "pid mode is unavailable" in r2.stderr and "--dir-cache" in r2.stderr, r2.stdout + r2.stderr)
        jj("aivs", "umount")
        time.sleep(0.3)
        jj("aivs", "mount", "--dir-cache", "perws")
    r2 = pidrun()
    check(f"pid mode works too (daemon --dir-cache perws; default was {mode})", r2.stdout.startswith("pid\n"), r2.stdout + r2.stderr)
    if mode == "Full":
        jj("aivs", "umount")
        time.sleep(0.3)
        jj("aivs", "mount")
    r3 = run("jj", "workspace", "run", "w2", "--", "jj", "workspace", "list", cwd=ws("w1"))
    check("run from inside another workspace", "w2 (current)" in r3.stdout, r3.stdout)


def t_upstream_jj():
    log("== upstream jj in an aivs workspace / plain workspaces in an aivs repo")
    if os.path.exists(UPSTREAM_JJ):
        r = subprocess.run([UPSTREAM_JJ, "st"], cwd=ws("w1"), env=ENV, capture_output=True, text=True)
        log("    upstream jj says: " + r.stderr.strip().replace("\n", "\n      "))
        check("upstream jj refuses the 'aivs' working-copy type with a clear error", r.returncode != 0 and "aivs" in r.stderr, r.stderr)
    plain = os.path.join(W, "plainws")
    r = jj("workspace", "add", "--plain", plain)
    check("workspace add --plain creates a regular workspace", open(f"{plain}/.jj/working_copy/type").read().strip() == "local", r.stderr)
    s = out("st", cwd=plain)
    check("plain workspace works", "Working copy" in s, s)
    jj("workspace", "forget", "plainws")
    check("forget of a plain workspace leaves its directory (upstream behaviour)", os.path.isdir(f"{plain}/.jj"))


def t_forget_remove():
    log("== forget / remove release aivs space")
    jj("workspace", "add", "w4")
    write(f"{ws('w4')}/big.bin", "Z" * 900_000)
    jj("describe", "-m", "w4 big", cwd=ws("w4"))
    jj("workspace", "add", "w5", "--from", "w4")
    check("--from: w5 has w4's uncommitted-to-git file", os.path.getsize(f"{ws('w5')}/big.bin") == 900_000)
    lg = out("log", "-r", "w5@-", "--no-graph", "-T", "description", cwd=ws("w5"))
    check("--from: w5's @ is on top of w4's @", lg.strip() == "w4 big", lg)
    r = jj("workspace", "forget", "w5")
    check("forget w5 releases the aivs workspace", not os.path.exists(ws("w5")) and "Released aivs workspace w5" in r.stderr, r.stderr)
    check("...and the base created for it", "Removed base" in r.stderr, r.stderr)
    r = jj("workspace", "remove", "w4")
    check("remove w4 releases the aivs workspace", not os.path.exists(ws("w4")), r.stderr)
    lg = out("log", "-r", "description(exact:'w4 big\n')", "--no-graph", "-T", "commit_id.short()")
    check("remove kept w4's described commit (snapshot before removal)", lg.strip() != "", lg)
    gc = jj("aivs", "gc", "--full").stdout
    v = jj("aivs", "verify")
    check("verify after forget/remove: invariant OK", "INVARIANT OK" in v.stdout, v.stdout + v.stderr)
    log("    gc: " + gc.strip())
    lst = jj("workspace", "list", "--aivs").stdout
    check("workspace list --aivs shows the daemon and the remaining workspaces", "mounted, daemon pid" in lst and "w4" not in lst, lst)


def t_daemon_restart():
    log("== daemon restart: workspaces persist, first snapshot is a full scan")
    # w3's merge commit has w1@ as a parent: w2's squash into w1@ (t_stale) made w3 stale too.
    jj("workspace", "update-stale", cwd=ws("w3"), ok=False)
    write(f"{ws('w3')}/after.txt", "x\n")
    jj("aivs", "umount")
    time.sleep(0.5)
    check("unmounted", not os.path.exists(f"{ws('w3')}/P.txt"))
    jj("aivs", "mount")
    env = dict(ENV, AIVS_VERBOSE="1")
    r = jj("st", cwd=ws("w3"), env=env)
    check("after restart: st sees the change made before the restart", "after.txt" in r.stdout, r.stdout)
    check("after restart: first snapshot is a full scan (new daemon instance)", "full scan" in r.stderr, r.stderr)
    r = jj("st", cwd=ws("w3"), env=env)
    check("then incremental again", re.search(r"dirty set: \d+ paths", r.stderr), r.stderr)


def t_init_move():
    log("== aivs init --move: the main checkout's files move into the base, the main workspace stays coherent")
    r2 = os.path.join(W, "repo-move")
    run("jj", "git", "init", r2)
    os.makedirs(f"{r2}/d", exist_ok=True)
    write(f"{r2}/a.txt", "a\n")
    write(f"{r2}/d/b.txt", "b\n")
    jj("commit", "-m", "move base", cwd=r2)
    r = jj("aivs", "init", "--move", cwd=r2)
    check("init --move: files left the main checkout", sorted(os.listdir(r2)) == [".git", ".jj"], os.listdir(r2))
    st = out("st", cwd=r2)
    check("init --move: main workspace reports no deletions", "The working copy has no changes" in st, st)
    check("init --move: main workspace has empty sparse patterns", out("sparse", "list", cwd=r2).strip() == "", r.stderr)
    jj("workspace", "add", "m1", cwd=r2)
    check("init --move: a workspace from the moved base has the files",
          open(f"{r2}/.jj/aivs/mnt/m1/d/b.txt").read() == "b\n")
    jj("sparse", "reset", cwd=r2)
    check("init --move: `jj sparse reset` restores the main checkout from the commit",
          open(f"{r2}/a.txt").read() == "a\n" and "no changes" in out("st", cwd=r2))
    jj("aivs", "umount", cwd=r2)


def main():
    try:
        setup()
        for t in (t_status_diff, t_commit_squash_rebase, t_conflict, t_op_undo, t_stale, t_push, t_run_ns,
                  t_upstream_jj, t_forget_remove, t_daemon_restart, t_init_move):
            try:
                t()
            except Exception as e:
                check(f"{t.__name__} ran without errors", False, e)
    finally:
        subprocess.run(["jj", "aivs", "umount"], cwd=REPO, env=ENV, capture_output=True)
    log(f"\n{len(RESULTS) - len(FAILS)} / {len(RESULTS)} checks passed")
    for f in FAILS:
        log(f"  FAILED: {f}")
    sys.exit(1 if FAILS else 0)


main()
