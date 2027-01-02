# The `choco` CLI

This is the reference for the `choco` command line and the daemon it talks to: global flags, running and updating the daemon, a full walkthrough of a task's life, recovering stuck tasks, scripting, watching tasks, and the dashboard. Back to the [README](../README.md).

## Global flags, JSON and errors

```
choco [--base-url <url>] [--json] <COMMAND>
```

Commands print a human-readable summary by default. Pass `--json` to get
machine-readable output instead — `choco` is meant to be both
human-scriptable and agent-callable, and `--json` is the half you pipe into
`jq` or parse from an agent. Under `--json`, stdout carries JSON or nothing:
one JSON value per command (`task status --until` and `--live` print one JSON
object per line instead). Two groups of commands have no result to report:
`task cancel` prints nothing at all, on stdout or stderr;
`server start|stop|restart` and `update` without `--check` print nothing on
stdout, and their usual messages go to stderr, word for word. Exit codes are
unchanged. `choco update --check --json` prints
`{"current","latest","update_available"}`. `--help` and `--version` are not
JSON, and `dashboard` refuses `--json`. On failure it prints `error:
<message>` to stderr, leaves stdout empty, and exits `1` (a usage error, such
as an unexpected argument, exits `2`, a watch that gives up exits with its own
code, and a refused `server stop`, `server restart` or `update` exits `3`).
There are two exceptions to "empty stdout on failure".
`server status` with no daemon running prints
`{"running":false,…}` on stdout and exits `3`. A watch (`task status --until`
or `--live`) keeps the lines it already printed on stdout on any non-zero
end: a failed poll, `--timeout` elapsing (exit `5`) or a cancelled task (exit
`4`), so a script reading it should check the exit code as well.

`choco --version` (or `-V`) prints the CLI's version without contacting the
daemon. `chocofactoryd --version` prints the daemon's version and exits
without touching `$HOME`.

### Which daemon `choco` talks to (the base URL)

`choco` picks the daemon's address in this order:

1. `--base-url <url>` or the `CHOCO_BASE_URL` environment variable, if set;
2. otherwise the port of the running daemon, read from its lock file
   (`~/.config/chocofactory/chocofactoryd.lock`);
3. otherwise `http://127.0.0.1:4141`, but only when there is no lock file.

A lock file that records a dead daemon, or an empty one left by a failed
start, is an error (`chocofactoryd is not running`), never a fallback. A lock
file that exists but can't be read falls back to `http://127.0.0.1:4141` and
prints a warning on stderr. The `choco server` commands always use the lock
file. `choco` also warns on stderr when the daemon's version differs from its
own.

## The daemon

`chocofactoryd` is the daemon: it stores everything in a SQLite database and serves an HTTP/WebSocket API that `choco` talks to. Use `choco server` to run it. It expects `chocofactoryd` next to the `choco` binary:

```
choco server start [--port N]      # background, own session; waits until it answers
choco server stop [--force]        # graceful stop (SIGTERM)
choco server restart [--force] [--port N]   # keeps the port unless --port is given
choco server status                # version, pid, port, uptime, open tasks, in-flight work, agent slots
```

- **Log:** `~/.config/chocofactory/logs/chocofactoryd.log`. At start, a log over
  10 MiB is moved to `chocofactoryd.log.1` (replacing any older one).
- **Exit codes:** `0` ok; `1` error; `3` means "not running" for `status`, and
  "refused" for `stop`/`restart`. `restart` also exits `1` when the old daemon
  had to be killed after 30 s; a new one is started only if the old one's lock was released.
- **With `--json`:** `start`, `stop` and `restart` print nothing on stdout. The
  messages (`chocofactoryd … started`, `stopped`, `is not running`, a refusal
  listing in-flight work, the kill warning) go to stderr, and the exit codes
  above are unchanged. `choco --json server start && choco --json server status
  | jq .running` prints `true`. `server status --json` is one JSON object:
  `.running` says whether a daemon holds the lock, and the daemon's own
  fields, including `.daemon.in_flight[]`, are nested under `.daemon`.
- **Stop and running tasks:** agent turns and shell steps are killed and the
  tasks marked `stuck` (`choco task retry <id>` continues them; an agent turn
  resumes its session). Tasks waiting on a poll or a human are not affected.
  Without `--force`, `stop` refuses (exit 3) and lists in-flight work instead.
  A `pausing` task with a turn or command still running counts as in-flight
  work and blocks `stop` (exit 3); a `paused` task does not, and stays paused
  across the restart. A turn that is still waiting for an agent slot (see
  [below](#limiting-how-many-agents-run-at-once)) is not in flight: it has no
  process, so it never blocks `stop`, `restart` or `choco update`, and it stays
  queued, in order, across the restart. When any turn is queued, these
  commands add a line below their output: `N queued turns will wait and start
  in order after the restart.`
- **Stop and plans:** Plan launches and plan agents are not counted as
  in-flight work: `stop`, `restart` and `update` do not refuse for them, and
  terminal tabs are left open.

**One daemon per config directory.** It holds a lock on
`~/.config/chocofactory/chocofactoryd.lock` for as long as it runs and writes
a JSON description of itself there: `pid`, `port`, `version`, `commit`,
`started_at` and `exe`. A second daemon on the same `$HOME` (even on another
port) refuses to start and names the first one's pid and port. Never delete
the lock file: the operating system releases the lock when the daemon dies,
even by `kill -9`, so a leftover file from a dead daemon is harmless.

SIGTERM and Ctrl-C stop the daemon cleanly: every agent and shell process it
runs for a task or chat is stopped with it. Tasks that were in the middle of an agent turn or
a shell command become `stuck`, and `choco task retry` continues them (an
agent turn resumes its session when it can; a shell command runs again from
the start). Waits that live in the database survive a restart untouched:
poll stages, human gates, and standing chat sessions. The same parking
happens at the next start if the daemon was killed hard.

The daemon keeps its database under `~/.config/chocofactory/`. The built-in
workflows (`chat`, `coding-task`, `coding-task-planned`) come from the daemon
binary, so upgrading the binary upgrades them.

Three environment variables are worth knowing as a user:

| Variable | Purpose |
|---|---|
| `CHOCOFACTORY_PORT` | Bind port. Defaults to `4141`. Useful when a daemon is already running there. `0` picks a free port; the bound port is written to the lock file. |
| `CHOCOFACTORY_OMP_BINARY` | Path to the `omp` CLI used by roles with `cli: omp`. Unset = `omp` from `PATH`. |
| `RUST_LOG` | Log filter, e.g. `error` to quiet startup, `debug` for detail. |

The full list of daemon variables, and how to run the daemon by hand, is in
[CONTRIBUTING.md](../CONTRIBUTING.md).

### The daemon's environment

Agents and shell stages inherit the daemon's environment. By default the daemon
inherits it from the shell that launched it, with that shell's SSH agent socket,
terminal variables and exported credentials. `daemon.env` in
`~/.config/chocofactory/config.yaml` says what the daemon is launched with
instead:

```yaml
daemon:
  env:
    clear: true                      # start from an empty environment
    pass: [HOME, USER, SHELL, LANG]  # copy these from the launching shell
    set:                             # fixed values, applied last
      PATH: "/Users/you/.local/bin:/usr/local/bin:/usr/bin:/bin"
```

- `clear` is `true` or `false` (default `false`).
- `pass` is a list of names (default empty). With `clear: true`, each one that
  is set in the launching shell is copied, an empty value included, and an unset
  one stays unset. With `clear: false` it does nothing, because everything is
  inherited.
- `set` maps names to string values (default empty). It is applied last, so it
  wins over `pass` and over an inherited value. Values are literal: no `$VAR` or
  `~` expansion and no shell. Quote a number or a boolean (`"1"`, `"true"`).
- Names are case-sensitive. Without `daemon.env`, or with `env: {}`, the daemon
  inherits the launching shell's environment.

With `clear: true`, choco puts none of these back for you:

- **`PATH`**: `claude`, `omp`, `git`, `gh` and your stages' commands are found
  through it. It must also reach the build and test tools agents run, such as
  `cargo` on a Rust repo. List the folders where yours are installed
  (`command -v claude omp git gh cargo` shows them), not the example's.
- **`HOME`**: pass it. The daemon keeps its database, lock and config under it,
  and `claude`, `git` and `gh` find their config under it. `choco` itself reads
  `config.yaml` and the lock under your shell's `HOME` whatever you give the
  daemon. A daemon given no `HOME` exits at start. One given a different `HOME`
  works in that folder, where `choco` doesn't look: the start fails after 30 s
  and leaves that daemon running.
- **Keys and logins**: whatever your agents and workflows need, such as
  `ANTHROPIC_API_KEY` or `GH_TOKEN`, and any `CHOCOFACTORY_*` variable or
  `RUST_LOG` you rely on. Every agent and shell stage can read what you pass or
  set, `SSH_AUTH_SOCK` included, and a `set` value sits in `config.yaml` as plain
  text.

`choco server start --port`, and the port that `restart` and `update` keep, win
over a `CHOCOFACTORY_PORT` from `daemon.env`.

**When it applies.** `choco` reads it only when it launches a new daemon:
`choco server start`, `choco server restart`, and `choco update` when it
restarts a running daemon of this install. A running daemon keeps what it was
launched with. `start` leaves a running daemon alone, a refused `restart` or
`update` launches nothing, and so do `update --check`, an up-to-date `update`
and an `update` with no daemon of this install running. Editing the file or
`choco task retry` changes nothing: run `choco server restart`. `choco update`
applies the setting as the `choco` that runs the update reads it, so after
updating from a release without `daemon.env`, run `choco server restart`.
Running `chocofactoryd` yourself skips the setting.

**A config that is refused.** A launch fails with exit 1 when `config.yaml`
can't be read or doesn't parse as YAML, even with no `daemon.env` in it, when
its top level isn't a mapping, or when `daemon` or `daemon.env` has the wrong
shape, a repeated key or, in `env`, a key other than the three. The error names
the file, and the field or the YAML line where it can, but no value. A missing
file is no setting. Other keys are not checked here, so a misspelled `daemon:`
or `env:` means no setting, and nothing reports which variables a daemon got.
`restart` stops the old daemon before it reads the file, and `update` stops it
and replaces the binaries (or fails to) before that, so after such a refusal
(`chocofactoryd did not restart: …`) no daemon is running: fix the file, then
`choco server start`, with `--port` if yours isn't on 4141.

This sets what the daemon is launched with; it is not a sandbox. Choco's own
variables, a stage's `env:` and a role's `claude_settings` still apply on top,
agents can still read your files, and a process that reads your shell profile
gets what the profile exports.

## Updating

```
choco update [--check] [--version X.Y.Z] [--force]
```

Works for copies installed by `install.sh` (it refuses, with instructions, for
source builds and cargo installs). `--check` only reports whether an update is
available; with `--json` it prints one object, `{"current": "0.3.4", "latest":
"0.3.5", "update_available": true}`, where `update_available` is true when the
two versions differ (`--version` chooses which release is checked, and
`--force` does not make a check install anything). Without `--check`, `--json`
makes `update` print nothing on stdout: its messages (`choco is up to date`,
`updated …`, the daemon stop and start lines, the refusal, the note about a
daemon from another directory) go to stderr. A daemon running from the install directory is stopped and restarted
on the same port with the new binary; if a task's agent turn or shell step is
in flight, `update` refuses (exit 3) unless `--force`, which parks that work like
`choco server stop --force` (`choco task retry` continues it). The new daemon
is launched with [`daemon.env`](#the-daemons-environment) applied. A daemon running
from another directory is left alone. The built-in workflows are inside the
binary, so they update with it.

The installer (`install.sh`) reads these environment variables:

- `CHOCO_INSTALL_DIR` — where to install (default `~/.local/bin`).
- `CHOCO_VERSION=X.Y.Z` — pin a version.
- `CHOCO_RELEASES_URL` — point at another release host.
- `CHOCO_INSTALL_ARCHIVE` — install from a local archive without downloading.

Downloads are verified against the release's `SHA256SUMS` before anything is
installed. Platforms: macOS arm64 and x86_64, Linux x86_64 and aarch64 (static
musl builds). The two binaries always live **side by side** in one directory:
`chocofactoryd` hands agents the `choco` next to it, and `choco server start`
runs the `chocofactoryd` next to it.

**From source:** `cargo install --git https://github.com/itsypkin/ChocoFactory --locked choco chocofactoryd`,
or clone and `cargo build --workspace` (see [CONTRIBUTING.md](../CONTRIBUTING.md)).

## A full walkthrough

Create a project:

```
$ choco project create acme --folder ~/code/acme
Name     acme
ID       7a0cafdf-8c3a-4e9f-8453-78d11be2a4e4
Folder   /Users/you/code/acme
Created  2026-08-01 12:33:37 UTC
```

`--folder` is optional on a project (see
[Project workflows](workflows.md#project-workflows)); the coding workflows need
a Git repository, which is the project's folder or the task's `--repo`.

Create a task in it. `--project` takes **either the project name or its
id** — a name is resolved against `project list`, and is rejected naming
the candidates if it matches more than one project (names aren't unique).
`--workflow` is a workflow name (the project's folder first, then the
built-ins — `chat`, `coding-task` and `coding-task-planned` ship in the daemon) or a path to a
workflow `.yaml` file — see [Project workflows](workflows.md#project-workflows):

```
$ choco task create --project acme --workflow coding-task \
    --title "ship the thing" --prompt "$(cat spec.md)"
Title     ship the thing
ID        bb93ada3-2910-4b94-911d-f6e8aab426dd
Project   7a0cafdf-8c3a-4e9f-8453-78d11be2a4e4
Workflow  coding-task
Status    open
Repo      /Users/you/code/acme
Created   2026-08-01 12:33:37 UTC
```

Every command that takes a task id — `status`, `events`, `send`, `cancel`,
`retry`, `pause`, `resume` and `reconfigure` — accepts the full id or a unique
prefix of at least 8 characters (the first 8 characters of a full id). The prefix is matched
literally and case-sensitively against every task's id, whatever its project or
status. If it matches several tasks, `choco` fails listing every matching id and
does nothing; a prefix that matches none, or one shorter than 8 characters, fails
with `no such task`. The task commands' own output (`status`, `events` and the rest) still
prints full ids; the dashboard's id column shows the first 8 characters. This is `choco` looking the
id up in the task list; the daemon's HTTP API still takes full ids only.

Check where it is. `Progress` shows the stages the task has passed
through, the outcome that caused each hop, and when it happened —
starting with the stage it began in:

```
$ choco task status bb93ada3
Title     ship the thing
...
Closes    #152, #126
Status    open
...
Stage     internal_review

Progress
  #  from    outcome  to               at (UTC)
  1          start    coding           2026-08-01 12:33:31
  2  coding  done     internal_review  2026-08-01 12:33:37  ◀ current
```

Times are UTC. A step from today shows only the time (`12:33:37`); an
earlier day's step also shows its date, as above.

The trail comes from the task's `stage_entered` events, so the same
transitions also show up inline in `choco task events` alongside the
conversation. A task whose history has aged out of retention still gets
its current stage named: the table ends with a `→` row marked `◀ current`.

A task with no recorded transitions at all says so, rather than showing
a blank list:

```
Progress
  → coding (current, no transitions yet)
```

**The review link.** Once an
[`open_review` stage](workflows.md#publishing-a-review-open_review) has
published (the built-in coding workflows' `open_pr` is one), `choco task
status` shows one `Review` row after `Stage`: the publisher's label, then its
URL.

```
Review    !42 https://review.example/team/repo/-/merge_requests/42
```

With `--json` the same is `reviews`, a list of at most one
`{stage, number, url, label}`. This prints the URL, or nothing when the list is
empty:

```
$ choco --json task status <id> | jq -r '.reviews[0].url // empty'
```

No row means choco has no published review recorded for the task. It doesn't
mean that none exists on the forge. `choco task list` has no review column.

**`gate_markers`.** `choco --json task status <id>` (`GET /tasks/<id>`; the rows
of `task list` don't carry it) also has the
[marker lines](workflows.md#a-human-gate-that-watches-for-its-answer) of the
human gate at `workflow_state.current_stage`, read from the workflow the task
runs as it reads at the time of the request:

| `gate_markers` | Means |
|---|---|
| a list of lines | a human gate with these markers, in the order the workflow declares them |
| `[]` | a human gate without markers |
| `null` | the stage isn't a human gate, the task has no workflow state, or the workflow (or that stage in it) can't be read now; the daemon's log says why for the unreadable cases |

It says nothing about whether the task takes a reply now (see `status`), or
that any comment on a forge is watched. The daemon checks each reply when you
send it.

**Parallel groups.** A task whose current stage is a parallel group shows a
`Branches` table between the fields and `Progress`, one row per branch:
`branch`, `kind`, `state`, `result or reason` (the result of a `done` branch,
the reason of a `failed` one, cut to 60 characters), `time` and `cost`. `time`
is `ended − started` for a finished (`done` or `failed`) branch, and the time
since it started for a `running` branch while the task is `open`; `-` appears
for a `running` branch of a task that is stuck or cancelled, or when a time is
missing. `cost` is the branch's turn cost for the group's current entry; `no
data` means no turn recorded usage for it at that entry, and `cost unknown`
means a turn recorded usage but no cost. `choco --json task status <id>` carries the
full text under `workflow_state.branches`. The table is gone once the task leaves
the group.

```
Branches
  branch               kind        state    result or reason                                              time  cost
  security_review      agent_turn  running                                                                5m    ≈ $0.42
  architecture_review  agent_turn  done     blocking                                                      2m    cost unknown
  tests                agent_turn  failed   stage 'tests': the agent's turn ended without calling repor…  3m    no data
```

**Cost and time.** After the progress list, `choco task status` prints what
the task has used, recorded from every agent turn's own report:

```
Cost & time
  Total        ≈ $0.09 (API-equivalent)
  Tokens       input 30 · output 15 · cache read 300 · cache write 60
  Wall time    2h05m
  Active time  1h10m
  By stage
    coding         ≈ $0.05  (in 20 · out 10 · cache read 200 · cache write 40)
    internal_review no data
  By role
    coder          ≈ $0.05  (…)
  By lap
    coding #1      ≈ $0.03  (…)
    coding #2      ≈ $0.02  (…)
  By model
    claude-sonnet  ≈ $0.09  (…)
```

The cost is the CLI's own list-price figure, so it is always approximate (`≈`).
It reads `(API-equivalent)` when every turn ran under a subscription login —
what the same usage would cost on the API — and `(estimated)` otherwise (an API
key, a mix, or a CLI that does not say). Money has two decimals. A figure the
CLI did not report prints `?` (tokens), `cost unknown` (cost) or `no data`;
it is never counted as zero. The total line ends `(N sessions without data)` when
sessions ended without reporting a turn, such as a killed one, and
`(N turns without a cost)` when a turn reported tokens but no cost, so the total
is a lower bound; the dashboard's detail row carries the same notes, and a
list cell with such turns ends in `+`. A turn's tokens are the sum of its
per-model figures when the CLI reports them, which includes sub-agent models.
For an omp role the turn's figures are omp's own session statistics, which
include its sub-agents and side calls but not a response omp discarded, and the
per-model split adds up to them. A task created by an older version, before
usage was recorded, prints the single line `Cost & time  no data`.

*Wall time* runs from creation to now while the task is open, pausing, paused or stuck, and to its
last update after that. *Active time* adds up the stages the task spent working,
leaving out time at a `human_gate` and in a `terminal` stage; it comes from the
stage trail, so it reads `no data` once that trail has aged out of retention.
Cost and tokens are kept for good. A *lap* is the nth time the task entered a
stage; a retry stays in its lap. `choco task list --json` carries each task's
total as `usage_total`.

Send a message to a task. Every message an unfinished task accepts is kept as
[standing operator context](#standing-operator-context); what else happens
depends on where the task is. At a gate that has markers, such as
`awaiting_human_review`, the text must carry exactly one of them on a line of
its own.

Once the task reaches `awaiting_human_review`, a message with a marker answers
the gate and moves the task on (here `/approve` moves it to done):

```
$ choco task send bb93ada3 --text $'Looks good.\n/approve'
Gate answer recorded and retained as context for subsequent turns. See `choco task status
bb93ada3-2910-4b94-911d-f6e8aab426dd` for where it went.
```

## Standing operator context

`choco task send <id> --text "…"` is accepted by every unfinished task
(`open`, `pausing`, `paused` or `stuck`), whatever its stage. A closed or
cancelled task refuses it with a `409`. Each accepted message is kept, word for
word and in the order accepted, and **every agent turn launched afterwards gets
the whole list after its prompt**: coder, reviewer, planner, writer and a
parallel group's branches, including a queued turn when it starts and a turn
that is retried or resumed, also after a daemon restart. Nothing already
recorded is rewritten: not the task's prompt, not a planner's report, not an
applied stage result.

What `send` does besides depends on where the task is when the message arrives:

| Where the task is | What `send` does | `action` |
|---|---|---|
| at a `human_gate`, and not `stuck` | answers the gate: its marker rules apply, and the answer and the move commit together. On a pausing or paused task a next stage that isn't terminal is held until `resume` (`held: true`); an answer that leads to a terminal stage closes the task at once (`held: false`), and `resume` is then refused | `gate_answer` |
| at a standing chat stage (like `chat`'s), `open`, with a session that can take it | also relays the message into the live session, or resumes the session with it | `chat_handoff` |
| anywhere else in an unfinished task: an agent, shell, poll, `open_review` or parallel stage, running or queued; any stage of a `stuck` task; a pausing or paused task off a gate; a chat with no usable session | records it and nothing else: nothing is started, resumed, retried, interrupted or released | `recorded` |

- **An agent turn already running doesn't see a new message.** It has the list
  as it was when it launched. A chat relay is the exception.
- **A message schedules nothing.** If the workflow runs no further agent turn,
  no agent reads it; a message after the last coding turn doesn't add one.
- **A gate can win a race.** If the task reaches a gate just before your
  message does, the message is that gate's answer, under its marker rules.
- **No answer is a receipt.** Nothing shows that a model received, read or
  followed a message, `chat_handoff` included: it says the relay or resume
  call succeeded.
- **The agents are told** that these messages amend conflicting requirements of
  the spec, a planner's report or a review; that a later message wins only
  where two conflict, so other requirements and accepted costs stay; and that
  an old verdict marker asks nothing of a later gate. That is a rule in their
  prompt, which a model can get wrong; the daemon doesn't enforce it. A custom
  or ejected workflow gets the same messages and rules, but its own prompts are
  not rewritten: change any that say otherwise.
- **The list only grows.** Every later launch carries all of it, a resumed
  session included, which costs tokens. It is in
  `choco --json task status <id> | jq '.workflow_state.payload.operator_messages'`,
  as `{id, recorded_at, text}`; `id` is that of the message's `human_message`
  event. The task's own prompt, and messages sent to an older daemon, aren't
  in it.

**Results and failures.** `--json` prints what the daemon did:
`{"action":"recorded","message_id":"…","recorded_at":"…","held":false}`
(`held` is `true` only for a gate answer whose next stage is held;
`recorded_at` orders nothing and proves no delivery). Some failures come after
the message was kept: a chat relay or resume that fails, or a next stage that
can't start after a gate answer (the task is then `stuck`; `retry` re-enters
that stage without asking for the answer again). `send` then exits 1 and says
the message was recorded and what failed; the HTTP response is not a `2xx` and
carries `error` and `recorded`. Sending again keeps a second copy: it repairs
no delivery. If the answer is lost (a timeout, a dropped connection), look at
the list before sending again.

### Correcting a wrong instruction

A ready planner report, or an earlier message of yours, is never edited. Add a
correction instead of cancelling the task:

Put the task's ID in place of `paste-the-task-id`, pause the task and wait for
the pause:

```bash
id=paste-the-task-id
choco task pause "$id" --now
choco task status "$id" --until paused --timeout 5m
```

`pause --now` stops a turn that is working from the wrong instruction. `status`
exits 0 once the task is paused, 3, 4 or 6 if it is stuck, cancelled or closed,
and 5 if the five minutes pass first. Go on only after a 0. Without `--now` the
running turn finishes without the correction, and only later turns get it. A
`stuck` task needs no pause: send, then `choco task retry <id>`.

Before sending, check the stage in `choco task status <id>`. Go on only if the
task is paused at the stage you expect and its workflow shows that this stage
isn't a `human_gate`: at a human gate the message is the gate's answer. A list
in `gate_markers` (`choco --json task status <id>`), even an empty one, shows a
gate, but `null` doesn't show there is none: a workflow that can't be read also
gives `null`. `choco task resume <id>` ends the pause at a gate too, and the gate
then works as usual, so one that watches for its answer may move on by itself.
Off a gate, send, and resume only if that worked:

```bash
choco task send "$id" --text "the correction" && choco task resume "$id"
```

Stop a task that has gone wrong. This kills its agent process — and
anything that process started, like a test run or a dev server — marks the
task `cancelled`, and removes its worktree and its local branch
(`task/<id>`), pushed or not. The branch's tip commit is written to the
task's timeline before the branch is deleted, so `choco task events` still
tells you where it was:

```
$ choco task cancel bb93ada3
Task bb93ada3-2910-4b94-911d-f6e8aab426dd cancelled. Any running agent process, worktree and local
branch have been cleaned up — see `choco task status bb93ada3-2910-4b94-911d-f6e8aab426dd`.
```

To take the work over yourself, cancel with `--keep`. It stops the agents
and marks the task cancelled but keeps **both** the worktree and the
branch, and hands them to you. Anything re-entering the task later would
collide with them. `choco task status` then shows the kept worktree path
and branch (and `--json` carries `kept_work: true`).

A task that reaches `done` also removes its worktree, and deletes its
branch when the work is safe elsewhere: the branch tip is on a
remote-tracking ref, so it was pushed or is already merged into a fetched
`origin/main`. This is decided from local refs only, with no fetch. An
unpushed branch is kept, and the timeline says why. Remote branches are
never deleted by the daemon, and branches of tasks finished by older
versions are left alone.

Cancelling ends the task's *work*, not its record: its events and the
stage it stopped in stay readable, which is the point of cancelling rather
than deleting. It can't be undone — a cancelled task accepts no further
messages, and cancelling one twice (or cancelling a task that already
finished) is a `409`.

## Plans

A plan is an ordered list of steps, each done by an agent in its own terminal
tab. The daemon opens the tabs on its own schedule. A project's plan roles live
in `.chocofactory/plans/config.yaml`, under the project's folder. The
file's optional `follower_pane: <mod name>` asks for that herdr-app mod in a pane
beside the follower: after the follower's new tab is recorded running, the daemon
tries once to open it, only logs a failure, and does not open it again when it
restarts.

A first plan, step by step, with roles to copy: [plans.md](plans.md).

```
choco plan start --project P --space S --title T --prompt TEXT [--ticket LINK] [--role R] [--cli C]
choco plan list --project P
choco plan status ID
choco plan apply ID --revision N --file PATH
choco plan done ID STEP --session UUID --result TEXT
choco plan block ID STEP --session UUID --reason TEXT
choco plan progress ID STEP --session UUID [--pr URL] [--ready yes|no] [--ticket URL]
choco plan pause ID
choco plan resume ID
choco plan cancel ID
choco plan reopen ID TARGET
choco plan retry ID TARGET
```

`ID` is a plan's full ID. `apply` takes the whole list of not-yet-started
steps, a YAML list in `--file` (`-` reads standard input), and the revision
from `status`. Empty input is refused and `[]` removes every pending step, and
is refused if no started step would remain. The agents of a plan report with
`progress`, `done` and `block`. The reply to a report that newly blocks a step
waits for one attempt to run the `on_attention` command, if one is configured,
and an attempt that fails or is cut short is not repeated. `pause` stops further
automatic launches (`reopen` and `retry` still work), and `cancel` leaves
terminal tabs and tasks as they are.

`progress` records a step's ticket link, its pull request and whether only the
merge is left, and finishes nothing: only `done` does, and only then do the
steps that need it start. It takes at least one of `--pr`, `--ready` and
`--ticket`. A value you leave out is kept, except the ready mark: a different
pull request clears it unless the same report sets it. Only the worker's current
session can report, while the step is `starting`, `running` or `blocked`, in a
plan that is not cancelled; a pause does not stop it. Both links are `https`
URLs. Ready is the agent's own word, which nothing checks, and needs a pull
request.

Every move to blocked, including a lost tab or a failed reopen, clears the ready
mark; the pull request and ticket are kept, and the agent can report
`--ready yes` again. A fresh agent from `retry` starts without the mark, and
`reopen` keeps it unless it ends in a block.

### Plan roles and start commands

`plan roles` lists a project's plan roles, one line each, with the role's default
CLI and every CLI it has a command for. It shows no command and no prompt. With
`--json` it prints
`{"planner_role":"planner","roles":[{"name":"driver","cli":"claude","clis":["claude","omp"]}]}`.
`--project` takes a name or an ID.

`plan launchers` holds how Claude Code and omp are started **on this computer**,
for a computer where plain `claude` or `omp` won't do. These lines list the
roles, show both start commands, set omp's, and put it back:

```bash
choco plan roles --project my-project
choco plan launchers get
choco plan launchers set --omp "aig omp"
choco plan launchers set --omp ""
```

`set` takes `--claude`, `--omp` or both, and the one you leave out is kept. `""`
goes back to the bare name, `claude` or `omp`, which is also what `get` shows
where nothing was set. With `--json`, `get` prints
`{"claude":"claude","omp":"aig omp"}`, and so does `set` after saving.

When a role command's program is exactly `claude` or `omp`, a new agent gets
the start command in its place, followed by the role's own arguments:
`omp --model X` with `aig omp` runs `aig omp --model X`. Any other program, a
path included, runs as written. `CHOCOFACTORY_CLAUDE_BINARY` and
`CHOCOFACTORY_OMP_BINARY` are for workflow tasks and don't apply to plans. The
command is read at each first start and each `retry`; `reopen` runs the command
saved when the agent was started.

The command is split into words at whitespace, with quotes and backslashes as in
a shell, and a `#` that starts a word begins a comment. No shell runs it, so
variables, `~`, patterns and aliases are not expanded: for an alias, type what it
expands to. The program must not be blank and, as in a role command, the
arguments must not include:

- Claude Code: `--session-id`, `-r`, `--resume`, `-c`, `--continue`, `-p`,
  `--print`, `--`.
- omp: `--session-id`, `-r`, `--resume`, `--session`, `--restore`, `--fork`,
  `-c`, `--continue`, `--no-session`, `-p`, `--print`, `--mode`, `--`.

A long flag of these is refused with a value attached too, as in `--mode=rpc`.

Both strings are saved as typed in `~/.config/chocofactory/plan-launchers.json`.
`choco` reads and writes that file itself. It first asks the daemon, which has to
be running, for its config folder, and does nothing if that is not this same
folder.

The file is invalid if it can't be read, is not a JSON object, has a key other
than `claude` and `omp`, or a value that is not a string or not a valid command.
Then `get` and a `set` of one command fail with the reason. A `set` of both
doesn't read the old file, and repairs it if a new file can be renamed over that
path. It can't where the folder can't be written, or where the path is a
directory (remove that yourself first). `plan start` and `retry` are refused
with the file and the reason. The daemon opens no new agent: pending steps wait,
the reason is in the daemon's log, and they start once the file is fixed.
Running agents, `reopen`, the daemon's checks of tabs and `on_attention` are not
affected.

### Recovering a lost agent

An agent is lost when its tab is closed, its program exits, or it never
started. `TARGET` is a step ID, `@planner` or `@follower`; on a plan with no
follower, `@follower` is the planner.

- `reopen` opens a new tab on the **same saved conversation**, reusing the
  launch command saved when that agent was started, so a later change to the
  role's command or prompt, or to this computer's start commands, does not reach
  it. The step has to be `running` or
  `blocked`. It needs a saved conversation, so for a first launch that never
  succeeded use `retry`. The agent is given no prompt: tell it to continue. If
  `/clear` or a handoff was used in it, check which task the agent has before it
  continues.
- `retry` starts a **fresh agent** for a `blocked` step, with a new session. It
  uses the step's saved role and CLI, and reads that role's command and prompts,
  and this computer's start command, again.

Neither undoes anything the earlier agent did. `retry` sends the new agent its
work at once, so check what the earlier one already changed **before** you run
it. After `reopen`, check before you tell the agent to continue. Both work on a
paused plan, and are refused for a cancelled or finished one. Close the old tab
first: both open nothing while the daemon sees a live tab for the agent, even
one showing only a shell, or can't tell whether there is one. Each attempt looks
again and goes by what the terminal tools report: a tab they don't list, whose
address was never saved, is not seen.

The command waits for its turn in the daemon and for the launch to be recorded.
Success says a tab was opened, not that the agent goes on running in it. The
daemon's check of running workers and of the plan's contact, about once a
minute, blocks a step only once it has confirmed the loss: its tab is finished
or removed, or showed only a shell on two checks. A tab it can't read is left
running, and a planner is not checked once there is a follower. A failed launch
that is recorded as a block leaves the step `blocked` with the reason. If the
agent had already reported it done or blocked, the report stands, and the
command says that the step changed. If the daemon can't record what came of a
launch, the command fails with that error and the step may stay `starting`, which refuses
both commands until a restarted daemon settles it.

## Stuck tasks

Sometimes the engine itself can't move a task forward — a stage's outcome
has no `on:` edge to route through, a transition failed, an agent turn's
session never started, a run was force-closed before it finished, an agent
never reported its outcome, choco tried to kill what an agent's turn may have
left running after it ended, or a read-only role changed its worktree. When
that happens the task is marked `stuck` rather than silently staying
`open`, with a human-readable reason attached.

Find them:

```
$ choco task list --status stuck
```

Read the reason. This example is a workflow with a shell stage named `run`:

```
$ choco task status bb93ada3
Title   t
ID      bb93ada3-2910-4b94-911d-f6e8aab426dd
...
Status  stuck
Stuck   stage 'run': command finished with outcome 'error' but the stage
        has no 'on:' edge for it
...
```

Recover with a retry, which re-enters the task's current stage — not a
replay of whatever happened before, since the daemon never persisted an
outcome to replay:

```
$ choco task retry bb93ada3
Retrying stage 'run' from scratch, in a fresh session: it is not an agent
turn, so it has no session. See `choco task status bb93ada3-2910-4b94-911d-f6e8aab426dd`.
```

A `shell` stage has no agent session, so there is nothing to resume and it
says so. An agent turn that was cut off from *outside* — the account hitting
a usage limit, or the daemon closing a session that had gone idle — is
resumed instead, continuing the same CLI session rather than starting a new
one over a working tree full of work it knows nothing about:

```
$ choco task retry bb93ada3
Retrying stage 'coding' by resuming its interrupted session
(47a18986-...) — it picks up where it left off, with its working tree
untouched. See `choco task status bb93ada3-2910-4b94-911d-f6e8aab426dd`.
```

Anything the agent itself got wrong still starts fresh — `Retrying stage
'coding' from scratch, in a fresh session: its turn ended 'no_report', which
is the agent's own failure rather than an interruption.` — so a turn that
crashes deterministically isn't resumed back into the same crash. A turn that
`claude_settings_rejected` or `claude_settings_unconfirmed` stopped also starts
fresh, whenever it was stopped: a retry doesn't continue what the CLI began
under the wrong settings. Use
`--resume` to insist (it fails, rather than quietly starting fresh, when
there is nothing safe to resume) or `--fresh` to start over anyway.

A task that is not stuck but waits at a gate because a watcher timed out (the
PR review watch, CI polling) can be retried too. It goes back to the watcher
with its schedule starting over, and no agent lap is spent. `--resume` and
`--fresh` don't apply and are refused:

```
$ choco task retry bb93ada3
Watching again: back to stage 'awaiting_human_review' (its schedule starts
over). See `choco task status bb93ada3-2910-4b94-911d-f6e8aab426dd`.
```

`choco task status` says when this applies. Any other open task can't be
retried.

Or give up on it the same way as any other task:

```
$ choco task cancel bb93ada3
```

A message sent to a stuck task is only
[recorded](#standing-operator-context): it answers no gate, even one the task
is stuck at, and the turns a retry starts get it. A task that got stuck before
its first stage has nowhere to keep one, so `send` is a `409` there.

Read the conversation (this sample is from a `chat` task):

```
$ choco task events bb93ada3
TIME                     KIND               DETAIL
2026-08-01 12:33:51 UTC  human_message      explain the plan
2026-08-01 12:33:51 UTC  session_meta       a4cbce43-e70c-49ab-a407-2ae4701b7838
2026-08-01 12:33:51 UTC  assistant_message  echo:explain the plan
```

Long output is paginated — pass `--limit N`, and follow the `--after
<token>` hint printed when more events remain. `--after` takes the
`next_token` field of `--json` output or the token from the "More events
available" hint. There is also a live
WebSocket stream at `/tasks/{id}/events/live` that the CLI doesn't wrap.

Every time a task actually leaves a stage, the timeline also gets a
`stage_result` event naming the stage it left, the outcome applied and where it
went. It is committed together with the move itself, so unlike the diagnostic
entries around it (`stage_entered`, `turn_outcome`, `shell_output`) it cannot
exist without the move or the move without it. The captured value itself is
read back through the daemon's `GET /tasks/{id}/context` endpoint, described in
[context.md](context.md). An older `choco` that does not know the
`stage_result` event type cannot decode a timeline that contains one; update
`choco` together with the daemon.

List things:

```
$ choco task list
TITLE      ID                                    STATUS  WORKFLOW  CREATED
chat task  ed9e8a7d-e5d4-4aeb-b04c-b47d14145940  open    chat      2026-08-01 12:33:51 UTC

$ choco task list --project acme          # by name or id
$ choco task list --status open           # free-form, not a fixed enum
$ choco task list --status cancelled      # open | pausing | paused | stuck | closed | cancelled
$ choco task list --status pausing,paused # a comma list works too
$ choco task list --search '#289'         # review number 289 exactly
$ choco task list --search '!289'         # the same
$ choco task list --search 289            # review 289, or an id starting 289
$ choco task list --search parser         # title word (any case)
$ choco task list --search ed9e8a7d       # id prefix
$ choco task list --status open --search parser
$ choco project list
```

`--search` keeps the rows that match under the same rules as the dashboard's
`/` popup (see the dashboard section below), after `--project` and `--status`
have narrowed the list. Rows stay in id order, not newest first. No match
prints `No tasks matched.` (or `[]` under `--json`) and exits 0; blank text is
refused with exit 2. The list shows no review column: `choco task status <id>`
shows a task's link. Two repos can each have a review 289, so every match is
listed. Searching is not how a task is named: the commands that take `<id>`
don't take a review number.

## Pausing a task

To free the machine for a while, or to stop one task while another finishes,
pause it instead of cancelling it:

```
$ choco task pause bb93ada3
Task bb93ada3-2910-4b94-911d-f6e8aab426dd is pausing: waiting for 'coding' to finish (1 running). It is
paused once that ends; `choco task pause bb93ada3-2910-4b94-911d-f6e8aab426dd --now` stops it sooner.
$ choco task status bb93ada3 --until paused
$ choco task resume bb93ada3
```

A paused task has its own status, and so does the stretch before it:

| Status | Means |
|---|---|
| `pausing` | The pause was asked for and has not yet settled to `paused`. An agent turn or shell command the task had already started may still be finishing, or its result may still be applied. |
| `paused` | The pause was asked for, nothing of the task's is running, and every finished turn's result is applied. |

`choco task status` shows a `Paused` line: `since 14:05 — choco task resume
<id>` for a paused task, `waiting for <stage>'s turn to finish` for a pausing
one.

- **Graceful (the default).** Polls and gate watchers stop at once. A running
  agent turn or shell command finishes and its result is applied; the next
  stage is entered but not started. When the last one ends the task becomes
  `paused`.
- **`--now`.** Also stops running agent turns (the session ends `paused`, and
  `resume` continues the same session where the CLI can) and kills running
  shell commands (`resume` runs them again from the start). A parallel group
  pauses as a whole: its running branches are stopped and their slots stay
  unsettled.
- **Queued turns** of a paused task keep their place in line, are skipped
  while it is paused, and start ahead of turns queued later once it resumes.
- **Time.** A poll or watcher keeps the part of its timeout it had left; the
  time spent paused does not count. An agent turn's own timers run only while
  its turn runs.
- **Replies at a gate** while pausing or paused are recorded and move the task.
  A next stage that isn't terminal starts only on `resume`, and
  `choco task send` says so. A reply that leads to a terminal stage is not held:
  the task closes at once, and `resume` is then refused. Any other message to a
  pausing or paused task is only [recorded](#standing-operator-context).
- **Refused with a `409`.** `pause` of a task that is already paused, pausing
  without `--now`, stuck (`retry` or `cancel` it), closed or cancelled.
  `resume` of an open, stuck, closed or cancelled task. `retry` on a pausing
  or paused task points to `choco task resume <id>`. Nothing starts and the status does not change. The one exception:
  `resume` of a paused task at an agent or group stage, with nothing to
  start and nothing running or queued, marks the task `stuck` with the
  reason and refuses with a `409` that names `retry`. A paused task at a
  human gate or a chat stage resumes to `open` with nothing started.
- A turn or command that fails while the task is `pausing` makes the task
  `stuck` (no longer paused). `choco task cancel` works from `pausing` and
  `paused`.
- A daemon restart keeps a paused task paused, unless a turn of it had failed
  and its result was not yet applied: then the task is `stuck` and `retry`
  continues it. A turn that completed but was not applied, or one cut off
  while pausing, is re-run by `resume`, which resumes that session as
  `retry` would.

## Limiting how many agents run at once

Agent turns are not limited unless you ask. Two caps exist, and both count
single-shot agent turns only (every branch of a parallel group included).
Chat sessions, shell steps and polls never wait and never take a slot.

- **The server cap**: `max_agents: N` at the top level of
  `~/.config/chocofactory/config.yaml`. The daemon reads it at every decision,
  so an edit to it applies within seconds, with no restart. Unset, empty or `0`
  means no limit. A value that is not a non-negative whole number (`two`, `-1`, `1.5`)
  is an error, never "no limit". A key choco doesn't know is ignored, so a typo
  such as `max_agent:` means no limit; the `agent slots` line of `choco server
  status` always prints the limit (`no limit` when unset).
- **A project cap**: `choco project create <name> --max-agents N`, or
  `choco project update <project> --max-agents N`. `0` removes it. A project
  with a cap is its **own pool**: its turns are limited only by it, and neither
  use nor wait for the server cap's slots. The server cap counts only the
  turns of projects without a cap of their own. `choco project list` has a
  `MAX AGENTS` column (`-` for a project that shares the server's cap).

A turn due to start while its pool is full **waits in a queue**, first in
first out within the pool; a turn held by its project's cap never blocks
another project's. A waiting turn has no session and no process, so no stage
timer, silence nudge, post-report grace, job-wait limit or idle reaper runs
for it; they all start when the turn starts. After a daemon restart queued
turns are still queued, in their original order.

```
$ choco task status 7d22e1a8
…
Stage   internal_review
Queued  internal_review, 2nd in line for the server's 2 agent slots (both busy), since 14:02 UTC

$ choco task list
TITLE   ID        STATUS            WORKFLOW     CREATED
add-x   7d22e1a8  open · queued 2   coding-task  2026-08-01 12:33:51 UTC

$ choco server status
…
agent slots   server 2/2 running, 3 queued; project acme 1/1 running, 0 queued
queued        7d22e1a8-…  internal_review (2nd in line, server)  add-x
```

- `task status` has a `Queued` line per waiting turn (a group's waiting
  branches show `queued (2nd)` in the `Branches` table, with `-` as their time).
  `task list` adds `· queued N` to the status cell (the place in line).
- `server status` lists each pool as `running/limit, queued`, then each waiting
  turn. If `config.yaml` cannot be read, nothing waiting starts and the line
  `warning: queued turns cannot start: …` names the file; fix it and the queue
  drains within seconds. A task whose turn was due to start at that moment
  parks `stuck` with a reason naming the file; `choco task retry` it after the
  fix.
- A waiting task is `open`, not `stuck`: don't `retry` it, and `cancel` it
  only to drop it, which removes its place in line. `choco task send` to it is
  accepted and [only recorded](#standing-operator-context): its place in line
  is unchanged, and the waiting turn gets the message when it starts. A
  parallel branch of the task that is already running doesn't see it.
- `choco task retry` of a stuck task whose stage must wait says so: `It is
  queued, 2nd in line.`
- The timeline records `turn_queued`, `turn_dequeued` (with how long it waited)
  and `turn_withdrawn` events.

## Scripting it

`--json` makes commands that return a result print JSON on stdout, and
leaves stdout empty for those that have none (see [Global flags](#global-flags-json-and-errors)):

```
$ choco --json task list | jq -r '.[0].id'
ed9e8a7d-e5d4-4aeb-b04c-b47d14145940

$ choco --json task status <id> | jq -r '.workflow_state.current_stage'
internal_review
```

`task send` prints what it did as [a JSON object](#standing-operator-context).
`task cancel` returns 202 with no body, so under `--json` it prints nothing
at all rather than a message that would break a pipe. `server start|stop|restart` and `update` (without `--check`) print
nothing on stdout but still send their messages to stderr.
`task status --until/--live` prints one JSON object per line.

To keep the output in a variable, pipe it straight to `jq`, or save it and
replay it with `printf`, never with `echo`:

```
$ page=$(choco --json task events <id>)
$ printf '%s\n' "$page" | jq '.events | length'     # right
$ echo "$page" | jq '.events | length'               # wrong: depends on the shell
```

A corrupted replay either fails or silently changes the text, so a jq exit of
0 proves nothing. A failure is a jq parse error, usually
`control characters from U+0000 through U+001F must be escaped`
(or `Invalid escape`, depending on which sequence jq meets first). A stored
backslash can change with no error: `C:\new` is `C:\\new` in the JSON, `echo`
in zsh, `sh` or dash turns that into `C:\new`, which is still valid JSON, and
jq exits 0 and decodes a real newline.

`choco` writes valid JSON: control characters in task text (a colour escape
in a command's output, say) leave it as escapes: `\u001b` for ESC, and the
short forms `\n` and `\t` for newline and tab. DEL (0x7f) is not escaped; JSON
allows it raw. What breaks is the replay, not `choco`: `echo` rewrites
backslash sequences, and which ones depends on the shell. zsh's `echo` turns
both `\n` and `\u001b` into raw characters; `sh`'s (macOS `sh`, dash) turns `\n`
and `\\` into raw characters but leaves `\uXXXX` alone, and bash's leaves them
all. So under `sh` a captured page whose text has an ESC but no `\n` or `\\`
can pass through `echo` unharmed. That is luck, not safety: the same command
fails on the next page that has a newline in a string. Use `printf '%s\n'` (or
write the output to a file). Don't work around it with a permissive parser or
by rewriting the escapes.

## Watching a task

`choco task status <id>` can watch a task or wait on it, so scripts need no
hand-written polling loop. It polls the daemon (`GET /tasks/<id>`).

| Flag | Meaning |
|---|---|
| `--live` | Keep the view current until the task closes or is cancelled. |
| `--until <target>` | Block until the task reaches `<target>`, then exit 0. Implies watching. |
| `--interval <dur>` | Poll cadence. Default `2s`. Needs `--live` or `--until`. |
| `--timeout <dur>` | Give up after this long and exit 5. Default: none. Needs `--live` or `--until`. |

`<dur>` is `<integer><s|m|h>`, non-zero, the same spelling as workflow YAML
(`5s`, `30s`, `5m`, `1h`). `<target>` is `attention`, `closed`, `cancelled`,
`stuck`, `paused`, or `stage:<name>` (the task has entered that stage, even if it
already left it between two polls). `attention` means the task needs you: it
is open at any `human_gate` stage (whatever the stage is called), or it is
paused, stuck, cancelled or closed. It looks at the current state only, so a watch
started while the task already sits at a gate returns at once. The `stage:` prefix keeps stage names apart from
statuses. A `--live` watch alone does not stop at `stuck`, since a human may
`choco task retry` it.

| Exit code | Meaning |
|---|---|
| 0 | The target was reached (with `--live` alone: the task closed). |
| 1 | An error: unknown task, API error, or the daemon is unreachable (a connection lost mid-watch is retried; three failures in a row end it). |
| 2 | A usage error. |
| 3 | The task became stuck, and `stuck` was not the target. |
| 4 | The task was cancelled, and `cancelled` was not the target. |
| 5 | `--timeout` elapsed first. |
| 6 | The task closed without reaching the target. |
| 7 | The task paused, and `paused` was not the target. |

Under `--until attention` the codes mean: 0 the task is open at a
`human_gate` stage or is paused (stderr says which stage); 3 stuck; 4
cancelled; 6 closed. A `pausing` task never ends a watch, and `--live` alone
keeps watching through a pause.

Every non-zero exit from a watch explains itself on stderr.

```
$ choco task status "$id" --until closed --timeout 2h
$ case $? in
    0) echo "done" ;;
    3) echo "stuck — needs a human" ;;
    4) echo "cancelled" ;;
    5) echo "still running after 2h" ;;
    *) echo "something else went wrong" ;;
  esac
```

To wait for whatever stops the task next, use `attention`. The line on
stderr names the stage:

```
$ choco task status "$id" --until attention --timeout 2h
$ case $? in
    0) echo "waiting for you at a gate" ;;
    3) echo "stuck" ;;
    4) echo "cancelled" ;;
    5) echo "still running after 2h" ;;
    6) echo "closed" ;;
  esac
```

Watching in a terminal redraws the status view every poll:

```
$ choco task status "$id" --live
```

When stdout is piped, the output is one line per change, with no escape
sequences. With `--json` it is NDJSON: one full task object per line, per
change.

## The dashboard

`choco dashboard` (alias `choco dash`) is an interactive terminal view of every
task on the daemon. It needs a terminal: with a pipe, a redirect or `--json` it
exits 1 and points to `choco task list` and `choco task status --live`.

```
$ choco dashboard [--project <name|id>] [--interval <dur>] [--closed <N>]
```

`--interval` is how often it polls (default `2s`); `--closed` is how many
recently closed or cancelled tasks to show (default 10). The screen is one
scrollable list in five sections:

| Section | Holds | Ordered |
|---|---|---|
| Needs you | `open` tasks at a `human_gate`, in any workflow | longest waiting first |
| In progress | every other `open` task, and every `pausing` task (its stage reads `<stage> · pausing` where the column fits), with its laps (the largest loop counter, `×N`) | longest in its stage first |
| Paused | `paused` tasks only; the time column reads "paused for" | longest paused first |
| Stuck | `stuck` tasks, whatever their stage, with the first line of the reason | longest stuck first |
| Recently closed | the latest `closed` and `cancelled` tasks | newest first |

A `pausing` task has had a pause asked for but the daemon has not yet reported
it `paused` (work may still be running or settling), so it stays under In
progress, with its time in its stage, until its status is `paused`; only then
does it move to Paused. "Paused for" counts from when the pause was asked for
(the `Paused` time of `choco task status`), so it includes the time the
finishing turn took. It does not start at the moment the task settled.

**Two modes.** Without `--project` every row has a `project` column (the
project's name) and the header says `all projects`. With `--project` the column
is gone and the header names the project. In a parallel group the stage column reads `<group> settled/total`, for
example `review_panel 2/3`. Narrow terminals drop columns: below
91 columns the `cost` column (the task's total, `≈$1.23`, or `no data`), below
80 the laps and `Review` columns, below 60 the stage and project columns too.
The `Review` column shows the publisher's label, cut with `…` when it is wider
than six terminal cells; the search popup does the same.
Below 40×10 it only says the terminal is too small. `NO_COLOR` turns colour off.

| Key | Action |
|---|---|
| `↑` `k` / `↓` `j` | move, across section boundaries |
| `PgUp` `PgDn`, `g` `G` | page; top / bottom |
| `Tab` / `Shift-Tab` | next / previous non-empty section |
| `⏎` | open the task's status view: the fields and progress `choco task status` shows (for a parallel group, its branch table too), its `Review` row included, the loop counters, how to reply when it waits at a human gate (the `Waiting for` row, below), a `Cost` row (`≈ $0.09 (API-equivalent) · wall 2h05m · active 1h10m`, or `no data`) and the last 5 events, following new ones (`Esc` returns) |
| `e` | in the detail: the full event stream (the last 200 events, following new ones; `PgUp`/`PgDn` scroll back, `End` follows again); `e` or `Esc` returns to the status view |
| `o` | open the task's review link |
| `r` | retry a `stuck` task (on a pausing or paused one it says to press `p`) |
| `p` | pause an `open` task (graceful only; there is no `--now` here), or resume a `pausing` or `paused` one |
| `s` | reply to the task: write a message in `$VISUAL` / `$EDITOR` and send it (see below) |
| `c` | cancel an `open`, `pausing`, `paused` or `stuck` task |
| `/` | search every task by review number, title or id (from the list or the detail view) |
| `?` | list the keys |
| `q`, `Ctrl-C` | quit |

The selection follows the task, not the row, so it stays put when a refresh
re-sorts the list.

In the status view, an `open` task waiting at a human gate has a `Waiting for`
row. It always gives the command, with the task's id:
`choco task send <id> --text "…"`. Before it, the row says one of:

- the gate's marker lines, to use on a line of their own, each between
  backticks and joined with ` or `. A line is shown as it is configured, with
  no spaces collapsed. Invisible and control characters show however the
  terminal draws them, which may be not at all (a tab, for one), and a marker
  that itself contains ` or ` or a backtick can be hard to tell apart.
  `gate_markers` has the lines exactly;
- `a note`, for a gate without markers (a reply made up only of another gate's
  marker lines is still [refused](workflows.md#a-human-gate-that-watches-for-its-answer));
- `marker instructions unavailable, so a reply may be refused`, when the lines
  can't be shown: the task's details haven't loaded, they are for another
  stage than the list's latest refresh shows, or the daemon reports no markers
  list for the gate (for example because the workflow file is gone or no longer
  loads).

A task that isn't at a gate, or is `pausing`, `paused`, `stuck`, `closed` or
`cancelled`, has no such row. Once the task's details have loaded, the view's
`Status` row shows their status, and any status but `open` there removes the
`Waiting for` row, even when the list's latest refresh still says `open`. The
lines come from the workflow, as `gate_markers` does: they don't mean that a
comment on a forge is read, and the daemon decides whether a reply is accepted.
On a short or narrow screen the row is cut or left out, so what is shown may not
be all of it.

`/` opens a search popup over the current view. It searches every task in the
dashboard's scope (all statuses, including closed and cancelled tasks beyond
`--closed`); the list is loaded once, when the popup opens. The query matches
like this, newest task first:

- `#289` or `!289` matches tasks whose review number is exactly 289 (not 28 or
  2890), whatever the review's label says; titles and ids aren't searched;
- digits alone (`289`) match that review number, or ids starting with those
  digits;
- any other text, a lone `#` or `!` included, matches titles containing it
  (ignoring case) or ids starting with it.

Numbers are compared as typed (`042` is not review 42, though it still matches
an id starting `042`). Review labels and URLs aren't searched as such.

`choco task list --search` uses the same rules.

Every printable key is typed into the query, so `j`, `k` and `q` go into the
search instead of moving or quitting. `↑` `↓`, `Ctrl-P` `Ctrl-N` and `PgUp`
`PgDn` move the selection, `⏎` opens the selected task's detail view (also for
a task that is not on the board) and `Esc` closes the popup, leaving the
dashboard as it was. `Ctrl-C` still quits. If the load fails the popup shows
`could not load tasks: …`; close it and press `/` again to retry.

Actions apply to the selected task (the open one, in the detail view):

- `r` asks `Retry "<title>"? Its stage runs again. [y/N]`; `y` runs
  `choco task retry` (resuming the agent session when it can) and reports
  `retried: resumed` or `retried: fresh`. On a task that is not stuck it says so
  and sends nothing.
- `c` asks `Cancel "<title>"? This kills its agent and deletes its worktree and
  branch. It cannot be undone. [y/N]`; `y` cancels the task. The dashboard never
  keeps the work (`--keep` is `choco task cancel` only).
- Any key but `y` closes the question and sends nothing. A daemon error is shown
  verbatim on the bottom line, and a success refreshes the list at once.
- `s` writes a reply in your editor and sends it, like `choco task send`.
  The dashboard hands the terminal to the editor (the screen is redrawn when it
  exits) on a new empty file named `choco-message-<first 8 characters of the id>-<pid>-<n>.md` in the
  temp directory. The editor is `$VISUAL`, else `$EDITOR`; there is no `vi`
  fallback, and with neither set `s` says so on the bottom line and points to
  `choco task send <id>`. The value runs through `/bin/sh -c`, so arguments
  work (`VISUAL="code -w"`). Saving text sends it (trailing whitespace
  trimmed) and reports what the daemon did, naming the task by its short id
  (the first 8 characters): `recorded for later turns of <id>; its state is
  unchanged`, `gate answer for <id> recorded` (with `; the next stage is held
  until resume` when `held` is `true`) or
  `recorded and handed to the chat of <id>`.
  An empty or whitespace-only file sends nothing and says so. The daemon decides
  which tasks take a message: its refusal is shown verbatim as `send failed: …`
  (also for a daemon that is down), and `send timed out: …` means the daemon may
  have recorded it. A failure after the message was recorded shows the
  daemon's account instead (`message … was recorded …`). If the editor exits
  non-zero or is ended by a signal, nothing is sent. Whenever the send doesn't
  succeed, the file is kept, a recorded one included. The bottom line shows the cause
  first and, when the line is too narrow, shortens the path to
  `; kept: …/<file name>`; at about 100 columns or more it shows
  `; your text is in <path>`. A cause that is cut on screen (a long daemon
  refusal, the editor's exit status) is never lost: quitting prints, on stderr,
  one line per kept file with its full path and a second line with the full
  cause (`why it was kept: …`), and one line for each send that had no
  answer yet. The file is removed once the send succeeds or when it
  holds nothing.
- `o` opens the review's URL with `open` (macOS) or `xdg-open`. In the status
  view it uses the task's loaded details, and only until they load the list's
  row; in the list, the selected row. Over SSH (`SSH_CONNECTION` or `SSH_TTY`
  set) it launches nothing and shows `Review <label>: <url>` on the bottom line
  (cut with `…` if the line is too narrow; `choco task status <id>` prints it
  whole). With no published review it says `no review yet`.

If the daemon goes away the last data stays on screen, the bottom line turns red
(`daemon unreachable: …; retrying every 2s (data 34s old)`) and polling goes on,
so the dashboard recovers on its own.

## Per-role flags and changing a task's config

A workflow can declare more than one role — the built-in `coding-task` has a
`coder` and a `reviewer` — and each role resolves its own CLI, model and system
prompt. The `--role-*` flags on `choco task create` set the task-level layer.
Each is `ROLE=VALUE` and each is repeatable:

| Flag | Sets |
|---|---|
| `--role-cli ROLE=CLI` | which agent adapter runs that role (`claude` or `omp`) |
| `--role-model ROLE=MODEL` | that role's model; a Claude or omp model may end in `:<level>` ([effort level](models.md#effort-level)), default `high` |
| `--role-system-prompt ROLE=TEXT` | that role's system prompt, inline |
| `--role-system-prompt-file ROLE=PATH` | the same, read from a file |

`--config '<json>'` is the escape hatch for anything the flags don't cover.
The layers, the adapters, an example and the details are in
[models.md](models.md).

`task reconfigure` merges into a task's existing config, so changing one
role leaves the task-wide `--repo` and every other role alone:

```
$ choco task reconfigure <task-id> --role-model coder=haiku
```

It takes effect on the task's **next** turn: role config is re-read from the
database on every stage entry and never cached, so a session already running
keeps the config it started with.

## Other flags

- `--repo <path>` on `task create` sets the task's directory (stored as
  `config.cwd`). Defaults to the project's folder when the project has one. A
  worktree workflow (all the coding built-ins) forks from it, so it needs an
  absolute path to a Git repository there; the task then runs in its own linked
  worktree of that repository, not in that directory. With neither a folder nor
  `--repo`, or with a path that isn't in a Git repository, creating such a task
  fails with an error and nothing is created. A non-worktree workflow such as
  `chat` needs no repository: it runs in that directory, or in the daemon's own
  working directory when there is none.
- `--base <ref>` on `task create` is the commit the task's worktree forks
  from: a `<remote>/<branch>` (fetched first), or any local branch, tag, SHA
  or `HEAD`, used as the repo has it. Without it, the task forks from the
  remote's default branch, freshly fetched (`origin`, or the only remote), or
  from the repo's HEAD when it has no remote. A ref that doesn't resolve, or
  a failed or timed-out fetch, creates nothing. Only valid for a worktree
  workflow. `choco task status` shows the result on its `Base` line.
- `--closes <n>` on `task create` names an issue the task's pull request
  closes. An issue number is a positive whole number with no sign, no leading
  zero and no `#` (`12`, not `#12`). Repeat the flag for several issues
  (`--closes 152 --closes 126`); naming one twice, or 0, is rejected and
  creates nothing. Without it the PR closes nothing, and a `#N` in the title
  only links. `choco task status` shows the list on its `Closes` line.
- `--base-url <url>` targets a daemon on a non-default port, e.g. one
  started with `CHOCOFACTORY_PORT=41500`.
