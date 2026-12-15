#!/usr/bin/env python3
"""Agent-native jj (tests/agent-native.sh runs this): no prompts, JSON output and errors, automatic
stale-workspace recovery, `jj aivs overlap`, `jj land`.

Every jj call runs without a terminal (stdin = /dev/null, output captured), which is how agents run
it, and with a timeout: a call that hangs is a failure, never a stuck test. The binary under test is
`target/release/aivs` (AIVS_BIN), used as `jj` through a symlink; the jj config is isolated under the
work dir. The aivs part uses a git-colocated repo with aivs workspaces (namespace mode is not needed:
nothing here runs `workspace run`).
"""
import json, os, pty, shutil, subprocess, sys, threading, time

W = sys.argv[1]
HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
AIVS = os.environ.get("AIVS_BIN", os.path.join(HERE, "target/release/aivs"))
BIN = os.path.join(W, "bin")
os.makedirs(BIN, exist_ok=True)
os.makedirs(os.path.join(W, "config/jj"), exist_ok=True)
if not os.path.exists(os.path.join(BIN, "jj")):
    os.symlink(AIVS, os.path.join(BIN, "jj"))
CFG = os.path.join(W, "config/jj/config.toml")
# A config that would hang a no-terminal run if anything opened it: editors and pager that sleep.
open(CFG, "w").write(
    '[user]\nname = "Test"\nemail = "test@example.com"\n'
    '[ui]\ncolor = "never"\npaginate = "auto"\npager = ["sleep", "120"]\n'
    'editor = ["sleep", "120"]\ndiff-editor = ["sleep", "120"]\nmerge-editor = ["sleep", "120"]\n'
)
ENV = dict(os.environ, PATH=BIN + ":" + os.environ["PATH"], XDG_CONFIG_HOME=os.path.join(W, "config"), JJ_CONFIG=CFG)
for k in ("AIVS_HOME", "AIVS_MNT", "AIVS_WORKSPACE", "AIVS_MODE", "AIVS_AGENT", "AIVS_OVERLAP_WARNING", "JJ_EDITOR", "EDITOR", "VISUAL"):
    ENV.pop(k, None)
TIMEOUT = 60
RESULTS, FAILS = [], []


def log(s):
    print(s, flush=True)


def check(name, cond, detail=""):
    RESULTS.append(name)
    if cond:
        log(f"  ok   {name}")
    else:
        FAILS.append(name)
        log(f"  FAIL {name}\n       {str(detail)[:2500]}")


class R:
    def __init__(self, rc, out, err, secs):
        self.returncode, self.stdout, self.stderr, self.secs = rc, out, err, secs

    def json(self):
        return json.loads(self.stdout)

    def err(self):
        """The JSON error document on stderr ({} if there is none)."""
        try:
            return json.loads(self.stderr.strip().splitlines()[-1]).get("error", {})
        except Exception:
            return {}


def run(*cmd, cwd, env=None, ok=True, timeout=TIMEOUT):
    t0 = time.time()
    try:
        p = subprocess.run(cmd, cwd=cwd, env=env or ENV, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired as e:
        raise RuntimeError(f"HANG: {cmd} in {cwd} did not finish within {timeout}s\n{e.stdout}\n{e.stderr}")
    r = R(p.returncode, p.stdout, p.stderr, time.time() - t0)
    if ok and r.returncode != 0:
        raise RuntimeError(f"{cmd} in {cwd}: rc={r.returncode}\n{r.stdout}\n{r.stderr}")
    return r


def jj(*a, cwd, ok=True, env=None, timeout=TIMEOUT):
    return run("jj", *a, cwd=cwd, ok=ok, env=env, timeout=timeout)


def git(*a, cwd):
    return run("git", *a, cwd=cwd).stdout


def write(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(data)


def read(path):
    with open(path) as f:
        return f.read()


def is_json(s):
    try:
        json.loads(s)
        return True
    except Exception:
        return False


def commit_id(rev, cwd):
    return jj("log", "--no-graph", "-r", rev, "-T", "commit_id", cwd=cwd).stdout.strip()


def op_head(cwd):
    return jj("--ignore-working-copy", "op", "log", "--no-graph", "-n1", "-T", "id", cwd=cwd).stdout.strip()


# ---------------------------------------------------------------- plain repo (no aivs)
P = os.path.join(W, "plain")


def setup_plain():
    os.makedirs(P)
    jj("git", "init", P, cwd=W)
    write(f"{P}/a.txt", "a\n")
    write(f"{P}/b.txt", "b1\nb2\nb3\n")
    jj("commit", "-m", "base", cwd=P)
    jj("bookmark", "create", "main", "-r", "@-", cwd=P)


def t_no_prompts():
    log("== 1. no prompts: every interactive command fails at once with a usable suggestion")
    cases = [
        (["describe"], "jj describe -m"),
        (["commit"], "jj commit -m"),
        (["new", "--edit"], None),
        (["split", "a.txt"], "-m"),
        (["squash", "-i", "--into", "@-"], "jj squash"),
        (["commit", "-i"], "jj commit"),
        (["diffedit"], "jj restore"),
        (["restore", "-i"], "jj restore"),
        (["config", "edit", "--user"], "jj config set --user"),
        # --config after the subcommand (regression: this once made the editor block re-execute forever)
        (["split", "--config=user.name=Other", "a.txt"], "-m"),
        (["squash", "-i", "--config", "user.email=o@x", "--into", "@-"], "jj squash"),
    ]
    write(f"{P}/a.txt", "a changed\n")
    for args, sugg in cases:
        try:
            r = jj(*args, cwd=P, ok=False, timeout=20)
        except RuntimeError as e:
            check(f"jj {' '.join(args)}: does not hang (stdin closed, editor/pager configured to sleep)", False, e)
            continue
        e = r.err()
        if args == ["new", "--edit"]:
            # `new --edit` is a real option (edit the new commit); it opens no editor.
            check("jj new --edit: no editor needed, succeeds", r.returncode == 0, r.stderr)
            jj("undo", cwd=P)
            continue
        good = r.returncode == 4 and e.get("code") == "interaction_required" and r.secs < 15
        if sugg:
            good = good and sugg in (e.get("suggested_command") or "")
        check(f"jj {' '.join(args)}: exit 4 interaction_required in {r.secs:.1f}s, suggests `{e.get('suggested_command')}`", good, r.stderr)
    # The editor from JJ_EDITOR / EDITOR is blocked too.
    env = dict(ENV, JJ_EDITOR="sleep 120", EDITOR="sleep 120")
    r = jj("describe", cwd=P, ok=False, env=env, timeout=20)
    check("JJ_EDITOR=sleep: jj describe still fails at once", r.returncode == 4 and r.err().get("code") == "interaction_required", r.stderr)
    # The message says what to do; the human hint is there too.
    e = jj("describe", cwd=P, ok=False).err()
    check("error JSON has message, hint, suggested_command, category, exit_code",
          all(e.get(k) for k in ("message", "hint", "suggested_command", "category")) and e.get("exit_code") == 4, e)
    # -m works
    jj("describe", "-m", "described without an editor", cwd=P)
    check("jj describe -m works in agent mode", "described without an editor" in jj("log", "--no-graph", "-r", "@", "-T", "description", cwd=P).stdout)


def t_pager_and_tty():
    log("== 1b. pager off in agent mode, even with a terminal on stdout")
    # AIVS_AGENT=1 with stdout on a pseudo-terminal: upstream would start the (sleeping) pager.
    m, s = pty.openpty()
    t0 = time.time()
    p = subprocess.Popen(["jj", "log", "-r", "::"], cwd=P, env=dict(ENV, AIVS_AGENT="1"), stdin=subprocess.DEVNULL, stdout=s, stderr=s)
    os.close(s)
    buf = b""
    try:
        p.wait(timeout=20)
        while True:
            try:
                d = os.read(m, 65536)
            except OSError:
                break
            if not d:
                break
            buf += d
    except subprocess.TimeoutExpired:
        p.kill()
    os.close(m)
    check(f"AIVS_AGENT=1 + terminal stdout: jj log prints directly, no pager ({time.time() - t0:.1f}s)",
          p.returncode == 0 and b"base" in buf, buf[-500:])
    # AIVS_AGENT=0 forces agent mode off even without a terminal: the configured editor runs.
    ed = os.path.join(W, "fake-editor.sh")
    write(ed, '#!/bin/sh\nprintf "from the editor\\n" > "$1"\n')
    os.chmod(ed, 0o755)
    r = jj("--config", f"ui.editor={ed}", "describe", cwd=P, env=dict(ENV, AIVS_AGENT="0"), ok=False)
    desc = jj("log", "--no-graph", "-r", "@", "-T", "description", cwd=P).stdout
    check("AIVS_AGENT=0: upstream behaviour (the editor runs)", r.returncode == 0 and "from the editor" in desc, r.stderr + desc)
    r = jj("log", "-r", "nope", cwd=P, env=dict(ENV, AIVS_AGENT="0"), ok=False)
    check("AIVS_AGENT=0: errors are plain text", r.returncode == 1 and not r.stderr.lstrip().startswith("{") and "nope" in r.stderr, r.stderr)


def t_errors():
    log("== 2a. errors as JSON on stderr, stable codes and exit statuses")
    cases = [
        (["log", "-r", "nope"], P, "revision_not_found", 7),
        (["log", "--bogus-flag"], P, "invalid_arguments", 2),
        (["bookmark", "rename", "no-such-bookmark", "x"], P, "bookmark_not_found", 7),
        (["--config", "not-a-key-value", "st"], P, "config_error", None),
        (["status"], W, "not_a_repo", None),
        (["file", "show", "-r", "@", "no-such-file"], P, None, None),
        (["log", "-r", "all("], P, "invalid_revset", None),
        (["edit", "root()"], P, "immutable_commit", None),
    ]
    for args, cwd, code, rc in cases:
        r = jj(*args, cwd=cwd, ok=False)
        e = r.err()
        good = r.returncode != 0 and bool(e.get("code")) and r.stdout == "" and e.get("exit_code") == r.returncode
        if code:
            good = good and e.get("code") == code
        if rc:
            good = good and r.returncode == rc
        check(f"jj {' '.join(args)}: {e.get('code')} exit {r.returncode}", good, r.stderr)
    r = jj("log", "-r", "nope", "--json", cwd=P, env=dict(ENV, AIVS_AGENT="0"), ok=False)
    check("--json without agent mode: error is JSON too", r.err().get("code") == "revision_not_found", r.stderr)


def t_json():
    log("== 2b. --json: one JSON document on stdout")
    write(f"{P}/a.txt", "a json\n")
    write(f"{P}/new.txt", "new\n")
    os.remove(f"{P}/b.txt")
    st = jj("st", "--json", cwd=P)
    d = st.json() if is_json(st.stdout) else {}
    ch = {c["path"]: c["status"] for c in d.get("changes", [])}
    check("status --json: workspace, working_copy, parents, changes",
          d.get("workspace") == "default" and d.get("working_copy", {}).get("commit_id") and d.get("parents")
          and ch == {"a.txt": "modified", "new.txt": "added", "b.txt": "removed"}, st.stdout)
    lg = jj("log", "--json", "-r", "::@", cwd=P)
    d = lg.json() if is_json(lg.stdout) else {}
    cs = d.get("commits", [])
    check("log --json: commits with commit_id, change_id, description, parents",
          len(cs) >= 2 and all("commit_id" in c and "change_id" in c and "description" in c and "parents" in c for c in cs), lg.stdout[:800])
    check("log --json: bookmarks and working_copies", any("main" in [b.get("name") if isinstance(b, dict) else b for b in c.get("bookmarks", [])] for c in cs)
          and any(c.get("working_copies") for c in cs), lg.stdout[:1500])
    df = jj("diff", "--json", cwd=P)
    d = df.json() if is_json(df.stdout) else {}
    files = {f["path"]: f for f in d.get("files", [])}
    check("diff --json: per-file status and line counts", set(files) == {"a.txt", "new.txt", "b.txt"}
          and files["b.txt"]["removed"] == 3 and files["new.txt"]["added"] == 1 and d.get("total", {}).get("files") == 3, df.stdout)
    df = jj("diff", "--json", "--name-only", cwd=P)
    check("diff --json --name-only: file list", is_json(df.stdout) and sorted(f["path"] for f in df.json()["files"]) == ["a.txt", "b.txt", "new.txt"], df.stdout)
    df = jj("diff", "--json", "--stat", cwd=P)
    check("diff --json --stat: same document", is_json(df.stdout) and len(df.json()["files"]) == 3, df.stdout)
    ol = jj("op", "log", "--json", "-n", "3", cwd=P)
    d = ol.json() if is_json(ol.stdout) else {}
    check("op log --json: operations with id, description, time", len(d.get("operations", [])) == 3
          and all("id" in o and "description" in o for o in d["operations"]), ol.stdout[:800])
    wl = jj("workspace", "list", "--json", cwd=P)
    d = wl.json() if is_json(wl.stdout) else {}
    check("workspace list --json", [w["name"] for w in d.get("workspaces", [])] == ["default"] and d["workspaces"][0]["current"], wl.stdout)
    bl = jj("bookmark", "list", "--json", cwd=P)
    d = bl.json() if is_json(bl.stdout) else {}
    check("bookmark list --json", [b["name"] for b in d.get("bookmarks", [])] == ["main"] and d["bookmarks"][0]["commit_id"], bl.stdout)
    g = jj("new", "-m", "generic", "--json", cwd=P)
    d = g.json() if is_json(g.stdout) else {}
    check("other commands with --json: {ok, command, operation, working_copy, messages}",
          d.get("ok") is True and d.get("operation") and d.get("working_copy", {}).get("commit_id"), g.stdout)
    check("--json output is exactly one document (stdout has nothing else)", all(is_json(x.stdout) for x in (st, lg, ol, wl, bl, g)))
    # conflicts
    jj("new", "main", "-m", "side1", cwd=P)
    write(f"{P}/a.txt", "side 1\n")
    jj("bookmark", "create", "side1", "-r", "@", cwd=P)
    jj("new", "main", "-m", "side2", cwd=P)
    write(f"{P}/a.txt", "side 2\n")
    jj("new", "side1", "@", "-m", "merge", cwd=P)
    rl = jj("resolve", "--list", "--json", cwd=P)
    d = rl.json() if is_json(rl.stdout) else {}
    check("resolve --list --json: conflicted paths", [c["path"] for c in d.get("conflicts", [])] == ["a.txt"], rl.stdout + rl.stderr)
    st = jj("st", "--json", cwd=P).json()
    check("status --json lists conflicts", [c["path"] for c in st.get("conflicts", [])] == ["a.txt"], st)
    r = jj("resolve", cwd=P, ok=False, timeout=20)
    check("jj resolve (merge editor) fails at once with a --tool suggestion",
          r.returncode == 4 and ":ours" in (r.err().get("suggested_command") or ""), r.stderr)
    jj("new", "main", cwd=P)


def t_stale_plain():
    log("== 3. stale working copy: automatic, lossless recovery (plain workspaces)")
    ws2 = os.path.join(W, "plain-ws2")
    jj("workspace", "add", "--name", "ws2", "-r", "main", ws2, cwd=P)
    write(f"{ws2}/a.txt", "ws2 edit, never snapshotted\n")
    write(f"{ws2}/fresh.txt", "new file, never snapshotted\n")
    jj("st", cwd=ws2)  # snapshot what is there so far
    write(f"{ws2}/later.txt", "written after the last snapshot\n")
    write(f"{ws2}/a.txt", "ws2 edit, changed again after the snapshot\n")
    # Another workspace rewrites ws2's working-copy commit (moves a file into it): ws2 is now stale.
    write(f"{P}/from-default.txt", "moved into ws2@ by default\n")
    jj("squash", "--into", "ws2@", "from-default.txt", cwd=P)
    jj("describe", "ws2@", "-m", "described from default", cwd=P)
    r = jj("st", "--json", cwd=ws2)
    d = r.json() if is_json(r.stdout) else {}
    check("st --json in the stale workspace succeeds, stale_recovered = true", d.get("stale_recovered") is True and d.get("stale_recovery"), r.stdout + r.stderr)
    check("no unsnapshotted data lost: files on disk", read(f"{ws2}/later.txt") == "written after the last snapshot\n"
          and read(f"{ws2}/a.txt") == "ws2 edit, changed again after the snapshot\n" and read(f"{ws2}/fresh.txt") == "new file, never snapshotted\n")
    ch = {c["path"] for c in d.get("changes", [])}
    check("... and in @ (a.txt, fresh.txt, later.txt)", {"a.txt", "fresh.txt", "later.txt"} <= ch, d.get("changes"))
    check("... together with the other workspace's change (from-default.txt on disk and in @)", "from-default.txt" in ch
          and read(f"{ws2}/from-default.txt") == "moved into ws2@ by default\n", d.get("changes"))
    desc = jj("log", "--no-graph", "-r", "ws2@", "-T", "description", cwd=P).stdout
    check("the other workspace's rewrite is kept (description)", "described from default" in desc, desc)
    dv = jj("log", "--no-graph", "-r", "divergent()", "-T", "commit_id ++ \"\\n\"", cwd=P).stdout.strip()
    check("no divergent leftovers", dv == "", dv)
    # Human mode prints a note.
    write(f"{P}/x2.txt", "x2\n")
    jj("squash", "--into", "ws2@", "x2.txt", cwd=P)
    write(f"{ws2}/later.txt", "edit 3\n")
    r = jj("st", cwd=ws2, env=dict(ENV, AIVS_AGENT="0", ), ok=False)
    check("human mode: stale is an error as upstream unless aivs.auto-update-stale is set", r.returncode != 0 and "stale" in r.stderr, r.stderr)
    r = jj("--config", "aivs.auto-update-stale=true", "st", cwd=ws2, env=dict(ENV, AIVS_AGENT="0"))
    check("human mode + aivs.auto-update-stale=true: recovered with a note", "updated it automatically" in r.stderr and read(f"{ws2}/later.txt") == "edit 3\n", r.stderr)
    # Agent mode with recovery turned off: a clear error.
    write(f"{P}/x3.txt", "x3\n")
    jj("squash", "--into", "ws2@", "x3.txt", cwd=P)
    r = jj("--config", "aivs.auto-update-stale=false", "st", cwd=ws2, ok=False)
    e = r.err()
    check("aivs.auto-update-stale=false: working_copy_stale error suggesting update-stale",
          e.get("code") == "working_copy_stale" and "update-stale" in (e.get("suggested_command") or ""), r.stderr)
    jj("workspace", "update-stale", cwd=ws2)
    jj("workspace", "forget", "ws2", cwd=P)


# ---------------------------------------------------------------- colocated aivs repo
A = os.path.join(W, "repo")
MNT = os.path.join(A, ".jj/aivs/mnt")


def ws(n):
    return os.path.join(MNT, n)


def setup_aivs():
    os.makedirs(A)
    run("git", "init", "-q", "-b", "main", cwd=A)
    for i in range(20):
        write(f"{A}/src/mod{i}.rs", f"pub fn f{i}() -> u32 {{ {i} }}\n")
    write(f"{A}/shared.txt", "".join(f"line {i}\n" for i in range(1, 11)))
    write(f"{A}/README.md", "demo\n")
    write(f"{A}/.gitignore", "target/\n")
    write(f"{A}/target/out.bin", "build output\n")
    run("git", "add", "-A", cwd=A)
    run("git", "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init", cwd=A)
    jj("git", "init", "--colocate", cwd=A)
    jj("bookmark", "track", "main", "--remote", "git", cwd=A, ok=False)
    jj("aivs", "init", cwd=A)


def add_ws(*names):
    for n in names:
        jj("workspace", "add", n, "-r", "main", cwd=A)


def t_stale_aivs():
    log("== 3b. stale recovery in an aivs workspace")
    add_ws("s1")
    write(f"{ws('s1')}/README.md", "edited in s1\n")
    write(f"{ws('s1')}/s1-new.txt", "s1\n")
    write(f"{A}/from-default.txt", "x\n")
    jj("squash", "--into", "s1@", "from-default.txt", cwd=A)
    r = jj("st", "--json", cwd=ws("s1"))
    d = r.json()
    ch = {c["path"] for c in d.get("changes", [])}
    check("aivs workspace: stale recovered, unsnapshotted edits kept", d.get("stale_recovered") and {"README.md", "s1-new.txt"} <= ch
          and read(f"{ws('s1')}/README.md") == "edited in s1\n", r.stdout + r.stderr)
    jj("workspace", "forget", "s1", cwd=A)


def overlap_doc(cwd, *extra):
    r = jj("aivs", "overlap", "--json", *extra, cwd=cwd)
    return r.json()


def t_overlap():
    log("== 4. overlap: 3 workspaces edit the same file")
    add_ws("o1", "o2", "o3")
    for i, n in enumerate(("o1", "o2", "o3")):
        p = read(f"{ws(n)}/shared.txt").splitlines(keepends=True)
        p[i * 3] = f"changed by {n}\n"
        write(f"{ws(n)}/shared.txt", "".join(p))
        write(f"{ws(n)}/only-{n}.txt", n)
        write(f"{ws(n)}/target/build-{n}.o", "ignored output")
    write(f"{ws('o1')}/src/mod1.rs", "pub fn f1() -> u32 { 100 }\n")
    write(f"{ws('o2')}/src/mod1.rs", "pub fn f1() -> u32 { 200 }\n")
    d = overlap_doc(A)
    ov = {o["path"]: sorted(w["name"] for w in o["workspaces"]) for o in d["overlaps"]}
    check("live edits (not yet snapshotted): shared.txt by o1,o2,o3; src/mod1.rs by o1,o2; nothing else",
          ov == {"shared.txt": ["o1", "o2", "o3"], "src/mod1.rs": ["o1", "o2"]} and d["daemon"], d)
    kinds = {w["kind"] for o in d["overlaps"] for w in o["workspaces"]}
    check("... reported as live", kinds == {"live"}, kinds)
    d = overlap_doc(A, "--ws", "o3")
    check("--ws o3: only the files o3 shares", [o["path"] for o in d["overlaps"]] == ["shared.txt"] and d["workspace_changes"], d)
    r = jj("aivs", "overlap", cwd=A)
    check("human output names the files and workspaces", "shared.txt" in r.stdout and "o1" in r.stdout and "o3" in r.stdout, r.stdout)
    r = jj("aivs", "overlap", "--ws", "o3", "--exit-code", cwd=A, ok=False)
    check("--exit-code: exit 1 with overlap_found", r.returncode == 1 and r.err().get("code") == "overlap_found", r.stderr)
    for n in ("o1", "o2", "o3"):
        jj("describe", "-m", f"work in {n}", cwd=ws(n))
    d = overlap_doc(A)
    ov = {o["path"]: {w["name"]: w["kind"] for w in o["workspaces"]} for o in d["overlaps"]}
    check("after snapshots: same overlaps, now committed", set(ov) == {"shared.txt", "src/mod1.rs"}
          and all(k.startswith("committed") for v in ov.values() for k in v.values()), d)
    d2 = overlap_doc(A)
    check("second run uses the per-workspace cache (no tree diffs)", d2["stats"]["tree_diffs"] == 0 and d2["stats"]["cache_hits"] >= 3, d2["stats"])
    # jj status warning (opt-in)
    r = jj("st", cwd=ws("o3"), env=dict(ENV, AIVS_OVERLAP_WARNING="1"))
    check("AIVS_OVERLAP_WARNING=1: jj status prints a one-line warning", "also being changed in" in r.stderr and "shared.txt" in r.stderr
          and len([l for l in r.stderr.splitlines() if "also being changed" in l]) == 1, r.stderr)
    r = jj("st", cwd=ws("o3"))
    check("... and nothing without it", "also being changed" not in r.stderr, r.stderr)
    r = jj("--config", "aivs.overlap-warning=true", "st", "--json", cwd=ws("o3"))
    check("status --json includes overlaps when enabled", [o["path"] for o in r.json().get("overlaps", [])] == ["shared.txt"], r.stdout)


def t_overlap_no_daemon():
    log("== 4b. overlap without the daemon: committed changes only")
    # Plain workspaces have no daemon at all: the plain repo exercises the fallback.
    pw = [os.path.join(W, f"plain-o{i}") for i in range(3)]
    for i, p in enumerate(pw):
        jj("workspace", "add", "--name", f"po{i}", "-r", "main", p, cwd=P)
        write(f"{p}/a.txt", f"po{i}\n")
        jj("describe", "-m", f"po{i}", cwd=p)
    write(f"{pw[1]}/b.txt", "po1 b\n")
    jj("st", cwd=pw[1])
    write(f"{pw[0]}/b.txt", "not snapshotted yet\n")  # only on disk: plain workspaces have no live set
    d = jj("aivs", "overlap", "--json", cwd=P).json()
    ov = {o["path"]: sorted(w["name"] for w in o["workspaces"]) for o in d["overlaps"]}
    check("plain workspaces: committed overlap found (a.txt by po0,po1,po2), b.txt not, daemon = false",
          ov.get("a.txt") == ["po0", "po1", "po2"] and "b.txt" not in ov and d["daemon"] is False, d)


def land(name, *extra, cwd=None, ok=True):
    return jj("land", name, "--json", *extra, cwd=cwd or A, ok=ok)


def git_state():
    return git("rev-parse", "main", cwd=A).strip(), git("status", "--porcelain", cwd=A), git("worktree", "list", "--porcelain", cwd=A)


def t_land():
    log("== 5. jj land")
    add_ws("l1")
    write(f"{ws('l1')}/feature-l1.txt", "one\n")
    jj("commit", "-m", "l1: first", cwd=ws("l1"))
    write(f"{ws('l1')}/feature-l1.txt", "one\ntwo\n")
    jj("commit", "-m", "l1: second", cwd=ws("l1"))
    old_main = commit_id("main", A)
    r = land("l1")
    d = r.json()
    new_main = commit_id("main", A)
    check("land l1: 2 commits landed, main moved", d["landed"] and len(d["commits"]) == 2 and d["trunk"]["old"] == old_main
          and d["trunk"]["new"] == new_main != old_main, r.stdout + r.stderr)
    check("main contains the work", jj("file", "show", "-r", "main", "feature-l1.txt", cwd=A).stdout == "one\ntwo\n")
    check("main is linear on top of the old main", commit_id("main--", A) == old_main)
    ws_names = [w["name"] for w in jj("workspace", "list", "--json", cwd=A).json()["workspaces"]]
    check("workspace l1 is gone (forgotten, released)", "l1" not in ws_names and d["removed"] and not os.path.exists(ws("l1")), ws_names)
    gmain, gst, gwt = git_state()
    check("git: branch main == jj main", gmain == new_main, (gmain, new_main))
    check("git: worktree l1 removed", "/l1\n" not in gwt + "\n" and "l1" not in gwt, gwt)
    check("git status clean in the main checkout", gst == "", gst)
    r = jj("land", "l1", cwd=A, ok=False)
    check("land of a missing workspace: workspace_not_found, exit 7", r.returncode == 7 and r.err().get("code") == "workspace_not_found", r.stderr)
    add_ws("e1")
    r = land("e1")
    check("land of a workspace with no changes: nothing landed, removed", r.json()["landed"] is False and r.json()["commits"] == [], r.stdout)
    # human output via the aivs alias, from inside the workspace
    add_ws("h1")
    write(f"{ws('h1')}/h1.txt", "h1\n")
    jj("describe", "-m", "h1 work", cwd=ws("h1"))
    r = jj("aivs", "land", cwd=ws("h1"))
    check("jj aivs land (no name: the current workspace), human output", "Landed 1 commit(s) from workspace h1 onto main" in r.stderr
          and jj("file", "show", "-r", "main", "h1.txt", cwd=A).stdout == "h1\n", r.stderr)
    # --keep
    add_ws("k1")
    write(f"{ws('k1')}/k1.txt", "k1\n")
    jj("describe", "-m", "k1 work", cwd=ws("k1"))
    r = land("k1", "--keep")
    k = jj("log", "--no-graph", "-r", "k1@", "-T", "empty ++ ' ' ++ parents.map(|c| c.commit_id())", cwd=A).stdout.split()
    check("--keep: workspace stays, its @ is a new empty commit on the new main", r.json()["landed"] and k[0] == "true" and k[1] == commit_id("main", A)
          and os.path.exists(ws("k1")) and read(f"{ws('k1')}/k1.txt") == "k1\n", (r.stdout, k))
    st = jj("st", cwd=ws("k1")).stdout
    check("--keep: the kept workspace is clean and not stale", "The working copy has no changes" in st, st)
    land("k1")


def t_land_conflict():
    log("== 5b. a land that conflicts changes nothing")
    add_ws("c1", "c2")
    for n in ("c1", "c2"):
        p = read(f"{ws(n)}/shared.txt").splitlines(keepends=True)
        p[0] = f"first line by {n}\n"
        write(f"{ws(n)}/shared.txt", "".join(p))
        write(f"{ws(n)}/{n}.txt", n)
        jj("describe", "-m", f"{n} work", cwd=ws(n))
    land("c1")
    jj("st", cwd=ws("c2"))
    before = (op_head(A), commit_id("main", A), commit_id("c2@", A), git_state())
    r = land("c2", ok=False)
    e = r.err()
    after = (op_head(A), commit_id("main", A), commit_id("c2@", A), git_state())
    check("conflicting land: exit 5, land_conflict, conflicted paths reported", r.returncode == 5 and e.get("code") == "land_conflict"
          and e.get("details", {}).get("paths") == ["shared.txt"], r.stderr)
    check("... nothing changed (operation, main, c2@, git branch, git status, worktrees)", before == after, (before, after))
    check("... the workspace is still there with its files", read(f"{ws('c2')}/c2.txt") == "c2" and "first line by c2" in read(f"{ws('c2')}/shared.txt"))
    check("... the error suggests how to resolve", "jj rebase" in (e.get("suggested_command") or ""), e)
    # resolve and land
    jj("rebase", "-b", "@", "-d", "main", cwd=ws("c2"))
    p = read(f"{ws('c2')}/shared.txt")
    write(f"{ws('c2')}/shared.txt", "first line by c1 and c2\n" + "".join(l + "\n" for l in p.splitlines() if l.startswith("line ")))
    r = land("c2")
    check("after resolving, the land succeeds", r.json()["landed"] and "first line by c1 and c2" in jj("file", "show", "-r", "main", "shared.txt", cwd=A).stdout, r.stdout)


def t_land_concurrent():
    log("== 5c. concurrent lands")
    names = [f"p{i}" for i in range(6)]
    add_ws(*names)
    for n in names:
        write(f"{ws(n)}/{n}.txt", n + "\n")
        jj("describe", "-m", f"{n} work", cwd=ws(n))
    old = commit_id("main", A)
    res = {}

    def go(n):
        try:
            res[n] = land(n, cwd=ws(n), ok=False)
        except Exception as e:
            res[n] = e

    th = [threading.Thread(target=go, args=(n,)) for n in names]
    t0 = time.time()
    for t in th:
        t.start()
    for t in th:
        t.join()
    secs = time.time() - t0
    oks = [n for n in names if isinstance(res[n], R) and res[n].returncode == 0]
    check(f"6 concurrent lands (each from its own workspace): all succeeded in {secs:.1f}s", len(oks) == 6,
          {n: (r.stderr if isinstance(r, R) else r) for n, r in res.items()})
    files = jj("file", "list", "-r", "main", cwd=A).stdout.split()
    check("main has every workspace's file", all(f"{n}.txt" in files for n in names), files)
    chain = jj("log", "--no-graph", "-r", f"{old}..main", "-T", "description.first_line() ++ \"\\n\"", cwd=A).stdout.split("\n")
    check("history is linear: 6 commits between the old and new main", len([c for c in chain if c]) == 6, chain)
    bl = jj("bookmark", "list", "--json", "main", cwd=A).json()["bookmarks"][0]
    check("main is not conflicted", not bl["conflict"], bl)
    gmain, gst, gwt = git_state()
    check("git main == jj main, git status clean, worktrees removed", gmain == commit_id("main", A) and gst == ""
          and not any(f"/{n}\n" in gwt + "\n" for n in names), (gmain, gst, gwt))
    waits = sorted(res[n].json().get("lock_wait_ms", 0) for n in oks)
    log(f"    land lock waits (ms): {waits}")


def t_land_concurrent_conflict():
    log("== 5e. two conflicting lands at the same time, while other jj commands run")
    add_ws("q1", "q2", "busy")
    for n in ("q1", "q2"):
        write(f"{ws(n)}/README.md", f"README rewritten by {n}\n")
        jj("describe", "-m", f"{n} readme", cwd=ws(n))
    old = commit_id("main", A)
    res, stop, started = {}, threading.Event(), threading.Event()

    def go(n):
        res[n] = land(n, cwd=ws(n), ok=False)

    def busy():
        # Unrelated commands in other workspaces keep creating operations meanwhile.
        i = 0
        while not stop.is_set() or i < 10:
            if i == 3:
                started.set()
            write(f"{ws('busy')}/busy.txt", f"{i}\n")
            jj("describe", "-m", f"busy {i}", cwd=ws("busy"), ok=False)
            jj("st", cwd=A, ok=False)
            i += 1
        res["busy"] = i

    b = threading.Thread(target=busy)
    b.start()
    started.wait(30)
    th = [threading.Thread(target=go, args=(n,)) for n in ("q1", "q2")]
    for t in th:
        t.start()
    for t in th:
        t.join()
    stop.set()
    b.join()
    rcs = sorted((res[n].returncode, n) for n in ("q1", "q2"))
    won, lost = rcs[0][1], rcs[1][1]
    check("exactly one land succeeds, the other reports land_conflict (exit 5)", rcs[0][0] == 0 and rcs[1][0] == 5
          and res[lost].err().get("code") == "land_conflict", {n: res[n].stderr for n in ("q1", "q2")})
    check("main moved by exactly the winner's commit", commit_id("main-", A) == old
          and jj("file", "show", "-r", "main", "README.md", cwd=A).stdout == f"README rewritten by {won}\n")
    check("the loser's workspace is untouched", os.path.exists(ws(lost)) and read(f"{ws(lost)}/README.md") == f"README rewritten by {lost}\n")
    bl = jj("bookmark", "list", "--json", "main", cwd=A).json()["bookmarks"][0]
    dv = jj("log", "--no-graph", "-r", "divergent()", "-T", "commit_id ++ \"\\n\"", cwd=A).stdout.strip()
    check(f"main not conflicted, no divergent commits ({res['busy']} concurrent describe/st rounds ran)", not bl["conflict"] and dv == "", (bl, dv))
    jj("workspace", "forget", lost, "busy", cwd=A)


def t_land_push():
    log("== 5d. land --push to a remote")
    bare = os.path.join(W, "remote.git")
    run("git", "init", "-q", "--bare", bare, cwd=W)
    jj("git", "remote", "add", "origin", bare, cwd=A)
    jj("git", "push", "--bookmark", "main", "--remote", "origin", cwd=A, ok=False)
    jj("bookmark", "track", "main", "--remote", "origin", cwd=A, ok=False)
    jj("git", "push", "--bookmark", "main", "--remote", "origin", cwd=A, ok=False)
    add_ws("u1")
    write(f"{ws('u1')}/u1.txt", "u1\n")
    jj("describe", "-m", "u1 work", cwd=ws("u1"))
    r = land("u1", "--push", "--remote", "origin", ok=False)
    d = r.json() if is_json(r.stdout) else {}
    remote = run("git", "rev-parse", "main", cwd=bare).stdout.strip()
    check("land --push: remote main == new main", r.returncode == 0 and d.get("pushed", {}).get("ok") and remote == commit_id("main", A), r.stdout + r.stderr)


def daemons():
    """aivs daemons serving this repo, and FUSE mounts on its mount point."""
    procs = run("pgrep", "-f", f"__aivs-daemon {A}/.jj/aivs ", cwd=W, ok=False).stdout.split()
    mounts = [l for l in read("/proc/mounts").splitlines() if l.split()[1] == MNT]
    return procs, mounts


def t_daemon_race():
    log("== 5f. many agents find the daemon stopped at the same time: exactly one starts it")
    jj("aivs", "umount", cwd=A)
    for _ in range(100):
        if not daemons()[0]:
            break
        time.sleep(0.05)
    names = [f"r{i}" for i in range(8)]
    res = {}

    def go(n):
        res[n] = jj("workspace", "add", n, "-r", "main", cwd=A, ok=False)

    th = [threading.Thread(target=go, args=(n,)) for n in names]
    for t in th:
        t.start()
    for t in th:
        t.join()
    procs, mounts = daemons()
    check("8 concurrent workspace adds with no daemon: all succeed", all(res[n].returncode == 0 for n in names),
          {n: res[n].stderr for n in names if res[n].returncode})
    check(f"... one daemon, one mount ({len(procs)} daemon(s), {len(mounts)} mount(s))", len(procs) == 1 and len(mounts) == 1, (procs, mounts))
    check("... every workspace is usable", all(os.path.exists(f"{ws(n)}/README.md") for n in names))
    jj("workspace", "forget", *names, cwd=A)


def t_cleanup_check():
    log("== aivs bookkeeping after all lands")
    r = jj("aivs", "verify", cwd=A, ok=False)
    check("aivs verify passes", r.returncode == 0, r.stdout + r.stderr)
    st = jj("aivs", "status", cwd=A).stdout
    left = [n for n in ("l1", "h1", "e1", "c1", "c2", "u1") + tuple(f"p{i}" for i in range(6)) if f" {n} " in st or f" {n}\n" in st]
    check("landed workspaces no longer hold aivs space", left == [], st)


def main():
    t0 = time.time()
    setup_plain()
    setup_aivs()
    tests = (t_no_prompts, t_pager_and_tty, t_errors, t_json, t_stale_plain, t_stale_aivs, t_overlap, t_overlap_no_daemon,
             t_land, t_land_conflict, t_land_concurrent, t_land_concurrent_conflict, t_land_push, t_daemon_race, t_cleanup_check)
    only = os.environ.get("ONLY")
    for t in tests:
        if only and t.__name__ not in only.split(","):
            continue
        try:
            t()
        except Exception as e:
            check(f"{t.__name__} raised", False, repr(e))
    log(f"\n{len(RESULTS) - len(FAILS)} / {len(RESULTS)} checks passed in {time.time() - t0:.1f} s")
    for f in FAILS:
        log(f"  FAILED: {f}")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
