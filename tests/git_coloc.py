#!/usr/bin/env python3
"""git, git hooks and gh inside colocated aivs workspaces (tests/git-coloc.sh runs this).

Every aivs workspace of a colocated repo must be a real git worktree: `.git` gitfile ->
`<repo>/.git/worktrees/<name>`, listed by `git worktree list`, clean right after
`jj workspace add` with an index shared with the base (hard link, no per-workspace rewrite),
usable at `<mnt>/<ws>` and at the stable path `<mnt>/ws` (`jj workspace run`, ns mode).
No network: the gh checks route every request to a refused proxy and only check that gh
resolves the repository from the workspace's git remote config.
"""
import os, re, shutil, subprocess, sys, time

W = sys.argv[1]
AIVS = os.environ.get("AIVS_NS_BIN", os.path.expanduser("~/.local/bin/aivs"))
BIN = os.path.join(W, "bin")
os.makedirs(BIN, exist_ok=True)
os.makedirs(os.path.join(W, "config/jj"), exist_ok=True)
if not os.path.exists(os.path.join(BIN, "jj")):
    os.symlink(AIVS, os.path.join(BIN, "jj"))
CFG = os.path.join(W, "config/jj/config.toml")
open(CFG, "w").write('[user]\nname = "Test"\nemail = "test@example.com"\n[ui]\npaginate = "never"\ncolor = "never"\n')
GITCFG = os.path.join(W, "gitconfig")
open(GITCFG, "w").write("[user]\n\tname = Test\n\temail = test@example.com\n[init]\n\tdefaultBranch = main\n[advice]\n\tdetachedHead = false\n")
ENV = dict(os.environ, PATH=BIN + ":" + os.environ["PATH"], XDG_CONFIG_HOME=os.path.join(W, "config"), JJ_CONFIG=CFG,
           GIT_CONFIG_GLOBAL=GITCFG, GIT_CONFIG_NOSYSTEM="1",
           # gh: isolated config, a dummy token, and no network at all (every request hits a closed port)
           GH_CONFIG_DIR=os.path.join(W, "gh"), GH_TOKEN="dummy-offline", GH_PROMPT_DISABLED="1", GH_NO_UPDATE_NOTIFIER="1",
           HTTPS_PROXY="http://127.0.0.1:9", HTTP_PROXY="http://127.0.0.1:9", NO_PROXY="")
for k in ("AIVS_HOME", "AIVS_MNT", "AIVS_WORKSPACE", "AIVS_MODE", "GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"):
    ENV.pop(k, None)
REMOTE = os.path.join(W, "remote.git")
REPO = os.path.join(W, "repo")
MNT = os.path.join(REPO, ".jj/aivs/mnt")
GH_URL = "https://github.com/aivs-test/colocate-test.git"
HOOK_LOG = os.path.join(W, "hook.log")
RESULTS, FAILS = [], []
TIMES = {}


def log(s):
    print(s, flush=True)


def check(name, cond, detail=""):
    RESULTS.append(name)
    if cond:
        log(f"  ok   {name}")
    else:
        FAILS.append(name)
        log(f"  FAIL {name}\n       {str(detail)[:2000]}")


def run(*cmd, cwd=None, env=None, ok=True, inp=None):
    r = subprocess.run(cmd, cwd=cwd or REPO, env=env or ENV, capture_output=True, text=True, input=inp)
    if ok and r.returncode != 0:
        raise RuntimeError(f"{cmd} in {cwd}: rc={r.returncode}\n{r.stdout}\n{r.stderr}")
    return r


def jj(*a, cwd=None, ok=True):
    return run("jj", *a, cwd=cwd, ok=ok)


def git(*a, cwd=None, ok=True):
    return run("git", *a, cwd=cwd, ok=ok)


def gout(*a, cwd=None):
    return git(*a, cwd=cwd).stdout.strip()


def ws(n):
    return os.path.join(MNT, n)


def inws(n, script, ok=True):
    """Run a shell script inside workspace n at the stable path <mnt>/ws (ns mode)."""
    return run("jj", "workspace", "run", n, "--mode", "ns", "--", "sh", "-c", script, ok=ok)


def write(path, data):
    with open(path, "w") as f:
        f.write(data)


def porcelain(cwd):
    return sorted(l for l in git("status", "--porcelain", cwd=cwd).stdout.splitlines() if l)


def admin(n):
    return os.path.join(REPO, ".git/worktrees", n)


def index_links(n):
    return os.stat(os.path.join(admin(n), "index")).st_nlink


def timed_status(cwd, reps=10):
    best = 1e9
    for _ in range(reps):
        t = time.perf_counter()
        git("status", "--porcelain", cwd=cwd)
        best = min(best, time.perf_counter() - t)
    return best * 1000


def make_remote():
    log("== setup: bare remote with main + feature, `jj git clone` (colocated by default), build output, hook")
    src = os.path.join(W, "src")
    git("init", "-q", src, cwd=W)
    os.makedirs(f"{src}/src/sub")
    write(f"{src}/.gitignore", "target/\n")
    write(f"{src}/P.txt", "line1\nline2\nline3\n")
    write(f"{src}/src/lib.rs", "pub fn f() {}\n")
    write(f"{src}/src/sub/a.txt", "a\n")
    write(f"{src}/run.sh", "#!/bin/sh\necho hi\n")
    os.chmod(f"{src}/run.sh", 0o755)
    os.symlink("P.txt", f"{src}/link")
    git("add", "-A", cwd=src)
    git("commit", "-qm", "base", cwd=src)
    git("switch", "-qc", "feature", cwd=src)
    write(f"{src}/feature.txt", "feature\n")
    write(f"{src}/P.txt", "line1\nline2 on feature\nline3\n")
    git("commit", "-qam", "feature work", cwd=src)
    git("add", "feature.txt", cwd=src)
    git("commit", "-qm", "feature file", cwd=src)
    git("switch", "-q", "main", cwd=src)
    git("clone", "-q", "--bare", src, REMOTE, cwd=W)


def setup():
    make_remote()
    r = jj("git", "clone", REMOTE, REPO, cwd=W)
    check("jj git clone is colocated by default", os.path.isdir(f"{REPO}/.git") and os.path.isdir(f"{REPO}/.jj"), r.stderr)
    os.makedirs(f"{REPO}/target/debug")
    write(f"{REPO}/target/debug/app", "BUILD OUTPUT\n" * 1000)
    # a pre-commit hook shared by every worktree (hooks live in the common dir)
    write(f"{REPO}/.git/hooks/pre-commit", f'#!/bin/sh\necho "pre-commit in $(git rev-parse --show-toplevel)" >> {HOOK_LOG}\n')
    os.chmod(f"{REPO}/.git/hooks/pre-commit", 0o755)
    git("remote", "add", "github", GH_URL)
    r = jj("aivs", "init")
    check("jj aivs init works in a colocated repo", "imported base 'main'" in r.stdout, r.stdout + r.stderr)
    times = []
    for n in ("w1", "w2", "w3"):
        t = time.time()
        r = jj("workspace", "add", n)
        times.append(time.time() - t)
        check(f"workspace add {n}: aivs workspace + git worktree", "Created aivs workspace" in r.stderr and "Created Git worktree" in r.stderr, r.stderr)
        if n == "w1":
            check("first workspace from the base generated its git index once", "git index for base main generated" in r.stderr, r.stderr)
        else:
            check(f"{n}: base's git index reused (not generated again)", "generated" not in r.stderr, r.stderr)
    TIMES["workspace add (ms)"] = [round(x * 1000) for x in times]
    log(f"    workspace add wall times: {TIMES['workspace add (ms)']} ms")
    check("workspace add stays fast (< 300 ms after the daemon is up)", max(times[1:]) < 0.3, times)


def t_layout():
    log("== worktree layout and the shared index")
    for n in ("w1", "w2", "w3"):
        g = open(f"{ws(n)}/.git").read()
        check(f"{n}/.git is a gitfile -> <repo>/.git/worktrees/{n}", g == f"gitdir: {admin(n)}\n", g)
        files = sorted(os.listdir(admin(n)))
        check(f"{n}: admin dir has HEAD commondir gitdir index locked", files == ["HEAD", "commondir", "gitdir", "index", "locked"], files)
        check(f"{n}: gitdir back-pointer is <mnt>/{n}/.git", open(f"{admin(n)}/gitdir").read() == f"{ws(n)}/.git\n")
        check(f"{n}: .jj/.gitignore keeps jj's files out of git", open(f"{ws(n)}/.jj/.gitignore").read() == "/*\n")
    h = open(f"{REPO}/.jj/aivs/bases/main.git-index").read().split()[0]
    obj = f"{REPO}/.jj/aivs/store/objects/{h[:2]}/{h[2:]}"
    st = os.stat(obj)
    check("base index is a read-only loose object in the aivs store", st.st_mode & 0o777 == 0o444, oct(st.st_mode))
    check("all 3 worktree indexes are hard links to it (0 bytes per workspace)",
          all(os.stat(f"{admin(n)}/index").st_ino == st.st_ino for n in ("w1", "w2", "w3")) and st.st_nlink == 4, st.st_nlink)
    wl = gout("worktree", "list", "--porcelain")
    check("git worktree list (main checkout) lists the 3 workspaces", all(f"worktree {ws(n)}\n" in wl + "\n" for n in ("w1", "w2", "w3")), wl)
    check("...locked (so `git worktree prune` never drops them while the mount is down)", wl.count("locked") == 3, wl)


def t_clean_and_paths():
    log("== clean right after add; rev-parse at <mnt>/<ws> and at <mnt>/ws (ns)")
    for n in ("w1", "w2", "w3"):
        w = ws(n)
        check(f"{n}: git diff-files reports no stat mismatch (index stat == mount stat)", gout("diff-files", "--name-only", cwd=w) == "")
        check(f"{n}: git status is clean", porcelain(w) == [], porcelain(w))
        check(f"{n}: HEAD == jj @- (base commit)", gout("rev-parse", "HEAD", cwd=w) == jj("log", "-r", "@-", "--no-graph", "-T", "commit_id", cwd=w).stdout.strip())
    check("git status did not rewrite any index (still shared)", all(index_links(n) == 4 for n in ("w1", "w2", "w3")))
    w = ws("w1")
    rp = gout("rev-parse", "--show-toplevel", "--git-dir", "--git-common-dir", cwd=w).splitlines()
    check("rev-parse at <mnt>/w1: toplevel, git-dir, common dir", rp == [w, admin("w1"), f"{REPO}/.git"], rp)
    sub = gout("rev-parse", "--show-toplevel", "--show-prefix", cwd=f"{w}/src/sub").splitlines()
    check("rev-parse from a subdirectory", sub == [w, "src/sub/"], sub)
    r = inws("w1", "echo $AIVS_MODE; pwd; git rev-parse --show-toplevel --git-dir --git-common-dir; git diff-files --name-only; git status --porcelain")
    lines = r.stdout.splitlines()
    stable = os.path.join(MNT, "ws")
    check("ns: rev-parse at <mnt>/ws: toplevel <mnt>/ws, git dir = w1's admin dir",
          lines == ["ns", stable, stable, admin("w1"), f"{REPO}/.git"], r.stdout + r.stderr)
    log(f"    git log: {gout('log', '--oneline', '-1', cwd=w)}")
    check("git log in the workspace", gout("log", "--format=%s", "-1", cwd=w) == "base")
    TIMES["git status, fresh aivs ws (ms)"] = round(timed_status(w), 2)


def t_edits():
    log("== edits: git and jj see exactly the edited files")
    w = ws("w1")
    write(f"{w}/P.txt", "line1\nline2 changed by w1\nline3\n")
    write(f"{w}/new.txt", "new\n")
    os.remove(f"{w}/src/sub/a.txt")
    write(f"{w}/target/debug/app2", "ignored\n")
    p = porcelain(w)
    check("git status: M P.txt, D src/sub/a.txt, ?? new.txt (ignored output not shown)", p == [" D src/sub/a.txt", " M P.txt", "?? new.txt"], p)
    d = gout("diff", cwd=w)
    check("git diff shows the change", "+line2 changed by w1" in d and "-line2" in d, d)
    js = jj("st", cwd=w).stdout
    check("jj st agrees (M P.txt, A new.txt, D src/sub/a.txt)", all(x in js for x in ("M P.txt", "A new.txt", "D src/sub/a.txt")), js)
    r = inws("w1", "git status --porcelain")
    # jj's snapshot (upstream) records the new file in git's index as intent-to-add
    check("ns: same status at <mnt>/ws (new.txt now intent-to-add after jj's snapshot)",
          sorted(r.stdout.splitlines()) == [" A new.txt", " D src/sub/a.txt", " M P.txt"], r.stdout + r.stderr)
    check("w2 does not see w1's edits (git)", porcelain(ws("w2")) == [])
    check("w2 does not see w1's edits (jj)", "no changes" in jj("st", cwd=ws("w2")).stdout)


def t_commit_hook():
    log("== git add + git commit (pre-commit hook fires), jj sees the commit")
    w = ws("w1")
    if os.path.exists(HOOK_LOG):
        os.remove(HOOK_LOG)
    git("add", "-A", cwd=w)
    check("git add: all staged", porcelain(w) == ["A  new.txt", "D  src/sub/a.txt", "M  P.txt"], porcelain(w))
    git("commit", "-qm", "w1 git commit", cwd=w)
    hl = open(HOOK_LOG).read() if os.path.exists(HOOK_LOG) else ""
    check("pre-commit hook fired in the workspace (at <mnt>/w1)", hl == f"pre-commit in {w}\n", hl)
    check("git status clean after commit", porcelain(w) == [], porcelain(w))
    head = gout("rev-parse", "HEAD", cwd=w)
    r = jj("log", "-r", "@-", "--no-graph", "-T", 'commit_id ++ " " ++ description.first_line()', cwd=w)
    check("jj imports it: @- is the git commit", r.stdout.strip() == f"{head} w1 git commit", r.stdout + r.stderr)
    check("jj st: no changes after the git commit", "no changes" in jj("st", cwd=w).stdout)
    # the same at the stable path in ns mode, with a hook
    os.remove(HOOK_LOG)
    r = inws("w1", "echo ns >> ns.txt && git add ns.txt && git commit -qm 'ns commit' && git log --format=%s -1 && git status --porcelain")
    hl = open(HOOK_LOG).read() if os.path.exists(HOOK_LOG) else ""
    check("ns: git commit at <mnt>/ws works", r.stdout.strip() == "ns commit", r.stdout + r.stderr)
    check("ns: pre-commit hook fired at <mnt>/ws", hl == f"pre-commit in {os.path.join(MNT, 'ws')}\n", hl)
    d = jj("log", "-r", "@-", "--no-graph", "-T", "description.first_line()", cwd=w).stdout.strip()
    check("jj (at <mnt>/w1) sees the commit made at <mnt>/ws", d == "ns commit", d)
    # jj -> git: a jj commit moves git's HEAD and index (upstream export)
    write(f"{w}/jj.txt", "jj\n")
    jj("commit", "-m", "jj commit", cwd=w)
    check("jj commit: git HEAD follows @-", gout("log", "--format=%s", "-1", cwd=w) == "jj commit")
    check("jj commit: git status clean", porcelain(w) == [], porcelain(w))
    check("w1's index was rewritten by git/jj (link to the shared base index broken, not modified)",
          index_links("w1") == 1 and index_links("w2") == 3)


def t_branches():
    log("== branches: switch/checkout, several workspaces on different branches at once")
    w2, w3 = ws("w2"), ws("w3")
    r = git("checkout", "-q", "feature", cwd=w2)
    check("git checkout feature in w2 (remote-tracking branch -> local)", gout("symbolic-ref", "--short", "HEAD", cwd=w2) == "feature", r.stderr)
    check("feature's files are there", open(f"{w2}/feature.txt").read() == "feature\n" and "on feature" in open(f"{w2}/P.txt").read())
    check("git status clean after checkout", porcelain(w2) == [], porcelain(w2))
    r = jj("log", "-r", "@-", "--no-graph", "-T", 'description.first_line() ++ " " ++ bookmarks', cwd=w2)
    check("jj: @- is the feature commit", r.stdout.strip().startswith("feature file"), r.stdout + r.stderr)
    check("jj st clean after git checkout", "no changes" in jj("st", cwd=w2).stdout)
    git("switch", "-qc", "b3", cwd=w3)
    write(f"{w3}/b3.txt", "b3\n")
    git("add", "b3.txt", cwd=w3)
    git("commit", "-qm", "on b3", cwd=w3)
    git("switch", "-qc", "b1", cwd=ws("w1"))
    wl = gout("worktree", "list")
    check("git worktree list: w1 [b1], w2 [feature], w3 [b3]",
          all(re.search(rf"^{re.escape(ws(n))}\s+\w+ \[{b}\]", wl, re.M) for n, b in (("w1", "b1"), ("w2", "feature"), ("w3", "b3"))), wl)
    r = git("switch", "b3", cwd=ws("w1"), ok=False)
    check("git refuses to check out b3 in w1 while w3 has it (worktrees are registered)", r.returncode != 0 and "already used by worktree" in r.stderr, r.stderr)
    bl = jj("bookmark", "list", cwd=w3).stdout
    check("jj imported the git branches as bookmarks", "b3:" in bl and "b1:" in bl, bl)
    log("== same file edited in two workspaces")
    write(f"{w2}/P.txt", "w2 version\n")
    write(f"{w3}/P.txt", "w3 version\n")
    d2, d3 = gout("diff", cwd=w2), gout("diff", cwd=w3)
    check("git diff in w2 shows only w2's edit", "+w2 version" in d2 and "w3" not in d2, d2)
    check("git diff in w3 shows only w3's edit", "+w3 version" in d3 and "w2 version" not in d3, d3)
    j2, j3 = jj("diff", "--git", cwd=w2).stdout, jj("diff", "--git", cwd=w3).stdout
    check("jj diff in w2 / w3: each only its own", "+w2 version" in j2 and "w3 version" not in j2 and "+w3 version" in j3 and "w2 version" not in j3, j2 + j3)
    check("main checkout unaffected", porcelain(REPO) == [] or all(".jj" not in l for l in porcelain(REPO)), porcelain(REPO))


def t_stash():
    log("== git stash")
    w = ws("w3")
    git("stash", "-q", cwd=w)
    check("stash: working tree clean, file restored", porcelain(w) == [] and open(f"{w}/P.txt").read().startswith("line1"), porcelain(w))
    check("jj sees the stash's reset (no changes)", "no changes" in jj("st", cwd=w).stdout)
    git("stash", "pop", "-q", cwd=w)
    check("stash pop: edit back", porcelain(w) == [" M P.txt"] and open(f"{w}/P.txt").read() == "w3 version\n", porcelain(w))
    check("jj sees the popped edit", "M P.txt" in jj("st", cwd=w).stdout)
    r = inws("w3", "git stash -q && git status --porcelain && git stash pop -q && git status --porcelain")
    check("ns: stash + pop at <mnt>/ws", r.stdout.strip() == "M P.txt", r.stdout + r.stderr)


def t_gh():
    log("== gh: repository detection from the workspace's remote config (no network)")
    w = ws("w2")
    git("config", "remote.github.gh-resolved", "base", cwd=w)
    r = run("gh", "repo", "set-default", "--view", cwd=w, ok=False)
    check("gh repo set-default --view in the workspace -> aivs-test/colocate-test", r.stdout.strip() == "aivs-test/colocate-test", r.stdout + r.stderr)
    r = inws("w2", "gh repo set-default --view")
    check("ns: same at <mnt>/ws", r.stdout.strip() == "aivs-test/colocate-test", r.stdout + r.stderr)
    r = run("gh", "api", "repos/{owner}/{repo}", cwd=w, ok=False)
    check("gh api repos/{owner}/{repo}: placeholders filled from the workspace's remote (request refused offline)",
          "api.github.com/repos/aivs-test/colocate-test" in r.stderr and "127.0.0.1:9" in r.stderr, r.stderr)
    r = run("gh", "repo", "view", cwd=w, ok=False)
    check("gh repo view (no -R) gets past repo detection to the API call (refused offline)",
          "api.github.com" in r.stderr and "127.0.0.1:9" in r.stderr, r.stderr)
    # pr status uses the current branch's upstream remote; w1's b1 has none, so the base repo is used
    r = run("gh", "pr", "status", cwd=ws("w1"), ok=False)
    check("gh pr status (no -R) gets past repo/branch detection to the API call", "api.github.com" in r.stderr and "127.0.0.1:9" in r.stderr, r.stderr)
    r = run("gh", "repo", "set-default", "--view", cwd=W, ok=False)
    check("(control) outside a repository gh finds none", "git repository" in r.stderr or r.returncode != 0, r.stdout + r.stderr)


def t_add_other_parent():
    log("== workspace add -r <other commit>, --no-colocate, --from")
    r = jj("workspace", "add", "w4", "-r", "feature")
    w = ws("w4")
    check("add -r feature: git worktree created", os.path.isfile(f"{w}/.git") and "Created Git worktree" in r.stderr, r.stderr)
    check("add -r feature: HEAD is feature's commit", gout("rev-parse", "HEAD", cwd=w) == gout("rev-parse", "feature", cwd=REPO))
    check("add -r feature: git status clean", porcelain(w) == [], porcelain(w))
    check("add -r feature: jj st clean", "no changes" in jj("st", cwd=w).stdout)
    r = jj("workspace", "add", "w5", "--no-colocate")
    check("add --no-colocate: no .git, no admin dir", not os.path.exists(f"{ws('w5')}/.git") and not os.path.exists(admin("w5")), r.stderr)
    check("add --no-colocate: jj works", "no changes" in jj("st", cwd=ws("w5")).stdout)
    r = jj("workspace", "add", "w6", "--from", "w3")
    w6 = ws("w6")
    check("add --from w3: git worktree, w3's uncommitted edit present", os.path.isfile(f"{w6}/.git") and open(f"{w6}/P.txt").read() == "w3 version\n", r.stderr)
    p = porcelain(w6)
    check("add --from w3: @ is on top of w3's @ (HEAD has the edit), git status clean",
          p == [] and gout("show", "HEAD:P.txt", cwd=w6) == "w3 version", p)


def t_forget_gc():
    log("== forget / remove unregister the worktree; gc keeps the base index")
    for n in ("w4", "w5", "w6"):
        jj("workspace", "forget", n)
    check("forget: admin dirs gone", not any(os.path.exists(admin(n)) for n in ("w4", "w6")), os.listdir(f"{REPO}/.git/worktrees"))
    wl = gout("worktree", "list")
    check("git worktree list no longer lists them", ws("w4") not in wl and ws("w6") not in wl, wl)
    r = jj("workspace", "remove", "w3")
    check("remove w3: admin dir gone", not os.path.exists(admin("w3")), r.stderr)
    check("git branch -d b3 now possible (no worktree holds it)", git("branch", "-D", "b3", ok=False).returncode == 0)
    jj("aivs", "gc", "--full")
    h = open(f"{REPO}/.jj/aivs/bases/main.git-index").read().split()[0]
    check("gc --full keeps the base's git index object", os.path.exists(f"{REPO}/.jj/aivs/store/objects/{h[:2]}/{h[2:]}"))
    v = jj("aivs", "verify")
    check("verify: invariant OK", "INVARIANT OK" in v.stdout, v.stdout + v.stderr)
    check("w2 still clean-able: git status works after gc", git("status", cwd=ws("w2")).returncode == 0)
    log("== mount down: git worktree prune keeps the locked worktrees; after remount git works")
    jj("aivs", "umount")
    time.sleep(0.3)
    git("worktree", "prune", cwd=REPO)
    check("prune while unmounted kept w1/w2 admin dirs", os.path.isdir(admin("w1")) and os.path.isdir(admin("w2")))
    jj("aivs", "mount")
    check("after remount: git status in w1 clean", porcelain(ws("w1")) == [], porcelain(ws("w1")))
    check("after remount: jj st in w2 sees its edit", "M P.txt" in jj("st", cwd=ws("w2")).stdout)


def t_git_init_colocate():
    log("== existing git checkout + `jj git init --colocate` + aivs")
    r2 = os.path.join(W, "repo2")
    git("clone", "-q", REMOTE, r2, cwd=W)
    jj("git", "init", "--colocate", cwd=r2)
    r = jj("aivs", "init", cwd=r2)
    check("aivs init in a `jj git init --colocate` checkout", "imported base 'main'" in r.stdout, r.stdout + r.stderr)
    jj("workspace", "add", "x1", cwd=r2)
    x1 = os.path.join(r2, ".jj/aivs/mnt/x1")
    check("its workspace is a git worktree, clean", os.path.isfile(f"{x1}/.git") and porcelain(x1) == [], porcelain(x1))
    check("git worktree list in repo2 shows it", x1 in gout("worktree", "list", cwd=r2))
    write(f"{x1}/P.txt", "x\n")
    check("edit seen by git", porcelain(x1) == [" M P.txt"])
    jj("aivs", "umount", cwd=r2)


def t_native_compare():
    log("== git status latency: aivs worktree vs native git worktree (same repo)")
    nat = os.path.join(W, "native-wt")
    git("worktree", "add", "-q", "--detach", nat, "main", cwd=REPO)
    TIMES["git status, native worktree (ms)"] = round(timed_status(nat), 2)
    TIMES["git status, aivs ws w2 (ms)"] = round(timed_status(ws("w2")), 2)
    git("worktree", "remove", "--force", nat, cwd=REPO)


def main():
    t0 = time.time()
    setup()
    for t in (t_layout, t_clean_and_paths, t_edits, t_commit_hook, t_branches, t_stash, t_gh, t_add_other_parent,
              t_native_compare, t_forget_gc, t_git_init_colocate):
        try:
            t()
        except Exception as e:  # keep going: report as a failure
            check(f"{t.__name__} raised", False, repr(e))
    jj("aivs", "umount", ok=False)
    log(f"\ntimings: {TIMES}")
    log(f"\n{len(RESULTS) - len(FAILS)} / {len(RESULTS)} checks passed in {time.time() - t0:.1f} s")
    for f in FAILS:
        log(f"  FAILED: {f}")
    sys.exit(1 if FAILS else 0)


if __name__ == "__main__":
    main()
