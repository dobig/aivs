#!/usr/bin/env python3
"""Many workspaces: batch registration, the default `jj log`, and the bounded operation log.

usage: tests/oplog.py <workdir>      (run via tests/oplog.sh)

* `jj workspace add w --count N [--start K]`: N aivs workspaces in ONE operation, each a working
  jj workspace (`jj st` clean, not stale) and git worktree (`git status` clean); name clashes
  and `-r` are refused before anything is created.
* default `jj log` hides other workspaces' untouched working-copy commits, shows them once used.
* op-log pruning (`aivs.op-log.max-size`, automatic after commands): the log is cut, every
  workspace keeps working without `jj workspace update-stale` (idle ones whose operation was cut
  off, ones whose @ was described by another workspace), a workspace whose @ was really
  rewritten elsewhere is reported stale exactly as upstream would and `update-stale` fixes it;
  `jj undo` works; upstream jj reads the repo; `jj util gc`; `jj aivs verify`.
Exit code = number of failures.
"""
import os, subprocess, sys

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AIVS = os.environ.get("AIVS_BIN", os.path.join(HERE, "target/release/aivs"))
UPSTREAM_JJ = os.environ.get("UPSTREAM_JJ", os.path.expanduser("~/.local/bin/jj.upstream"))
W = os.path.abspath(sys.argv[1])
HOME, M, R = os.path.join(W, "home"), os.path.join(W, "mnt"), os.path.join(W, "repo")
BIN = os.path.join(W, "bin")
FAILS, RESULTS = [], []
os.makedirs(BIN, exist_ok=True)
if not os.path.exists(os.path.join(BIN, "jj")):
    os.symlink(AIVS, os.path.join(BIN, "jj"))
CFG = os.path.join(W, "jj.toml")
with open(CFG, "w") as f:
    f.write('[ui]\npaginate = "never"\ncolor = "never"\n[user]\nname = "t"\nemail = "t@example.com"\n')
ENV = dict(os.environ, AIVS_HOME=HOME, JJ_CONFIG=CFG, PATH=BIN + ":" + os.environ["PATH"],
           GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.com", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.com")


def log(s):
    print(s, flush=True)


def check(name, cond, detail=""):
    RESULTS.append((name, bool(cond)))
    log(f"  {'ok  ' if cond else 'FAIL'} {name}" + ("" if cond else f" {str(detail)[-600:]}"))
    if not cond:
        FAILS.append(name)


def sh(cmd, cwd=R, check_rc=False):
    p = subprocess.run(cmd, shell=True, cwd=cwd, env=ENV, capture_output=True, text=True)
    if check_rc and p.returncode:
        raise RuntimeError(f"{cmd} in {cwd}: rc={p.returncode}\n{p.stdout}\n{p.stderr}")
    return p


def jj(args, ws=None, **kw):
    return sh("jj " + args, cwd=os.path.join(M, ws) if ws else R, **kw)


def ops_count():
    return len(jj("op log --no-graph -T 'id ++ \"\\n\"'", check_rc=True).stdout.split())


def wc_ok(ws):
    p = jj("st", ws)
    return p.returncode == 0 and "stale" not in p.stderr.lower(), p.stdout + p.stderr


def main():
    log("== setup: colocated repo, `jj aivs init`")
    os.makedirs(R)
    sh("git init -q && mkdir -p src && for i in $(seq 1 30); do echo line$i > src/f$i.txt; done && echo top > README "
       "&& git add -A && git commit -qm init", check_rc=True)
    jj("git init --colocate", check_rc=True)
    jj(f"aivs init --home {HOME} --mnt {M}", check_rc=True)
    alias = jj("config get \"revset-aliases.'builtin_log()'\"").stdout
    check("init sets the aivs builtin_log() alias", "working_copies()" in alias, alias)

    log("== batch registration")
    n0 = ops_count()
    p = jj("workspace add w --count 20")
    check("workspace add w --count 20 succeeds", p.returncode == 0, p.stderr)
    check("... in one operation", ops_count() == n0 + 1, ops_count())
    lst = jj("workspace list", check_rc=True).stdout
    check("all 20 are jj workspaces", all(f"w{i}:" in lst for i in range(1, 21)), lst)
    bad = [i for i in range(1, 21) if not wc_ok(f"w{i}")[0]]
    check("jj st works in all of them (not stale)", not bad, bad)
    check("their files are the base's", open(os.path.join(M, "w7/src/f3.txt")).read() == "line3\n")
    st = [sh("git status --porcelain", cwd=os.path.join(M, f"w{i}")).stdout for i in (1, 10, 20)]
    check("git status clean in w1, w10, w20", st == ["", "", ""], st)
    wt = sh("git worktree list", check_rc=True).stdout
    check("git worktree list has them", all(os.path.join(M, f"w{i}") in wt for i in (1, 20)), wt)
    p = jj("workspace add w --count 3 --start 21")
    check("--start 21: w21..w23", p.returncode == 0 and os.path.isdir(os.path.join(M, "w23/src")), p.stderr)
    n1 = ops_count()
    p = jj("workspace add w --count 3 --start 23")
    check("clash (w23 exists) refused", p.returncode != 0 and "w23" in p.stderr, p.stderr)
    check("... nothing created (no w24/w25, no operation)", not os.path.exists(os.path.join(M, "w24"))
          and not os.path.exists(os.path.join(M, "w25")) and ops_count() == n1)
    p = jj("workspace add v --count 2 -r @")
    check("-r with --count refused", p.returncode != 0 and not os.path.exists(os.path.join(M, "v1")), p.stderr)
    p = jj("workspace add nc --count 2 --no-colocate")
    check("--no-colocate batch: jj workspaces without git worktree", p.returncode == 0
          and not os.path.exists(os.path.join(M, "nc1/.git")) and wc_ok("nc2")[0], p.stderr)

    log("== default jj log")
    out = jj("log", "w1", check_rc=True).stdout
    check("w1's log hides untouched w2..w23 @", "w1@" in out and "w2@" not in out and "w15@" not in out, out)
    with open(os.path.join(M, "w2/new.txt"), "w") as f:
        f.write("x\n")
    jj("st", "w2", check_rc=True)
    out = jj("log", "w1", check_rc=True).stdout
    check("w2's @ shows once it has changes", "w2@" in out, out)
    jj("describe -m 'plan' ", "w3", check_rc=True)
    out = jj("log", "w1", check_rc=True).stdout
    check("w3's @ shows once described", "w3@" in out, out)
    out = jj("log -r 'working_copies()'", "w1", check_rc=True).stdout
    check("working_copies() still lists all", all(f"w{i}@" in out for i in (4, 15, 23)), out)

    log("== op-log pruning")
    for k, v in (("aivs.op-log.max-size", os.environ.get("OPLOG_MAX", "'40K'")), ("aivs.op-log.min-ops", "10"), ("aivs.op-log.gc-grace", "0")):
        jj(f"config set --repo {k} {v}", check_rc=True)
    # w20: idle from now on; w6: @ described from another workspace (tree unchanged);
    # w7: @ rewritten from another workspace (tree changed): genuinely stale, as upstream.
    pruned = 0
    expect = {}
    for i in range(60):
        ws = f"w{8 + i % 10}"
        with open(os.path.join(M, ws, f"e{i}.txt"), "w") as f:
            f.write(f"{i}\n")
        p = jj(f"describe -m 'step {i}'", ws)
        if p.returncode:
            check(f"describe in {ws}", False, p.stderr)
            break
        pruned += "Pruned the operation log" in p.stderr
        expect[ws] = f"step {i}"
        if i == 5:
            jj("describe -r w6@ -m 'described from w1'", "w1", check_rc=True)
            jj("restore --from w2@ --into w7@ new.txt", "w1", check_rc=True)  # w7@'s tree changes: w7 stale
    check("pruned automatically", pruned >= 1, pruned)
    n = ops_count()
    check(f"op log bounded ({n} operations)", n <= 60, n)
    views = os.path.join(R, ".jj/repo/op_store/views")
    vb = sum(os.path.getsize(os.path.join(views, x)) for x in os.listdir(views))
    check(f"views bounded ({vb} B)", vb <= 3 * 40 * 1024, vb)
    bad = [w for w in [f"w{i}" for i in range(1, 24) if i != 7] + ["nc1"] if not wc_ok(w)[0]]
    check("every workspace works without update-stale", not bad, [(w, wc_ok(w)[1]) for w in bad[:2]])
    out = jj("log -r @ --no-graph -T description", "w6").stdout
    check("w6 sees its @ described from w1", "described from w1" in out, out)
    good = all(jj("log -r @ --no-graph -T description", ws).stdout.strip() == d for ws, d in expect.items())
    check("every workspace's @ is what it did last", good)
    last = "w" + str(8 + 59 % 10)
    p = jj("undo", last)
    out = jj("log -r @ --no-graph -T description", last).stdout.strip()
    check("jj undo works", p.returncode == 0 and out == "step 49", (p.stderr, out))
    # Without a terminal jj runs in agent mode, which repairs a stale working copy by itself
    # (tests/agent_native.py); turn that off here to see the upstream error.
    p = jj("--config aivs.auto-update-stale=false st", "w7")
    check("w7 (its @ rewritten elsewhere) is stale, as upstream", p.returncode != 0 and "stale" in p.stderr.lower(), p.stdout + p.stderr)
    p = jj("workspace update-stale", "w7")
    check("update-stale fixes w7", p.returncode == 0 and wc_ok("w7")[0] and os.path.exists(os.path.join(M, "w7/new.txt")), p.stderr)
    p = jj("op log --no-graph -T 'if(root, \"ROOT\", \"op\") ++ \"\\n\"'")
    check("op log ends at the root operation", p.returncode == 0 and p.stdout.split() [-1:] == ["ROOT"] and p.stdout.count("ROOT") == 1, p.stdout[-200:] + p.stderr)
    if os.path.exists(UPSTREAM_JJ):
        ok = all(subprocess.run([UPSTREAM_JJ] + a, cwd=R, env=ENV, capture_output=True).returncode == 0
                 for a in (["op", "log"], ["log"], ["st"], ["workspace", "list"]))
        check("upstream jj reads the pruned repo", ok)
    p = jj("aivs op-prune --dry-run")
    check("jj aivs op-prune --dry-run", p.returncode == 0 and "Would keep" in p.stderr, p.stderr)
    p = jj("aivs op-prune --max-size 1 --min-ops 3")
    check("jj aivs op-prune to 3 operations (+ pinned ones)", p.returncode == 0 and ops_count() <= 8, (p.stderr, ops_count()))
    bad = [w for w in [f"w{i}" for i in range(1, 24)] if not wc_ok(w)[0]]
    check("... every workspace still works", not bad, bad)
    p = jj("util gc --expire=now")
    check("jj util gc", p.returncode == 0, p.stderr)
    check("jj st after util gc", wc_ok("w9")[0] and jj("st").returncode == 0)
    p = jj("aivs verify")
    check("aivs verify", p.returncode == 0, p.stderr[-300:])
    jj("aivs umount")


try:
    main()
except Exception as e:
    check("no exception", False, repr(e))
    sh(f"fusermount3 -uz {M}")
log(f"\n{len(RESULTS) - len(FAILS)} / {len(RESULTS)} checks passed")
log(f"RESULT: {len(RESULTS) - len(FAILS)}/{len(RESULTS)} checks passed")
sys.exit(len(FAILS))
