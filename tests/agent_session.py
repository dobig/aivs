#!/usr/bin/env python3
"""Run a command like an agent harness that cleans up after its session: record the command's process
tree while it runs, and when it ends SIGKILL what is left of it, plus every process whose environment
holds the session's marker. Kills nothing else: only recorded descendants (same pid and start time)
and carriers of the marker, which the caller makes unique.
  agent_session.py <MARKER_NAME=unique value> <command...>
Prints the pids it killed."""
import os, signal, subprocess, sys, time

marker, cmd = sys.argv[1], sys.argv[2:]
name, value = marker.split("=", 1)
assert len(value) >= 16, "the marker must be unique"
env = dict(os.environ, **{name: value})
root = subprocess.Popen(cmd, env=env, start_new_session=True)


def table():
    out = subprocess.run(["ps", "-axo", "pid=,ppid=,lstart="], capture_output=True, text=True).stdout
    return {int(p): (int(pp), start) for p, pp, start in (l.split(None, 2) for l in out.splitlines())}


seen = {}
while root.poll() is None:
    t = table()
    if root.pid in t:
        seen[root.pid] = t[root.pid][1]
    grown = True
    while grown:
        grown = False
        for p, (pp, start) in t.items():
            if p not in seen and pp in seen and t.get(pp, (0, ""))[1] == seen[pp]:
                seen[p] = start
                grown = True
    time.sleep(0.03)
t = table()
kill = {p for p, start in seen.items() if p in t and t[p][1] == start}
for l in subprocess.run(["ps", "-axEwwo", "pid=,command="], capture_output=True, text=True, errors="replace").stdout.splitlines():
    p, rest = l.split(None, 1)
    if f" {marker}" in rest and int(p) in t and int(p) != os.getpid() and "agent_session.py" not in rest.split(" " + marker)[0]:
        kill.add(int(p))
for p in sorted(kill):
    try:
        os.kill(p, signal.SIGKILL)
        print("killed", p)
    except ProcessLookupError:
        pass
sys.exit(root.returncode)
