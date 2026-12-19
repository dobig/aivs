# jj for agents

AI agents, scripts and CI run jj with no terminal, often hundreds or thousands at once on one repo.
aivs makes jj behave well for them:

1. **It never waits for a human.** Commands that would open an editor or a prompt fail at once, and the
   error says which command to run instead.
2. **`--json` everywhere.** Each command prints one JSON document on stdout. Errors are one JSON object on
   stderr, and each category of error has its own fixed exit code.
3. **Stale workspaces repair themselves.** When another workspace rewrote this workspace's commit, the
   command updates the workspace and carries on. No edits are lost.
4. **`jj aivs overlap`** tells an agent early that another agent is editing the same files.
5. **`jj land`** merges a workspace into trunk in one step and cleans the workspace up. Many agents can
   land at the same time safely.

Everything here is on top of upstream jj. With a terminal (a human at a shell), jj behaves exactly as
upstream, except for the two new commands.

## Agent mode

| condition | agent mode |
|---|---|
| `AIVS_AGENT=1` (or `true`, `yes`, `on`) | on |
| `AIVS_AGENT=0` (or `false`, `no`, `off`) | off, even without a terminal |
| otherwise | on when stdin **or** stdout is not a terminal |

In agent mode:

* **No editors.** The text editor, the diff editor and the merge editor are replaced by a stub that exits
  at once. This holds even if `JJ_EDITOR`, `EDITOR`, `ui.editor`, `ui.diff-editor` or `ui.merge-editor`
  is set in any config file. jj reports the failure as an `interaction_required` error (exit code 4) with
  a suggested command:

  | command | suggested instead |
  |---|---|
  | `jj describe`, `jj commit`, `jj new --edit`, `jj split` (message) … | the same command with `-m "<message>"` |
  | `jj split` (choosing changes), `jj commit -i` | `… -m "<message>" <FILESETS>` |
  | `jj squash -i`, `jj restore -i`, `jj absorb -i` | the same command, without `-i`, with `<FILESETS>` |
  | `jj diffedit` | `jj restore --from <REVSET> --into @ <FILESETS>` |
  | `jj resolve` (no `--tool`) | `jj resolve --tool :ours <PATH>` (or edit the conflict markers) |
  | `jj config edit` | `jj config set --repo <name> <value>` |
  | anything that would prompt | the command with the choice passed as an argument |

  How it works: `JJ_EDITOR` (which beats every config file) and a default config layer point the editors
  at `jj __aivs-agent-stub`. If a config file sets a diff or merge editor and the command can open one,
  jj re-executes itself once with `--config` overrides. Commands started by `jj workspace run` get the
  user's original `JJ_EDITOR` back.
* **No pager**, even when stdout is a terminal (`AIVS_AGENT=1` in a terminal).
* **Errors are JSON** on stderr (see below), with or without `--json`.
* **Stale working copies are recovered automatically** (see below).

## `--json`

`--json` is a global flag. It works with or without agent mode, and it is listed in `jj --help` only
in agent mode. Stdout then holds exactly one JSON document. Messages meant for people, such as
"Working copy now at …", still go to stderr as plain text.

Every document has `"stale_recovered": true|false`. When it is true, it also has
`"stale_recovery": {"workspace", "stale_operation", "kept_unsnapshotted_paths", "ms"}`.

### Commit object

It is used wherever a commit appears. Most fields come from jj's own `json(self)` template:

```json
{
  "commit_id": "70ef4ca3…", "change_id": "pyzuomsy…",
  "parents": ["1ca5d495…"],
  "description": "base\n",
  "author":    {"name": "T", "email": "t@e.com", "timestamp": "2026-12-15T00:00:56+00:00"},
  "committer": {"name": "T", "email": "t@e.com", "timestamp": "2026-12-15T00:00:56+00:00"},
  "empty": false, "conflict": false, "immutable": false, "divergent": false,
  "bookmarks": ["main"],              // local bookmarks pointing here
  "working_copies": ["default"],      // workspaces whose @ this is
  "current_working_copy": true        // @ of the workspace the command ran in
}
```

### File change object

`{"path", "status", "source"}`. `status` is `modified`, `added`, `removed`, `renamed` or `copied`.
`source` is the old path of a rename or copy, and `null` otherwise. In `jj diff` without
`--summary/--name-only/--types` there are also these fields: `added` and `removed` (line counts, `null`
for binary files), `binary`, and `bytes_delta`.

### Documents

| command | document |
|---|---|
| `jj status --json [PATHS]` | `{"workspace", "working_copy": Commit, "parents": [Commit], "changes": [FileChange], "conflicts": [{"path", "sides"}]}`, plus `"overlaps"` (same as `jj aivs overlap`) when the overlap warning is on |
| `jj log --json [-r REVSETS] [-n N] [--reversed] [PATHS]` | `{"commits": [Commit]}`, in `jj log` order, with no graph. With `--count`: `{"count"}` |
| `jj diff --json [-r REVSETS \| --from/--to] [--stat\|--summary\|--name-only] [PATHS]` | `{"from": [commit ids], "to": [Commit], "files": [FileChange], "total": {"files", "added", "removed"}}`. `--stat` gives the same document |
| `jj op log --json [-n N] [--reversed]` | `{"operations": [{"id", "parents", "time": {"start","end"}, "description", "hostname", "username", "is_snapshot", "workspace_name", "attributes", "working_copy_operation"}]}` |
| `jj workspace list --json` | `{"workspaces": [{"name", "current", "path", "target": Commit, "aivs": null \| {"name", "base", "path"}, "git_worktree": null \| name}], "dedup_quarantine": null \| Quarantine}` (reflink, macOS) |
| `jj bookmark list --json [NAMES] [-a] [--remote R] [--tracked] [--conflicted] [-r REVS]` | `{"bookmarks": [{"name", "present", "commit_id", "conflict", "added", "removed", "remotes": [{"remote", "tracked", "commit_id", "conflict", "added", "removed"}]}]}` |
| `jj resolve --list --json [-r REV] [PATHS]` | `{"revision": Commit, "conflicts": [{"path", "sides"}]}` |
| `jj aivs overlap --json` | see below |
| `jj land --json` | see below |
| `jj aivs dedup --json [--dry-run] [--min-size SIZE] [--quiet-period S] [--grace S] [--include-busy]` | reflink backend (macOS): `{"dry_run", "bases", "workspaces", "checkout", "files_scanned", "bytes_scanned", "candidates", "hashed_files", "hashed_bytes", "hash_cache_hits", "already_shared", "duplicates", "replaced", "bytes_reclaimed", "skipped": {reason: count}, "skipped_files": [{"path", "reason"}], "busy_workspaces": [names], "groups": [{"size", "hash", "source", "shared", "replace": [paths]}], "swapped_back", "sweep": {"deleted", "deleted_bytes", "restored", "new_conflicts", "extended", "stale_clones"}, "quarantine": Quarantine, "log": [messages], "min_size", "quiet_period", "grace", "ms"}`. Reasons: `quiet_period`, `open`, `busy_workspace`, `hard_linked`, `flags`, `other_volume`, `changed`, `content_differs`, `metadata`, `clone_failed`, `no_space`, `permission`, `open_for_writing` (opened for writing in the window: put back), `stopped`, `error`. `swapped_back`: replaced, then put back at once (changed, or open for writing). `sweep`: what the quarantine check before the pass did. See docs/jj-dist.md §12 |
| `jj aivs dedup --recover --json [--restore ID]... [--discard ID]...` | `{"done": [messages], "entries": [{"id", "path", "quarantined", "state", "size", "since_ms", "note"}], "orphans": [paths], "summary": Quarantine}`. `state`: `held` (waiting for its grace period), `conflict` (it and its path both changed; never resolved automatically), `swapping` (an interrupted replacement, recovered by the next pass). `--restore ID` exchanges the quarantined version with what is at the path (nothing is overwritten); `--discard ID` deletes the quarantined file |
| any other command | `{"ok": true, "command": "new", "stdout": "…", "messages": ["…"], "operation": "<op id>", "working_copy": Commit}`. The command's own output is captured |

`Quarantine` (reflink, macOS; docs/jj-dist.md §12): `{"files", "bytes", "conflicts", "attention": [{"id", "path", "quarantined", "state", "size", "since_ms", "note"}], "orphans": [paths]}`. `files`/`bytes`: replaced files still on disk, waiting for their grace period. `attention` lists the conflicts: a replaced file and its path both changed after the replacement; both versions are kept until `jj aivs dedup --recover` resolves them. `orphans`: files in the quarantine directory without a journal record (the journal was lost), never deleted automatically.

`jj workspace run/shell` are not wrapped: they run another program.

## Errors

When agent mode is on, or `--json` is given, a failing command prints one line on stderr:

```json
{"error": {
  "code": "interaction_required",
  "category": "interaction",
  "exit_code": 4,
  "message": "Failed to edit description",
  "hint": "jj would open an editor for the commit message; there is no terminal (agent mode). Pass the message with -m.",
  "suggested_command": "jj describe -m \"<message>\"",
  "command": "describe",
  "causes": ["…"],              // optional: the error's underlying causes
  "details": {…},               // optional: structured data (land conflicts, overlaps, early stderr)
  "stale_recovered": {…}        // optional: if a stale recovery ran before the failure
}}
```

`code` is a stable identifier. `exit_code` is the process exit status, and it is fixed per category:

| exit | category | codes |
|---|---|---|
| 1 | `user` | `user_error`, `immutable_commit`, `overlap_found` (`overlap --exit-code`), `land_merge_head`, `land_includes_working_copy` |
| 2 | `usage` | `invalid_arguments`, `config_error`, `invalid_revset` |
| 4 | `interaction` | `interaction_required` |
| 5 | `conflict` | `land_conflict` |
| 6 | `concurrency` | `working_copy_stale` (only when automatic recovery is off), `concurrent_modification`, `land_lock_timeout`, `land_race`, `trunk_conflicted` |
| 7 | `not_found` | `not_a_repo`, `workspace_not_found`, `bookmark_not_found`, `revision_not_found`, `not_found` |
| 8 | `aivs` | `aivs_error` (daemon, mount, store) |
| 9 | `git` | `git_error`, `push_failed` |
| 255 | `internal` | `internal_error` |

Errors from upstream jj are put into categories by their kind and message. Errors raised before the
command starts, such as bad arguments or bad config, are caught too: clap's text is kept in
`details.stderr`. Without agent mode and without `--json`, errors are upstream's plain text with
upstream's exit codes.

## Stale working copies

A workspace becomes stale when another workspace rewrites its `@`, for example with
`jj squash --into other@`, `jj describe other@`, or a rebase of its ancestors. Upstream jj then refuses
to run until you run `jj workspace update-stale`, which resets the files and leaves any edits it had not
yet seen in a divergent copy of the commit.

With `aivs.auto-update-stale` (default: on in agent mode, off otherwise), the command recovers by
itself and then runs normally:

1. It takes a snapshot of the files as they are on disk now, without changing any state.
2. It runs upstream's `update-stale`.
3. It applies the difference between the snapshot and the old `@` on top of the new `@`, as a 3-way
   merge. The divergent leftover copy is abandoned.

So nothing is lost: not edits made after the last snapshot, and not the other workspace's rewrite. In
human mode a note is printed ("the working copy was stale …; updated it automatically"). In JSON it
shows up as `stale_recovered` / `stale_recovery`. Recovery is skipped with `--ignore-working-copy`,
`--at-op`, and for `jj workspace update-stale` itself. With the setting off, the error is
`working_copy_stale` (exit 6), and its `suggested_command` is `jj workspace update-stale`.

## `jj aivs overlap`

```
jj aivs overlap [--ws NAME] [--onto BOOKMARK] [--exit-code] [--json]
```

This lists the files that two or more workspaces are changing. A workspace changes a path when either of
these is true:

* **committed**: the path differs between the workspace's `@` and its fork point from trunk. This covers
  all of `trunk..@`, including working-copy changes that are already snapshotted.
* **live** (aivs workspaces, daemon running): the daemon saw a write to the path after the workspace's
  last snapshot or checkout. These are edits that no jj command has seen yet. Ignored files such as
  build output are left out. FUSE backend only: the reflink backend's maintenance daemon keeps no
  dirty set (`live_supported: false`; run `jj st` in a workspace to snapshot its edits).

The committed set starts at the fork point from trunk, or at the newest shared starting point that
is not on trunk: the working-copy commit of a plain workspace (the main checkout's `@`) or the commit
of a base imported with uncommitted changes. Changes a workspace inherited from there (all
workspaces made by an older aivs from a dirty `default@`) are not its own and not overlaps.

**Trunk** counts too: a path that trunk changed since the workspace's fork point (another agent's
work that already landed) and that the workspace changes is reported with `{"name": "<trunk>",
"kind": "trunk"}`; landing the workspace would conflict there or overwrite it.

`--ws NAME` limits the report to the files NAME shares with other workspaces. `--exit-code` exits with
1 (`overlap_found`) when there is any overlap.

```json
{
  "trunk": {"name": "main", "bookmark": "main", "commit_id": "…"},
  "workspace": "o3",                      // --ws, or null
  "workspace_changes": {"committed": [paths], "live": [paths], "live_source": "exact",
                        "trunk_changed": [paths]},   // with --ws; trunk_changed: its paths trunk changed since it forked
  "workspaces_scanned": 1001,
  "daemon": true,
  "live_supported": true,                 // false: reflink backend (no dirty set)
  "overlaps": [{"path": "shared.txt", "workspaces": [{"name": "o1", "kind": "live"}, {"name": "o2", "kind": "committed+live"}]}],
  "count": 1,
  "stats": {"cache_hits": 1001, "tree_diffs": 0, "ms": 54}
}
```

`kind` is `committed`, `live`, `committed+live`, or `trunk` (the trunk bookmark's entry). `live_source` is one of:

* `exact`: the edits since the last snapshot;
* `since-daemon-start`: the workspace's last snapshot happened under an earlier daemon run;
* `unknown`: the daemon has no record for the workspace;
* `none`: plain workspace, or no daemon.

**Cost.** No working copy is scanned:

* Committed sets are cached per (`@`, fork point) pair in `.jj/repo/aivs_overlap_cache.json`, and
  trunk's changes per (fork point, trunk) pair. A tree
  diff runs only for workspaces whose `@` or fork point changed, and it only visits the subtrees that
  differ.
* Live sets come from the daemon for all workspaces in one request (`peek`), which does not disturb
  the workspaces' own snapshots.

At 1,000 workspaces, one run takes about 110 ms in total, cold or warm (`bench/agents-e2e.sh`).
Without a daemon (plain workspaces, or the daemon stopped), only committed changes are reported and
`daemon` is `false`.

**Warning in `jj status`** (opt-in): set `aivs.overlap-warning = true`, or `AIVS_OVERLAP_WARNING=1`
(which beats the config). `jj status` then prints one line on stderr when this workspace's files
overlap with other workspaces:

```
Warning: 1 file(s) you changed are also being changed in o1, o2: shared.txt (`jj aivs overlap --ws o3`)
```

`jj status --json` gets an `overlaps` field instead.

## `jj land`

```
jj land [WORKSPACE] [--onto BOOKMARK] [--keep] [--push [--remote R]] [--allow-working-copies] [--lock-timeout SECONDS] [--json]
jj aivs land …        (same command)
```

This lands a workspace (by default the current one) on trunk. Trunk is `--onto`, else `aivs.trunk`,
else `main`.

1. Takes a snapshot of the workspace, so that its unsaved edits land too. A stale workspace is
   recovered first, with nothing lost.
2. Takes the land lock (`.jj/repo/aivs-land.lock`), so that lands run one at a time; others wait up to
   `--lock-timeout`. Loads the newest operation, then rebases `trunk..@` onto the trunk bookmark. An
   empty `@` is left out, and its parent is the head.
3. **If the commits include another workspace's working-copy commit, it refuses**, unless
   `--allow-working-copies`: its `@` (the main checkout's, say) holds that workspace's uncommitted,
   still changing state, and the commit a base was imported from with uncommitted changes holds the
   checkout's. Nothing is written. The error is `land_includes_working_copy` (exit 1); `details`
   lists the commits (`working_copies: [{"commit_id", "change_id", "what"}]`), and
   `suggested_command` rebases the workspace's own commits onto trunk and lands again
   (`jj rebase -s <first own commit> -d <trunk> && jj land <ws>`). New aivs workspaces don't start
   on a dirty `@` any more (they start on `@-`), so this only happens after an explicit `-r @`,
   `--from`, or with workspaces made by an older aivs.
4. **If any rebased commit has a conflict, it aborts.** Nothing is written: no operation, bookmark,
   workspace, git branch or file changes. The error is `land_conflict` (exit 5). Its `details` list
   the conflicted paths per commit, and `suggested_command` is
   `jj rebase -b <ws>@ -d <trunk> && jj resolve --list`.
5. Otherwise, in the same transaction, it moves the trunk bookmark to the new head and removes the
   workspace from the view. With `--keep`, the workspace stays and gets a new empty `@` on the new trunk.
6. Before committing, it checks whether another command created an operation meanwhile and moved trunk.
   If so, it computes everything again (up to 5 tries). After committing, it verifies the bookmark; if
   something outside the lock made it conflicted, the error is `land_race` (exit 6).
7. Cleans up the workspace: forgets it, releases an aivs workspace's space (reflink: renamed into the home's trash and deleted in the background) and base, and removes its git
   worktree. In a colocated repo the git branch follows the bookmark, and `git status` in the main
   checkout stays clean.
8. `--push` runs `jj git push --bookmark <trunk> [--remote R]`. If the push fails after the land, the
   error is `push_failed` (exit 9) with `details.landed = true`.

```json
{
  "landed": true, "workspace": "l1",
  "trunk": {"name": "main", "old": "…", "new": "…"},
  "commits": [{"change_id", "old_commit_id", "description"}],
  "removed": true, "released": true,
  "pushed": null,                       // or {"ok", "output"} with --push
  "operation": "…", "attempts": 1, "lock_wait_ms": 10, "ms": 31,
  "stale_recovered": false
}
```

If nothing in the workspace is outside trunk, the result is `"landed": false` and the workspace is
still removed.

A typical agent loop:

```sh
jj workspace add "$NAME" -r main
cd "$(jj workspace root --name "$NAME")"   # FUSE: .jj/aivs/mnt/$NAME; reflink: <repo>.aivs/workspaces/$NAME
# … edit files …
jj describe -m "what I did"
jj aivs overlap --ws "$NAME" --json     # optional: someone else editing the same files?
until jj land --json; do                # exit 5 = conflict with what landed meanwhile
  jj rebase -b @ -d main                # then resolve: edit the files, `jj resolve --list --json`
  # … fix conflicts …
done
```

## Environment variables and settings

| name | effect |
|---|---|
| `AIVS_AGENT=1` / `0` | force agent mode on or off |
| `AIVS_OVERLAP_WARNING=1` / `0` | one-line overlap warning in `jj status` (beats `aivs.overlap-warning`) |
| `aivs.auto-update-stale` (bool) | automatic stale recovery; default: on in agent mode |
| `aivs.overlap-warning` (bool) | overlap warning in `jj status`; default off |
| `aivs.trunk` (string) | trunk bookmark for `jj land` and `jj aivs overlap`; default `main` |
| `aivs.dedup.min-size` (size, e.g. `"64K"`) | `jj aivs dedup`, the dedup step of `gc` and the maintenance daemon ignore smaller files; default 4K |
| `aivs.dedup.quiet-period` (seconds) | they leave files changed more recently alone; default 30 |
| `aivs.dedup.grace` (seconds) | a replaced file stays in the quarantine at least this long (and while any process holds it); default 600, shortened to 60 when the volume has less than 2 GiB or 5 % free |
| `aivs.auto.dedup` (bool) | reflink, macOS: the maintenance daemon dedups in the background; default true |
| `aivs.auto.warm` (bool) | reflink, macOS: the maintenance daemon warms trusted bases with a `Cargo.toml`; default true (needs `aivs.cargo.reuse`) |
| `aivs.auto.rescan-interval` (seconds) | the daemon's periodic full dedup pass; default 3600 |

The other settings (setup, operation log, cargo wrapper, FUSE) are in the
[configuration reference of the user guide](guide.md#configuration-reference).

Internal (set by aivs; do not set them yourself): `AIVS_AGENT_REEXEC`, `AIVS_INJECTED_JJ_EDITOR`,
`AIVS_ORIG_JJ_EDITOR`.

## Tests and measurements

* `tests/agent-native.sh`: 93 checks, every jj call with stdin closed and a timeout. The config sets
  every editor and the pager to `sleep 120`, so any hang would show. It covers:
  * all the interactive commands;
  * JSON documents and errors, exit codes;
  * stale recovery in plain and aivs workspaces, with edits made before and after the last snapshot;
  * overlap with 3 workspaces (live, committed, `--ws`, cache, no daemon, status warning);
  * land: plain, `--keep`, no changes, conflict with nothing changed, 6 concurrent lands, 2
    conflicting concurrent lands while other commands run, `--push`;
  * 8 concurrent `workspace add` with the daemon stopped (exactly one daemon starts).
* `bench/agents-e2e.sh`: 6–8 concurrent agents on a colocated project, from `workspace add` through
  `land`, retrying after conflicts. It asserts no hangs, no human input and a correct final trunk, then
  runs overlap at 1,000 workspaces. Results are in docs/jj-dist.md §11.
