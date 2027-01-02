# Watching a task: detail

## Contents
- Waiting with `--until`
- Reading a stage's verdict text
- Watching commits in a revise lap
- Stage times
- Reading a parallel group
- A turn waiting for an agent slot
- The workflow-file line

## Waiting with `--until`

`choco task status <id> --until attention --timeout <dur>` waits for every
stop that needs you: the task is open at a `human_gate` stage
(`spec_questions`, `awaiting_human_review`, `escalate_to_human`, `blocker`, or any gate
a custom workflow defines), or it is paused, stuck, cancelled or closed. It looks at
the current state only, so started while the task already sits at a gate it
returns at once. The exit code says how it ended:

| Exit | Meaning under `attention` |
|---|---|
| 0 | waiting for you at a gate, or paused; stderr names the stage |
| 1 | error (unknown task, daemon unreachable) |
| 3 | `stuck` |
| 4 | cancelled |
| 5 | `--timeout` elapsed |
| 6 | closed |

`--until paused` waits for a pause and exits 0. Any other target (`closed`,
`stuck`, `stage:<name>`, and so on) ends with exit 7 when the task becomes
`paused`; a `pausing` task never ends a watch, and `--live` alone keeps
watching through a pause. `choco task resume <id>` continues a paused task.

After a PR vote (a `/approve` or `/request-changes` comment, yours or someone
else's) the task stays
at `awaiting_human_review` until the daemon's poll reads the comment, up to
a minute. A fresh `--until attention` would return at once, so wait for the
stage to change first, for example
`choco task status <id> --until stage:revising --timeout 5m`, then wait on
`attention` again. A `choco task send` reply moves the task off the gate
before the command returns, so `--until attention` can follow it directly.

## Reading a stage's verdict text

The text a finished lap of `spec_check` or `internal_review` left:

```bash
choco --json task status <id> | jq -r '.workflow_state.payload.stages.internal_review.summary'
```

**This is the stage's live text, and it is empty while a new lap of an agent
turn runs.** The daemon removes an agent-turn stage's previous text at the
moment it launches a new attempt of that stage (running, interrupted by a usage
limit, stuck): the new attempt has not produced a verdict yet, so `jq` prints
`null` or nothing. Empty is neither approval nor rejection, and the previous
lap's text is not the new lap's. Read an empty result as "no verdict from this
attempt", and look at the task's status and `stuck_reason` for what happened to
it. The old text can still show **before** the attempt launches: while the turn
is queued for a free agent slot or held by a pause, or when it failed before
the agent started (its prompt would not render, or the write that clears the
text failed). That text is the previous run's, and no new agent has run for it.
Shell, poll and human-gate stages do not launch an agent turn, so they keep
their last text until they finish again.

### Reading an earlier applied verdict

An earlier lap's verdict is kept in the task's recorded history, not in the
live text above. The daemon records a stage result each time a task leaves a
stage, and `choco` has no command to read it, so ask the daemon's HTTP API.
Use the daemon address that `choco` itself uses for this task: the URL you
pass as `--base-url` (or set in `CHOCO_BASE_URL`), if you pass one. Otherwise
`choco` reads the running daemon's port from its lock file, and `choco server
status` does the same and fails when no daemon is running (the order is in
[docs/cli.md](https://github.com/itsypkin/ChocoFactory/blob/main/docs/cli.md#which-daemon-choco-talks-to-the-base-url)):

```sh
# With an explicit URL, set DAEMON to that same URL. Without one:
DAEMON=http://127.0.0.1:$(choco --json server status | jq -er '.daemon.port') \
  || { echo "no running daemon: start it with 'choco server start'" >&2; false; }
ID=<complete task id>
curl --silent --show-error --get "$DAEMON/tasks/$ID/context" \
  --data-urlencode 'source=stage' --data-urlencode 'stage=internal_review'
```

If `choco server status` prints `"running":false` (exit 3) or the `jq` step
fails, stop: there is no daemon to ask, and `:4141` is not a safe guess.

The answer's `provenance` says what it is. `stage_result` is a recorded
departure from that stage: its `result.result_id`, `outcome` and
`capture.summary` are the verdict that was applied. To read exactly one result
again by its ID (the complete ID from that answer):

```sh
curl --silent --show-error --get "$DAEMON/tasks/$ID/context" \
  --data-urlencode 'source=stage' --data-urlencode "result_id=$RESULT_ID"
```

`snapshot` is a legacy answer for a task from before results were recorded: it
is the stage's live text, so it is gone once an agent-turn stage has launched
a new attempt (a shell, poll or human-gate stage keeps it). `unavailable` names a limitation (`reason`), such as pruned or
never-recorded history; it does not say the stage never ran or approved.
History is pruned with the other events and not back-filled, so an old task may
have none. See [docs/context.md](https://github.com/itsypkin/ChocoFactory/blob/main/docs/context.md).

The coder's stages keep their report too. When the task is parked at `blocker`,
the report that holds the reason is `revising`'s if that stage ran and
`coding`'s otherwise:

```bash
choco --json task status <id> | jq -r '.workflow_state.payload.stages | (.revising // .coding).summary'
```

Use it only for a task parked at `blocker`. While a revise lap runs, `revising`
is empty and this prints the first `coding` report, not the latest one; that
report is read from the recorded history with `stage=revising` (see
[above](#reading-an-earlier-applied-verdict)).

`scripts/tail-events.sh` cuts each event to one line, so it can't show
reasons. Every report an agent made is in the events, applied or not. A report is a `tool_call` event
whose `payload.tool` ends in `report_outcome`, with `payload.input.outcome`
and `payload.input.summary`. (A `get_context` call is a `tool_call` too, with
`payload.tool` ending in `get_context`: a read of the task's recorded history,
never a report, so it is not in this list.) A report in this list is what the
agent said, not proof that it was applied: a turn interrupted after its report
was accepted but before the turn ended applies nothing. The applied ones are the
`stage_result` events (see [above](#reading-an-earlier-applied-verdict)). Events come oldest first, 100 a page by default
and at most 500 with `--limit 500`; `next_token` (pass it to `--after`) is
null on the last page. This loop prints every report:

```sh
id=<task-id>
(
  token=
  while :; do
    page=$(choco --json task events "$id" --limit 500 ${token:+--after="$token"}) || exit 1
    printf '%s\n' "$page" | jq -r '.events[]
      | select(.event_type == "tool_call" and (.payload.tool | endswith("report_outcome")))
      | "== \(.created_at[0:19]) \(.payload.input.outcome)\n\(.payload.input.summary)\n"' || exit 1
    token=$(printf '%s\n' "$page" | jq -r '.next_token // empty') || exit 1
    [ -n "$token" ] || break
  done
)
```

These are every role's reports, not only the reviewer's: `ready` or
`needs_input` come from `spec_check`, `done` or `blocked` from `coding` or `revising`, and
`approved` or `changes_requested` from `internal_review`. Match their times
against the `Progress` table in `choco task status`. Use `printf '%s\n'`,
not `echo`: zsh's `echo` turns the JSON's `\n` and `\u001b` escapes into raw
characters, and `sh`'s turns `\n` and `\\` (not `\u001b`) into them, so a
replay can pass by luck and still be unsafe. When it fails, jq says
`control characters from U+0000 through U+001F must be escaped`
(or `Invalid escape`). The JSON `choco`
printed was valid.

## Watching commits in a revise lap

`git fetch` of the task branch shows only what has been pushed. The branch
`task/<task-id>` is a local branch of the repository the task works in, and the
task's worktree is a linked worktree of the same repository, so the branch's
commits show before they are pushed. Take that repository, the full task ID
and the commit the task forked from (`base_commit`) from the task's status.
Don't take the repository from the project's `FOLDER`, which may hold several
repositories, or from `config.cwd`, which can be changed after the worktree is
made. Put the task ID in place of `paste-the-task-id`:

```bash
detail=$(choco --json task status paste-the-task-id)
id=$(printf '%s' "$detail" | jq -r .id)
repo=$(printf '%s' "$detail" | jq -r '.worktree_repo // empty')
base=$(printf '%s' "$detail" | jq -r '.base_commit // empty')
```

A task made by an older version of choco can have a worktree and no recorded
`base_commit`. For such a task, set `base` yourself, to a local branch or commit
that the task forked from (`base=main`, say). Then list the commits and find the
worktree:

```bash
git -C "${repo:?no worktree is recorded for this task}" log --oneline "${base:?set base to the branch or commit the task forked from}..task/$id" &&
git -C "$repo" worktree list --porcelain | grep -B2 "refs/heads/task/$id"
```

The log lists the commits on the task's branch that `base` doesn't have. With
the recorded `base_commit`, a rebased task also lists the base branch's newer
commits. The last command prints the task's worktree path on the
`worktree <path>` line two lines above the `branch` line, and runs only when the
log succeeded. `worktree_repo` is `null` until the task's worktree is made, and
stays set after the worktree and the branch are removed: it says where to look,
not that they are still there.

## Stage times

`choco task status <id>` has a `Progress` table with the time of every
transition, so you needn't log them. Typical durations, observed on a
mid-sized repo with about 5 minutes of CI (ranges, not guarantees), for
choosing `--timeout`:

| Stage | Observed |
|---|---|
| `spec_check` | 2–9 min |
| `coding` | 8–42 min |
| `internal_review` | 1–9 min a lap that rejects; an approving lap takes about 5–10 min more, because it runs the gate (longer under load) |
| `revising` | 1–23 min |
| `open_pr` | seconds |
| `checks_polling` | your CI's time plus a minute |
| create → `awaiting_human_review` | 20–100 min |

## Reading a parallel group

While a task is in a parallel group, `choco task status <id>` prints a
`Branches` table between the fields and `Progress`. The `Progress` table
still has one row for the whole group. The group lasts as long as its
slowest branch; a read-only branch that reviews a small diff took 15–25 s
in the one run measured.

```
Branches
  branch               kind        state    result or reason                                              time  cost
  security_review      agent_turn  running                                                                5m    ≈ $0.42
  architecture_review  agent_turn  done     blocking                                                      2m    cost unknown
  tests                ?           failed   aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa bbbbbbbbbbbbbbbbbbb…  3m    no data
```

- `state` is `running`, `queued` (waiting for an agent slot), `done` or `failed`.
- `result or reason` is the result of a `done` branch and the reason of a
  `failed` one, cut to 60 characters; the full text is in the JSON.
- `time` is `ended − started` for a finished branch. For a `running` branch
  it is the time since it started while the task is `open` or `pausing`; for a
  task that is paused, cancelled or stuck it is `-`, as it is when a time is
  missing.
- `cost` is `≈ $…` for the branch's turn in the group's current entry,
  `cost unknown` when the turn recorded usage without a cost, and `no data`
  when no turn recorded usage for it.
- A `?` in `kind` means the workflow file no longer declares the branch (or
  could not be loaded).

`choco --json task status <id> | jq '.workflow_state.branches'` lists the same
rows with `name`, `kind`, `state`, `result`, `reason`, `entry`, `started_at`
and `ended_at` (plus `queued_position` for a `queued` branch); it is `[]` when no
group is current. A branch waiting for an agent slot has state `queued`. In the dashboard the
stage cell reads `<group> settled/total` (a branch is settled once it is not
`running`), and `choco task events` has one line per branch start and finish.

## A turn waiting for an agent slot

With an agent cap set (`max_agents` in `config.yaml`, or a project's
`--max-agents`), a turn due to start while its pool is full waits in a queue,
first in first out within the pool. It is `open`, not stuck, and has no
session and no process, so none of its timers run; they start when the turn
starts. Where to read it:

- `choco task status <id>` has a line under `Stage`:
  `Queued  internal_review, 2nd in line for the server's 2 agent slots (both busy), since 14:02 UTC`.
  In a parallel group a waiting branch reads `queued (2nd)` in the `Branches`
  table, with `-` as its time.
- `choco task list` adds `· queued 2` to the status cell.
- `choco server status` has an `agent slots` line, for example
  `server 2/2 running, 3 queued; project acme 1/1 running, 0 queued`, and one
  `queued` line per waiting turn with its place in line. The server pool's
  limit is always printed (`no limit` when unset): after editing
  `config.yaml`, check it, because a mistyped key means no limit.
- The dashboard shows `<stage> · queued 2` (or `<group> 1/3 · 1 queued`) in
  the stage cell and `agents 2/2 · 3 queued` in the header.
- `choco task events` has `turn_queued`, `turn_dequeued` (with the time it
  waited) and `turn_withdrawn` lines.
- `choco --json task status <id> | jq '.queued'` and `choco --json server
  status | jq '.daemon.agent_pools'` give the same as JSON.

A waiting turn is not in flight: it never blocks `choco update` or `choco
server stop|restart`, and after a restart it is still queued, in order. A
project with its own cap is its own pool: its turns neither use nor wait for
the server's slots, and a full project pool never holds up another project.

## The workflow-file line

For a task run from a workflow file (`--workflow <path>`), the first
`Workflow` line in `choco task status` shows the YAML's `name:`, which reads
like a built-in. The next line, labelled `Workflow file`, shows the file's
path (with `(changed since task start)` or `(missing)` when that applies)
and its hash. A built-in shows `Workflow  builtin:<name>@<version>` there
instead.
