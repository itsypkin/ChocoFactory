# Writing and customising workflows

A workflow is a YAML file that defines a task's stages, roles and routing. This page covers where a workflow comes from, how to keep your own in a project's folder, and how to write one: routing on an agent's verdict, what an agent can see, read-only roles, human gates and parallel stages. Back to the [README](../README.md).

## Project workflows

A project can have a folder of its own (`repo_path` in the API), set at
creation or after the fact:

```
choco project create acme --folder ~/code/acme
choco project update acme --folder ~/code/acme
```

`choco project update acme --no-folder` clears it.

`--folder` is resolved to an absolute path client-side (a relative path,
including `.`, works) before the request is sent, and must already be an
existing directory — it does not need to be a Git repository.

A task's workflow comes from **one of three places, checked in this
order**:

1. an explicit path: `choco task create --workflow <path-to.yaml>` (anything
   containing `/` or ending in `.yaml`/`.yml`; its prompts and scripts
   resolve next to it);
2. the project's folder: `<folder>/.chocofactory/workflows/<name>.yaml`, if
   the project has a folder and that file exists;
3. the built-in of that name, embedded in the daemon binary.

The first match wins, and a task's `--repo` doesn't change which folder is
searched. A folder's `.chocofactory/workflows/` has one
`<name>.yaml` per workflow, plus a
`prompts/` directory and a `scripts/` directory next to it for any prompt or
script files the workflow references by relative path (`prompts/coder.md` in a workflow at
`<folder>/.chocofactory/workflows/coding-task.yaml` resolves to
`<folder>/.chocofactory/workflows/prompts/coder.md`). This is the whole point
of a project workflow: a team's own stages, roles, models and prompts. When
the folder is a Git repository they can be reviewed and versioned alongside
the code they work on, rather than living only on whoever's machine runs the
daemon.

A task created with no `--repo` of its own defaults to the project's folder
(as `config.cwd`), so registering a Git repository as the folder is also what
makes `--repo` optional on every task under it. A worktree workflow (all the
coding built-ins) needs a Git repository. A project with no folder, or with one
that isn't in a Git repository (a plain folder holding several repositories,
say), supplies none: pass `--repo <absolute-path>`, naming the repository the
task works in. A worktree task that is given no repository can't start, while a
task without a worktree, such as `chat`, needs none; see
[several repositories under one folder](plans.md#several-repositories-under-one-folder).

`choco project init-workflows <project>` seeds the project's folder, which
need not be a Git repository, with all three built-in
workflows (`chat`, `coding-task` and `coding-task-planned`) and their
`prompts/` and `scripts/` as a starting point —
never overwriting a file already there, so it is always safe to run again:

```
$ choco project init-workflows acme
Seeded /Users/you/code/acme/.chocofactory/workflows
  created   /Users/you/code/acme/.chocofactory/workflows/chat.yaml
  created   /Users/you/code/acme/.chocofactory/workflows/coding-task.yaml
  created   /Users/you/code/acme/.chocofactory/workflows/coding-task-planned.yaml
  created   /Users/you/code/acme/.chocofactory/workflows/prompts/coder-system.md
  created   /Users/you/code/acme/.chocofactory/workflows/prompts/coder-turn.md
  ...

If the project folder is a Git repository, commit this directory so the team shares it. From the project folder, run: git add .chocofactory/ && git commit
```

From there, edit the seeded files freely (rename `coding-task.yaml` to
something like `express-sonnet.yaml`, add a second `deep-opus.yaml` with
different roles/models — a workflow file *is* the unit of configuration
here, there is no separate project-settings layer). If the folder is a Git
repository, commit `.chocofactory/` so every teammate's
`choco task create --workflow ...` resolves the same file.

**Trust implication:** a project folder's `.chocofactory/workflows/` can
define `shell` stages, which the daemon runs as ordinary subprocesses on
whatever machine it's on. Registering a folder on a project means trusting
everything under that folder's `.chocofactory/` the same way you'd trust a
Makefile or CI config, whether or not the folder is a repository — there is no
separate approval step before those commands run.

## Which workflow file a task ran

Every task records the exact workflow file it started from — its
canonical absolute path and a SHA-256 of its contents at that moment — and
`choco task status` shows it:

```
$ choco task status bb93ada3
...
Workflow       coding-task
Workflow file  /Users/you/code/acme/.chocofactory/workflows/coding-task.yaml  [3f2a9c1e0b7d]
Status         open
```

A task running a built-in records `builtin:<name>@<version>` instead of a
path, and `choco task status` labels that line `Workflow`. A built-in task
follows the daemon: it runs whatever the current binary ships, and status
says "built-in updated since task start" when that differs from what it
began with.

If the file has since been edited, the line is suffixed
`(changed since task start)`; if it has been deleted, `(missing)` — either
way the task keeps running (or, for a deleted file, keeps failing to
reload) with no separate warning elsewhere. A task created before this
existed shows no `Workflow file` line at all.

## Customising workflows

- **Eject.** `choco project init-workflows <project>` copies the built-ins in
  this version of the daemon into the project's folder as a starting point.
  Later upgrades don't change the copies.
- **A file of your own.** `choco task create --workflow <path-to.yaml>` runs
  that file as is, without putting it in a project's folder. To try an unmerged change to
  a built-in, point it at the checkout:
  `--workflow <checkout>/workflows/coding-task.yaml`.
- **A workflow-level setting.** A poll stage's `env:` passes settings to its
  script. For example, `checks_polling` has `CI_RERUN_FAILED`, which turns on
  the re-run of failed CI jobs; see
  [CI re-run](coding-task.md#ci-re-run-of-failed-jobs-opt-in).

## Migrating from the old global folder

Older versions copied the
built-ins into `~/.config/chocofactory/workflows/` and never updated
them. That folder is no longer read. At startup the daemon logs how many
stale built-in copies it is ignoring, and warns about every other file in
it (an edited copy, a custom workflow) with the two ways to keep using it:
pass the file with `--workflow <path>`, or move it with its `prompts/` and
`scripts/` into a project folder's `.chocofactory/workflows/`. It also warns when
open or stuck tasks still point into the folder. The daemon never
modifies or deletes anything there; delete it yourself once no task uses
it. Tasks that already recorded a path into it keep running that file.

## Security

A project folder's `.chocofactory/workflows/` and any `--workflow` file
can run shell commands as you, whether or not the folder is a repository.
Pointing choco at an untrusted folder or file trusts its workflows.

## Routing on an agent's verdict

Every agent turn is launched with an MCP tool, `report_outcome`, that lets
the agent state its verdict explicitly instead of the engine trying to guess
one from its reply's text. (It also gets a read-only `get_context` tool for
reading back its task's recorded input and earlier stage results; reading
never reports or completes a turn, see [context.md](context.md#the-agent-tool).)
The whole rule a workflow author needs is one sentence:

> A stage routes on the agent's own verdict **if and only if** it declares
> `capture: json`. Its `on:` keys are the allowed verdicts.

That's it — a prompt never needs to describe the tool or list the outcomes, though it may refer to them (see [A second exit to a human](#a-second-exit-to-a-human)). Given

```yaml
internal_review:
  kind: agent_turn
  role: reviewer
  capture: json
  on: { approved: describe_pr, changes_requested: revising }

describe_pr:
  kind: agent_turn
  role: writer
  capture: json
  on: { done: open_pr }
```

the daemon derives, from each stage's `on:` keys alone: the tool's allowed `outcome`
values, its description, and (via `--append-system-prompt`) the instruction
telling the agent to call it before ending its turn. There is no second copy
of `approved`/`changes_requested` to keep in sync — change the `on:` map and
every agent-facing part of the contract changes with it.

The tool is present on *every* agent turn, and every stage that can finish
on its own (anything but a standing `on: {}` session like chat; a branch of a parallel group also has an empty `on:` but must still report) has to call
it to finish. A stage without `capture: json` may only report `done`, the
one outcome it advances on. A branch of a [parallel group](#parallel-stages)
reports one of its `results:` instead of an `on:` key.

A stage can also require the report itself to carry named sections:

```yaml
internal_review:
  kind: agent_turn
  role: reviewer
  capture: json
  report_sections: [Branches → tests, States, Findings, Dismissed]
  on: { approved: describe_pr, changes_requested: revising }
```

Each name must appear as a heading in the report's `summary`, with
something under it (`Findings: none` counts). Headings are matched
forgivingly — `## Findings`, `**Findings**`, `- Findings`, `1. Findings`
and `Findings:` are the same thing, `->` and `→` are interchangeable, and
a bullet that merely *starts* with a section's name ("- Side effects of
the retry are untested") is a list item, not a heading. A report that
leaves a section out is rejected with an error the agent can act on and
call again.

The list reaches the agent through the tool's own schema, so a stage that
opts in needs no prompt changes to work. A prompt that explains the
sections anyway — `coding-task`'s reviewer does — is a second copy of the
list, and a test keeps the two from drifting.

This is how a verdict is kept from being cheaper than the work behind it: a
reviewer that stops at its first blocking finding has no walk to write down. Because parking a turn costs a human, the rule bends
before it breaks — after two rejections the report is accepted as it stands, with the
missing sections named in the tool's reply on the task's timeline.

### A second exit to a human

A working stage can have an exit besides `done`. It declares `capture: json` and lists the extra outcome in `on:`, pointing at a `human_gate`:

```yaml
coding:
  kind: agent_turn
  role: coder
  capture: json
  on: { done: internal_review, blocked: blocker }

blocker:
  kind: human_gate
  capture: text
  on: { resumed: revising }
```

The agent sees the accepted outcomes in its instruction ("It must be one of: …"), and the tool refuses any other. So a prompt can make the exit conditional on the outcome being listed, as the shipped `coder-system.md` does for `blocked`: the same prompt stays correct on a stage that has no such exit. The agent's report is kept as `stages.coding.summary` (with `capture: json`), so a later stage, which is a fresh session, can template it back in. The built-in `coding-task` uses this shape so that a coder who meets a rule it must not break can stop at `blocker` instead of finishing (see [docs/coding-task.md](coding-task.md)).

### When a turn counts as complete

The CLI's end-of-turn line doesn't mean the work is done: an
agent waiting on a background sub-agent or a long test run ends its turn and
is woken when that finishes. So the daemon treats a turn as complete only
when an accepted `report_outcome` call is followed by a later clean end of
the agent's own run. On omp each run of the main agent (from its start to the
point where it yields) is one such end, and it is the run's own final status
that counts, so a woken run is judged by itself: it does not inherit an
earlier prompt's success, and a run that errors or is aborted never completes
the turn. A successful prompt result, the session settling, and a tool
iteration finishing complete nothing (a prompt that fails before the agent
runs, and a built-in command, are ended by their own response). An accepted report in the history alone is not an
applicable outcome:

- A turn that ends without reporting is left open. After 5 minutes with no
  output it's nudged (up to 3 times); after that it's closed, and the task is
  marked `stuck`. (In a [parallel group](#parallel-stages), where this section
  says the task is marked `stuck`, the branch fails instead, and the task
  parks once no branch is running.)
- The exception is a turn whose CLI says background work is still pending.
  Claude Code reports the session's running background jobs by name; omp
  reports only that background work is awaited (it names no jobs), and says
  when the session settles. While work is signalled pending, a report-less
  turn is not nudged. A `job_wait` `session_note` marks the start of each
  wait. The 60 minutes are a total for the whole turn, summed over all its
  waits: the main agent starting to run again ends a wait (running time costs
  none of the budget), and a wait that begins after it ended again without
  reporting gets only what is left, never a fresh 60 minutes. The deadline
  the note shows is what remains of that budget if the turn keeps waiting;
  it is not a promise to close then. When the total is used up (or was
  already used up when a wait would begin), choco attempts to send the turn
  one final message saying its time limit is reached, asking it to stop its
  background jobs and call `report_outcome` with what it has, and a
  `job_wait_final` `session_note` marks it when that note's write succeeded (listed by
  `choco task events`, not shown in `choco task status`). After that message the turn gets no further wait and
  no nudge. If it reports (the report is accepted) and then ends cleanly, it
  completes like any turn. If it ends again without an accepted report, it is
  closed as `no_report` with a second `session_note` (present only when its
  write succeeded) and the task is marked `stuck`. The final message is attempted, not guaranteed: the other existing
  end paths still apply as before (the idle reaper, a clean exit before
  answering, a pending-clear at the deadline instant, and the usual ranking of
  end reasons). An empty job list
  is not evidence that nothing is pending: for omp the notes say "pending
  background work; job list unavailable".
- Limit: only work the CLI actually signals as pending is protected. A named
  omp background service can stay live while omp reports nothing pending and
  has settled. That turn follows the ordinary silence rule: after five minutes
  it can be nudged, and if the accepted report and a later clean end do not
  arrive before the nudges run out, it closes as `no_report` and the task is
  marked `stuck`. A service that wakes the agent, which reports and ends
  before then, completes normally. Neither outcome is guaranteed.
- Once a turn has reported and ended, its process has 30 seconds to exit. If
  it's still running, choco sends SIGKILL to the process and what the turn
  started. Sending the signal does not prove anything died, so the task
  advances only if the cleanup is then verified: the end-of-turn sweep ran,
  the output stream ended on its own, the last check of the process table saw
  nothing of the turn's alive with no read of it having failed during the
  turn, and the process was reaped. Then the turn counts as complete, as if
  the process had exited on time: its report goes through the same checks as
  any completed turn (a read-only role's worktree check, the capture, the
  stage's routing), and if they pass it is applied once. Verified cleanup
  makes the report eligible; it does not by itself advance the task, and a
  task cancelled meanwhile is not advanced. Otherwise
  (a process still seen at the last check, or a process table that could not
  be read) the run ends `lingered` and the task is marked `stuck`, rather than
  advancing past work that may still be landing; the accepted report stays on
  the timeline, and retry starts a fresh session. Verified covers what choco
  can see (see the blind spots below). A process that exited on its own, with
  nothing of the turn's left alive, does not park the task either.
- A turn cut off by a usage limit stays incomplete even if it had already
  reported: the cutoff ends it with an error, never a clean end. If its
  process outlives the grace period and the cleanup is verified as above, the
  run still ends `interrupted` (as it would with nothing left running), so
  `choco task retry` can resume the same conversation when the usual rules
  allow it. This holds only when the usage limit was the last thing the main
  agent met before its turn ended with an error. A limit the main agent
  recovered from does not count: any message, thinking, tool call, tool result
  or start of execution by the main agent after the limit, or a clean end of
  its turn, withdraws it, and the run stays `lingered`. A sub-agent working
  after the limit neither withdraws it nor confirms it. An unverified cleanup
  ends `lingered` as well.
- Output that arrives after a turn completed stays on the timeline, flagged
  `after_completion`. Nudges and kills appear as `session_note` events, as do
  the `execution_started` notes ("main-agent activity observed") that omp
  leaves each time the main agent starts running; they say only that the agent
  was active, not that anything completed or what woke it. A note is present
  only if its own write succeeded.
- However a turn ends (reported, closed, cancelled, daemon stopped, or the
  agent crashed), choco then sends SIGKILL to the processes it can prove the
  turn started. That includes background jobs the agent's tool ran in sessions
  and process groups of their own (Claude Code runs every Bash call in a
  new session), such as a hung `cargo test` or a dev server. They are
  listed in a `leftovers_killed` `session_note`. Sending SIGKILL does not
  prove a process died, so choco reads the process table again and the note
  says what that last check saw. The last check covers the agent, its process
  group and the processes choco can prove belong to the turn. A process it
  signalled that the last check no longer sees is "killed"; one the last
  check still sees is "still running at the last check", never "killed", and
  appears in that clause only. When the group signal was delivered, the
  "killed" clause names only processes outside the agent's own process group
  that were signalled (the group's members are the group signal's), though the
  leader and group members the last check still sees appear in the "still
  running" clause. A turn whose only live processes were in that group, and are
  gone by the last check, has no `leftovers_killed` note. A failed group
  signal is added to a note that lists a survivor, but it does not make the
  group a survivor by itself: the last check decides. A `leftovers_unchecked`
  note means choco could not read the process table at least once, so nothing
  confirms the turn's processes are gone, whatever the other notes say, and
  the "killed" wording is replaced by "sent SIGKILL ... could not confirm".
  The notes are diagnostics: they do not change how the turn ended. Only the
  verified result of this cleanup does, in the two cases above (a completed
  turn stays complete; a usage-limit cutoff ends `interrupted`), and only for
  a turn whose process had to be killed at the grace period. Whether the turn
  lingered is decided by what the check before the kill saw and what the first
  rounds of the sweep had to signal; the extra waiting for a leader or group
  member that is still exiting does not count towards it. That also holds across the turn's cleanup sites (a
  cancel, pause or shutdown kill, then the grace kill, then the end-of-turn
  kill): a process an earlier site signalled before its stop point is counted
  once and not again. The exception: a process an earlier site signalled only
  in those extra rounds is still listed as signalled, and the grace site
  counts it once towards the lingered decision even if it has exited by
  then. Carrying it looks for and signals nothing; when that is all that
  made the run lingered, the `lingered` note says that an earlier cleanup of
  the turn sent SIGKILL to a process, not that it died or what grace found or
  signalled (grace may have signalled that process again; the earlier count
  covers it). A process signalled early might have exited on its own before
  the grace check, and that counts as lingering (the run is `lingered` unless
  the cleanup is verified as above). The extra-round finds of the
  grace site itself and the end-of-turn site's are not carried. The survivor
  list and the "still running" clause of the note report the final observation
  of a site's sweep: the processes that check
  saw alive, including one choco had signalled whose marker and tree link are
  gone by then. The last-check warning in the daemon log reports the same
  observation, but it is logged only when the sweep used all its rounds and
  was still seeing processes then; a sweep that ends earlier, with nothing
  left to signal or watch, logs no such warning, and the note is the record.
  Two such processes are "2 still running", and that is two processes seen,
  not two kills or two deaths. A later site's check replaces an earlier
  one's. A check that could not read the table is still unknown, also after a
  SIGKILL was delivered: it never counts as zero survivors. A
  process counts as the turn's if it
  descends from the agent, was seen descending from it earlier, carries
  the turn's marker in its environment, or shares a session with one that
  does. choco never signals anything else. One blind spot: on macOS the OS
  hides the environment of Apple's own binaries (`/bin/zsh`, `/bin/sleep`,
  `/usr/bin/perl`), so a foreground `nohup /bin/sleep 999 &` that left the
  agent's process tree before the turn ended, and shares no session with
  anything else of the turn's, survives. Anything you built or installed
  (cargo, test binaries, node, Homebrew Python) is found. A process started
  through a service manager (`launchctl`, `systemd-run`, `docker run`) or
  as another user is out of reach. Two more blind spots: a process that
  drops its environment (`env -i`) and leaves both the agent's process tree
  and its session before choco has seen it descend from the agent is not
  found; and on Linux, a process whose `/proc/<pid>/environ` cannot be read
  (setuid/setgid programs, or one that made itself non-dumpable) carries no
  readable marker, so it is found only through the tree, an earlier sighting
  or a shared session.

A sub-agent calling `report_outcome` doesn't count, and neither does a call
the tool rejected.

Malformed output from the Claude CLI doesn't count either. Claude omits
`is_error` on a successful tool result; that is the supported success form,
not malformed output. Anything else that is not `true` or `false` is
malformed. Each refusal produces an `error` event whose message begins
`malformed CLI output:`; it appears on the timeline when the ordinary event
write succeeds, and a failed write is not retried:

- A line with a `parent_tool_use_id` that is not a non-empty string or null
  is discarded whole when it would have produced events, and none of those
  events counts as a report, a call, a result or an end. Lines that produce
  no events anyway (unknown types, ordinary rate-limit and successful control
  lines) are not refused for the parent's shape alone. A `result` line
  refused this way is replaced by an error end with unknown usage, whatever
  its own flag said: nothing from its payload counts, but its loss can't turn
  an unfinished turn into a success. The cost: an unfinished main turn fails
  if any helper's end arrives with a malformed parent, because its scope
  can't be known. That shape has not been seen in real Claude output.
- A `tool_use` or `tool_result` block with a missing or malformed id, name or
  `is_error`, or a `tool_use` id reused for a different tool name, is refused
  as a block: its report call or successful result doesn't count. Valid
  blocks in the same line are still taken.
- A main-agent `result` line whose `is_error` is not `true` or `false` fails
  an unfinished turn as an error, not a clean end. It doesn't reopen or
  reclassify a turn that has already completed: the late end is recorded,
  marked `after_completion`, if its own write succeeds (that write is
  independent of the diagnostic's), and it does not change the completion.
  The run's final status still follows the usual cleanup rules; for
  example, a process still alive after the grace period ends it as
  `lingered`, unless the turn had completed and the cleanup is verified. A sub-agent's stays scoped to that sub-agent.

## What an agent inherits from your Claude setup

One thing is never inherited: the daemon's own `CLAUDE_CODE_EFFORT_LEVEL`.
The role's effort comes from its model string
([Effort level](models.md#effort-level)).

By default an agent role runs isolated from the operator's own Claude Code
setup: no `~/.claude/CLAUDE.md`, no user plugins, hooks or output style, no
MCP servers other than the daemon's and the ones the role's workflow chooses
([below](#chosen-mcp-servers-and-blocked-tools)), no skills, no memory, no
built-in `ReportFindings` tool, and no timer or wait tools (`ScheduleWakeup`,
`Monitor`, `CronCreate`, `CronDelete`, `CronList`, `RemoteTrigger`):
an agent that ends its turn to wait on its own timer races the daemon's
nudge clock. Chat keeps `ScheduleWakeup` and `Monitor` but can't use the cron
or remote-trigger tools. The task repo's own `CLAUDE.md` and `AGENTS.md`
files are read: the root ones at start, nested ones when the agent reads a
file in that folder. The scope is the role's working directory, not the git
root, so a custom `worktree: false` workflow whose task runs in a repo
subfolder doesn't get the repo-root files (the built-ins all use worktrees).
Instruction files in folders above the repo are not,
and neither is `~/.claude/CLAUDE.md`. `AGENTS.md` depends on Claude
Code's built-in agents-md plugin; if a session's plugins don't include it, an
`error` event on the timeline (and a daemon-log warning) says so. The repo's
`.claude/settings.json` still applies, including any hooks or plugins that
repo enables: they belong to the code being worked on. The repo's
`.claude/settings.local.json` is *not* read: it is the operator's personal
file, and in a task's linked worktree Claude Code would resolve it to the
main checkout's. Your user settings (`~/.claude/settings.json`) are not
read either, so a preference set there doesn't reach the agent: with
`includeCoAuthoredBy: false` only in your user file, the agent's commits still
carry the `Co-Authored-By` trailer. Two ways to change that:

- **`claude_settings`** on the role (below) passes Claude Code settings to
  the role's agents without loosening anything else. It works in a repo you
  don't own, which committing `.claude/settings.json` does not.
- **`inherit_operator_config: true`** on the role brings in your whole setup:
  settings, plugins, hooks, MCP servers and `~/.claude/CLAUDE.md`.

Committing `"attribution": {"commit": "", "pr": ""}` to the repo's
`.claude/settings.json` also turns the trailer off (`attribution` is the
current key; `includeCoAuthoredBy: false` is older, deprecated, and still
honoured). A role can loosen the rest in the workflow file:

```yaml
roles:
  coder:
    skills: [run-tests]   # skills it may invoke; omitted = none
    memory: true          # use a memory (see below); omitted = none
  chat:
    inherit_operator_config: true   # your full setup, minus cron/remote-trigger tools
```

`skills`/`memory`/`mcp_servers` can't be combined with `inherit_operator_config`.

### `claude_settings`: Claude Code settings for choco's agents

`claude_settings` is a YAML mapping of Claude Code settings, written for choco's
agents and merged into the `--settings` JSON the daemon passes to `claude`. It
can be set in `~/.config/chocofactory/config.yaml` under `roles.<name>` and in a
workflow file's `roles.<name>`. Choco never reads your own Claude settings files.

```yaml
# ~/.config/chocofactory/config.yaml: no Co-Authored-By trailer, for every
# workflow whose role is called `coder`
roles:
  coder:
    claude_settings:
      attribution: {commit: "", pr: ""}
      env:
        ANTHROPIC_BASE_URL: https://gateway.example.com   # routing, not a secret
```

- **Layers.** The workflow file wins over config.yaml, top-level key by key,
  with no deep merge: if config.yaml sets `env` and `attribution` and the
  workflow sets `env`, the result is the workflow's `env` and config.yaml's
  `attribution`. Task config (`--config`, `--role-*`, `choco task reconfigure`)
  can't set it; a `claude_settings` key there is ignored.
- **A top-level `null`** removes that key: it wins over the other layer, and
  is then not sent, because Claude Code discards the whole settings object when
  it meets one. Missing, `null` and `{}` all mean "nothing extra".
- **Shape.** It must be a mapping with string keys at every depth, no YAML
  tags, and no `.nan`/`.inf`; anything else is a load error naming the role.
  Choco doesn't check values against Claude Code's schema.
- **Isolated roles.** Choco writes its own scope last: `claudeMdExcludes` is
  replaced by its scoped glob, and its entry in `pluginConfigs` is set (other
  `pluginConfigs` entries a workflow wrote are kept). An isolated role's `env`
  must be a mapping, because choco adds a variable to it (below).
- **The chat role** (`inherit_operator_config: true`) gets a `--settings`
  argument only when its `claude_settings` is non-empty, and then it beats your
  own user settings.
- **Workflow-only keys.** `hooks`, `disableAllHooks`, `enabledPlugins`,
  `extraKnownMarketplaces`, `pluginConfigs`, `outputStyle`, `claudeMdExcludes`,
  `enableAllProjectMcpServers`, `enabledMcpjsonServers` and
  `disabledMcpjsonServers` run code or change what an agent loads, so only a
  workflow file may set them. In config.yaml the daemon refuses to start,
  naming the role and the key; if you add one while the daemon runs, that
  role's next turn parks the task `stuck` naming the role and the key, and
  `choco task retry` runs it once the file is fixed.
- **omp.** A role on `cli: omp` can't take `claude_settings`. It is refused
  where an unknown `cli` is: when the workflow loads, when the daemon starts,
  when a task is created or reconfigured, and at turn start.
- **Secrets.** The settings travel on the command line, so `ps` shows them. Put
  secrets (API keys, tokens) in the daemon's own environment, which agents
  inherit (with [`daemon.env.clear`](cli.md#the-daemons-environment), name them
  in `pass` or `set`; every agent and shell stage can then read them); use
  `claude_settings` for non-secret login and routing values such
  as `apiKeyHelper` or an `env` block setting `ANTHROPIC_BASE_URL`,
  `CLAUDE_CODE_USE_BEDROCK` or `CLAUDE_CODE_USE_VERTEX` (an `env` value there
  does reach the request). If you are also logged in with OAuth and set none of
  these, the agent's traffic goes straight to Anthropic, past your gateway,
  with no warning.
- **Typos.** A mistyped key inside `claude_settings` is ignored by Claude Code. Check
  `claude_settings_keys` in the session's `session_meta` event: it lists the
  top-level key names the turn ran with (never a value).
- **A value Claude Code rejects.** Claude Code discards the role's whole
  settings when one value is invalid, and an isolated role would then run
  unscoped. To catch this, an isolated role with non-empty `claude_settings`
  gets one random variable added to the settings' `env`, and choco's tool
  server checks that Claude Code passed it on. If not, the task parks `stuck`
  naming the role, normally before the agent gets its prompt, with the session ended
  `claude_settings_rejected`. If choco can't tell (the tool server failed, or
  the CLI refused the status request), the session ends
  `claude_settings_unconfirmed` and the `error` event says why. Fix the value
  and run `choco task retry`; it starts a fresh session. The variable is
  recorded nowhere. A rejected value in the chat role's settings is not
  detected: chat has no choco scope to lose. A CLI that never answers the
  status request is closed by the idle reaper (`reaped`), not by this check.

`memory: true` means different things on the two CLIs, so one workflow file
runs on either, but the two never share:

- **Separate memories.** A claude role uses your own Claude auto-memory for
  the repo, shared with your own Claude sessions. An omp role uses a memory
  choco keeps for the choco project. Nothing passes between them.
- **Shape.** Claude: notes files the agent writes. omp: saved conversations
  and facts stored with `retain`, found by word matching at session start or
  with `recall`.
- **Where and how long.** omp: `~/.config/chocofactory/omp/memory/<project-id>/`
  (the id is shown by `choco project list`), kept until you delete
  the folder by hand. Choco removes it when its project is deleted, but
  `DELETE /projects/{id}` refuses a project that has any task or plan, and
  neither is ever deleted, so in practice it stays. Delete the folder while no
  omp turn of the project runs.
- **Scope.** Claude: per repo. omp: per choco project, so two projects on one
  repo don't share.
- **Failure.** If omp can't open the store at startup, the turn fails naming
  the role and the store path. The check can't see every way memory can
  fail: a memory tool reporting "not initialised" means the turn ran without
  memory. If that matters,
  `choco task retry` re-runs the stage once the task is stuck.
- **Parallel turns.** Memory roles of one project start one at a time, so
  two started together don't open the store together. Two omp sessions that
  did open it together were seen to leave one with a memory tool reporting
  "not initialised"; if you see that, the turn ran without memory. If that matters,
  `choco task retry` re-runs the stage once the task is stuck.

None of `skills`, `memory`, `inherit_operator_config`, `mcp_servers` or
`disallowed_mcp_tools` can be set from task config (`--config`, `--role-*`) or the global
config file: only a workflow definition can loosen what its agents see.
`claude_settings` may also come from the global config file, minus the
workflow-only keys above, and never from task config. The
built-in `chat` workflow inherits your setup; `coding-task` is isolated. A
copy of `chat.yaml` you made yourself (in a project folder, or run with
`--workflow <path>`) needs `inherit_operator_config: true` added by hand to
keep that behaviour.

Each session's `session_meta` event records what it actually ran with: the
CLI version, model, tools, MCP servers, plugins, skills, the isolation
it was launched under, and the key names (never the values) of its
`claude_settings`.

### Chosen MCP servers and blocked tools

A role on `cli: claude` can name the MCP servers its agents get, and hide
chosen MCP tools, without turning on `inherit_operator_config` (which brings in
your whole setup):

```yaml
roles:
  investigator:
    cli: claude
    mcp_servers:
      notion: { type: http, url: https://mcp.notion.com/mcp }
      logs: { type: stdio, command: /usr/local/bin/logs-mcp, args: [--read-only] }
    disallowed_mcp_tools: [notion/notion-delete-pages]
```

- **`mcp_servers`** is a mapping from a server name to `type: stdio` with a
  `command` (and optional `args`, a list of strings), or `type: http` or
  `type: sse` with a `url`. The agent gets these next to choco's own server, and
  no other MCP server from your setup. The definition is read as plain YAML
  into those shapes, so a missing `type`, `command` or `url`, or a member the
  type doesn't take, fails the load with serde's own error. Choco doesn't
  connect to a server, look for the executable or read the URL. A server name is nonempty ASCII
  letters, digits, `_` and `-`, and any other name is refused when the
  workflow loads. `chocofactory` is choco's own name and is refused. An empty `{}` is allowed and adds
  nothing. It can't be combined with `inherit_operator_config`. Choco passes
  `--permission-mode bypassPermissions` only when the workflow has `worktree: true`,
  which is off by default. Without it, a connected server does not authorize its tools:
  Claude Code applies its effective permission rules (the repository's Claude settings,
  the role's `claude_settings` and any managed policy), and a call that still needs
  approval can be refused.
- **`disallowed_mcp_tools`** is a list of `server/tool` or `server/*` entries
  that Claude Code hides from the role, in either mode (an inheriting role may
  use it too). The server and the tool are written as Claude Code exposes
  them, and each is nonempty and made of ASCII letters, digits, `_` and `-`; `*`
  stands only for a whole tool part. Anything else, parentheses, dots and extra slashes
  included, is refused when the workflow loads. `notion/notion-delete-pages`
  becomes `mcp__notion__notion-delete-pages` and `notion/*` becomes
  `mcp__notion`, and Claude Code's own matching decides what each covers; choco
  doesn't check that the server or tool exists, so a typo can hide nothing, or
  hide something else that the name happens to match. A
  server whose name starts with another server's name plus '__' can lose tools
  too when the shorter name is blocked. Blocking a whole server only hides its
  tools: it doesn't prevent the server from starting, and Claude Code can still
  report a warning for it. Don't block
  choco's own `report_outcome` tool, or the turn can't report.
- **Only a workflow sets them.** Task config (`--config`, `--role-*`,
  `choco task reconfigure`) and the global config can't, and a role on
  `cli: omp` that sets either key, even empty, is refused where an unknown `cli`
  is: when the workflow loads, when a task is created or reconfigured, and at
  turn start. A chat session that is resumed uses the CLI it was recorded with,
  and the same check applies to it. A live chat session keeps the tools it
  started with; a role edit needs a new process (a new turn or retry) to
  change them.
- **Not a sandbox.** Blocking a tool doesn't revoke the server's own access, and
  a role that has `Bash` or another tool can still reach what it reaches. A
  stdio server runs as the daemon's user and inherits the `claude` process's
  environment: the daemon's, as `daemon.env` shaped it, less what choco sets or
  removes for the agent (the effort level, auto-memory).
- **No secrets in the workflow.** A server has no `env` or `headers`
  member, so a definition with either fails to load. Serde's error may name the
  key, like ``unknown field `env`, expected `command` or `args` ``, but it can
  report another problem instead (another malformed member, or a value
  the member's own tag can't take). `args` and URLs are visible in `ps`, so keep secrets out
  of them too. A stdio server's token belongs in the
  daemon's launch environment, which the server inherits. By default the daemon
  inherits it from the shell that launched it. With
  [`daemon.env`](cli.md#the-daemons-environment), `clear: true` drops all of
  that: list the name in `pass` to copy it from the launching shell, or give a
  literal value in `set` (it sits in `config.yaml` as plain text), then run
  `choco server restart`. A hosted server that
  needs a login, Notion for one, is registered once in Claude Code with the same
  name and URL as the workflow (`claude mcp add --transport http notion
  https://mcp.notion.com/mcp`), then logged in through `/mcp` in Claude Code.
  Claude Code reuses that login for choco's agents, whatever registration scope
  or task folder. Choco never reads or manages these logins.
- **Startup warnings.** From the first main `init` of each CLI process, choco
  adds one `error` event (and one daemon-log warning, which names only the
  server and its status) per listed server that
  Claude Code reports as `failed` or `needs-auth`:
  `Claude Code reported MCP server 'notion' as 'needs-auth' at startup`. It
  says what Claude Code reported, not why. The turn is not failed by it and can
  still finish without that server's tools. Other statuses, servers you didn't
  list and anything after startup are not reported by this warning, and a retry
  reports what its own startup says. The startup and name filters apply to this
  warning only. For the init fields choco keeps, including the MCP server list,
  look at the task's `session_meta` event; it is a summary of what choco
  retains, not a complete copy of what the CLI printed.

## Read-only roles

A role that must not change the code (a reviewer, a planner, a writer) can be enforced
rather than just asked nicely. Two role fields do it:

```yaml
worktree: true
roles:
  reviewer:
    cli: claude
    model: claude-opus-5-6
    read_only: true
    disallowed_tools: [edit, write, notebook_edit]
```

- `disallowed_tools` removes tools from the role. The names are
  adapter-neutral: `edit`, `write` and `notebook_edit`, exact lowercase only;
  anything else is rejected when the workflow loads. The `claude` adapter maps
  them to `Edit`, `Write` and `NotebookEdit`. Duplicates are dropped.
- `read_only: true` makes the daemon snapshot the task's worktree (HEAD, the
  branch, `git status` and file contents, ignored files excluded) before the role's turn, and
  compare it afterwards. Bash can still write files, so the denylist alone
  isn't enough. The comparison happens only on stages that conclude (a
  single-shot `agent_turn` with an `on:` map), and on every branch of a
  [parallel group](#parallel-stages) (whose `on:` is always empty). A `read_only` role on a standing
  stage (`on: {}`, as in a chat) gets a baseline but its turns are not checked.

Two rules are checked at load time: a `read_only` role must list all three
names in `disallowed_tools`, and `read_only` needs `worktree: true` on the
workflow, so the check only ever looks at the task's own disposable worktree.

Neither field can be set from task config (`--config`, `--role-*`) or the
global config file; such keys are ignored. Only the workflow definition can
set them.

If the turn changed the worktree anyway, the task is marked `stuck` (in a
[parallel group](#parallel-stages) the branch fails instead, and the task parks
when the group settles) with a reason such as `read-only role 'reviewer' changed the worktree in stage
'internal_review': HEAD 1a2b3c4 → 9f8e7d6; git status changed (3 entries)`,
and a `worktree_changed` event lands on the timeline. Choco detects the
change and parks the task; it does not undo it. Nothing is reverted:
inspect the worktree, reset any change yourself, then run `choco task retry`. A
resumed turn is compared against the baseline of the session it resumes. If
the check can't run (git fails), the task is parked too, never passed
silently. The comparison also runs when the turn crashes, ends without
reporting, or is cut off; the stuck reason then carries both facts. Only a
resumed session keeps its baseline: any other retry starts a fresh session
that baselines whatever is in the worktree, so reset it before retrying.
The check covers HEAD, the branch, `git status` and file contents. It
doesn't cover ignored paths (`target/`, `.omc/`) or anything inside `.git`
(refs, config, hooks). A read-only turn that runs `cargo fmt` or rewrites `Cargo.lock`
trips the check as well, and that is intended. The built-in reviewer and
writer, and the planner in `coding-task-planned`, are read-only. That is
detection, not a sandbox: a writer that changes a checked file parks the task,
but a write to an ignored path, to `.git`, or outside the worktree is not seen,
and a plain retry of a failed read-only turn can accept an unreset change as
its new starting point, so inspect and reset before retrying.

## Operator messages and your prompts

Whatever the operator sends with `choco task send` is appended, after the
rendered prompt, to every agent turn launched later, with a short statement
that it amends conflicting requirements
([standing operator context](cli.md#standing-operator-context)). It is literal
text: `{{ … }}` in a message is not rendered, and no template root reads the
list. This works in any workflow, but your prompts aren't rewritten. If one
says its own text or a `get_context` result is all there is, or that nothing
else is an instruction, change it so the two don't contradict each other.

## A human gate that watches for its answer

A `human_gate` normally waits for a reply through `choco task send`. It can
also watch for its answer somewhere else, and it can require that a reply
carries a verdict.

```yaml
awaiting_review:
  kind: human_gate
  capture: text
  watch:
    command: "gh api …"
    interval: 30s
    timeout: 24h
    outcomes:
      - match: "APPROVE"
        then: approved
  markers:
    - line: /request-changes
      then: changes_requested
    - line: /approve
      then: approved
  on: { approved: done, changes_requested: coding, timeout: stalled }
```

- `watch:` takes the same fields as a `poll` stage (`command` or
  `script_file`, `env`, `interval`, `backoff`, `timeout`, `outcomes`), and
  `interval` is required. When an outcome matches, the gate advances on it, keeping the
  command's output if the gate says `capture: text`. When `timeout` runs out
  the watcher takes one last look before giving up: it runs the command once
  more, capped at the `interval` or 60 seconds, whichever is shorter, and an
  outcome that matches then is taken as usual. Only if that does not match
  does it advance on the `timeout` edge, which `on:` must have. If the stage
  could not watch when the deadline passed (the machine slept, or the daemon
  stalled: this run had already made an attempt, and the stage could not
  watch for more than one `interval`, counted from the deadline or from the
  end of an attempt that ran past it), it first watches a catch-up of `timeout` or
  30 minutes, whichever is shorter, at the normal `interval`, and takes the
  last look at its end. There is at most one catch-up per run, and it is kept
  in memory only: a daemon restart or a pause and resume during it falls back
  to one last look. An attempt that is killed because the budget ran out was
  already the last look and ends in `timeout` at once. All of this applies to
  `poll` stages too. The watcher is the same loop a `poll` runs: it survives a
  daemon restart with its stored deadline.
- `backoff:` (optional, on a `poll` stage and on `watch:`) slows the polling
  down the longer the stage waits. Each step is `{ after: 6h, interval: 5m }`:
  from `after` on, the step's `interval` replaces the base one. `after` is
  measured from when the stage was entered, so it survives a daemon restart.
  Durations are `s`, `m` or `h` only (write `72h`, not `3d`). Steps must have
  strictly increasing `after` values, each before `timeout` when there is one,
  and the list can't be empty. `backoff` never moves the deadline: `timeout`
  stays one budget counted from stage entry.
- `markers:` makes a reply through choco carry a verdict. Each entry is a
  `line` and the outcome (`then`) it chooses. A reply counts a line as a marker
  when the whole line equals it: case-sensitive, trailing spaces, tabs and
  carriage returns ignored, leading whitespace not. So `> /approve`,
  `use /approve here` and `  /approve` are not markers.
- A reply is refused, with nothing recorded and the watcher still running, when
  it has no marker line, or when its markers choose different outcomes. The
  same marker twice is fine.
- On an accepted reply the gate advances on the marker's outcome. The captured
  text is the reply without its marker lines. The timeline's `human_message`
  event keeps the reply as typed, and names the outcome.
- A gate without `markers:` takes any reply and resumes on `resumed`, except
  a reply made up only of another gate's marker lines (say `/approve` alone):
  that is refused, with nothing recorded, because it would be taken as a note
  rather than a verdict.
- An accepted reply stops the watcher.
- `GET /tasks/<id>` reports the current gate's marker lines as
  [`gate_markers`](cli.md#a-full-walkthrough), and `choco dashboard` shows them
  in the [`Waiting for` row](cli.md#the-dashboard). Showing them doesn't check
  a reply; the rules above do, when it is sent. Neither says that the gate has
  a `watch:`, or what it watches.

## Publishing a review: `open_review`

A task's review (a pull request, a merge request) is whatever an
`open_review` stage published. The built-in coding workflows publish with one
named `open_pr`; nothing looks for that name. The stage runs a command like a `shell` stage
does, and its output tells choco which review the task has. choco learns no
forge: it never reads the shape of the URL and knows no GitHub or GitLab. A
workflow that doesn't publish a review shows none.

```yaml
publish:
  kind: open_review
  script_file: publish.sh
  timeout: 10m
  on: { done: watch_review, error: gate }
```

- Keys: `command` or `script_file` (exactly one), `timeout` and `env`, besides
  `on` and `loop_guard`. They work as they do for a `shell` stage, including
  templates in an inline `command:` and in `env:` values (a `script_file`'s
  contents are not templated).
- `on:` needs `done`; `error` is optional. A workflow has at most one
  `open_review` stage, and it is never a branch of a `parallel` stage.
- There is no `capture:`. The capture is always JSON, and an explicit
  `capture:` (even `capture: null`) is rejected when the workflow loads.

### What the command prints

When the command exits `0`, its whole standard output must be one JSON object:

```json
{"number": 7, "url": "https://github.com/acme/app/pull/7"}
```

```json
{"number": 42, "url": "https://git.example.internal/group/proj/-/merge_requests/42", "label": "!42"}
```

- `number` is a positive integer that fits an unsigned 64-bit number.
- `url` is a string starting with `http://` or `https://` (in any letter
  case), with something after it and no whitespace anywhere in it. That is
  all choco checks: it does not look at the host or the path, and it does not
  fetch the URL.
- `label` is optional: a nonempty string on a single line. Without one, choco
  records `#<number>`, so after a successful publication `label` is always
  there. A label you give is kept exactly as printed.
- Every other field is kept as printed, and objects stay objects, whatever
  their keys. Extra fields are stored as JSON values the way choco parses them,
  so very large or very precise numbers may be rounded; a script that needs
  exact digits prints them as a string.
- The output, trimmed, may be at most 1 MiB, and nothing may come before or
  after the object (no prose, no code fence, no second object).

Output that breaks a rule is a failure of the stage with the reason on the
timeline (`open_review output rejected: …`). The stage takes its `error` edge,
or, without one, the task parks as stuck at the stage. A command that exits
non-zero, is killed, times out or can't be started fails as a `shell` stage
does: its output is not recorded as a new capture (the timeline still keeps
the tail of what it printed), so the previous publication stays.

### What choco records

A valid object is the stage's capture, so later stages can use
`{{ stages.publish.number }}`, `{{ stages.publish.url }}` and
`{{ stages.publish.label }}` (pass them to a command through `env:`), and the
task's `review_stage` points at the stage. The task list and `GET /tasks/<id>`
report that capture as the task's one review. The pointer and the capture are
written in the same transaction as the stage's departure.

The review is the last *successful* publication. Entering the stage again,
or a later attempt that fails, times out or is cancelled, leaves the previous
one in place. Pruned timeline events don't remove it.

### Restarts and retries

An interrupted `open_review` stage parks like a `shell` stage when the daemon
restarts, and `choco task retry` runs the command again from the start. The
remote write may have succeeded before choco recorded it (or before the command
timed out, was cancelled, or its output was rejected), and choco gives no
exactly-once guarantee. A publishing script must therefore find and update the
review it already opened, rather than open a second one, whenever it runs
again.

### Upgrading

On upgrade, a task keeps one link it already had, as its review. choco takes
the first stage, in the order the payload stores them, whose capture is an
object with a `url` containing `/pull/`. That stage becomes the pointed stage
and gets `number` and `label` from the URL, if the URL ends in
`/pull/<number>`, with a lowercase `pull`, 1 to 18 digits, a number above zero
and at most one trailing `/`. A task whose first such stage fails that test
(for example `/pull/0`, a number of 19 or more digits, or a stage name that
contains a `"`) gets no pointed review: choco doesn't look further down the
list, and doesn't change that task's payload. A custom workflow that publishes from a
`kind: shell` stage must change that stage to `kind: open_review`, and have the
script print the object above, to keep showing a link for new tasks. choco does
not bundle a GitLab command.

### Using your own forge

The built-in coding workflows' scripts talk to GitHub through `gh`. choco has
no forge setting and bundles scripts for no other forge. To use your own, write
a workflow YAML that names your own scripts and prompts, as
[a file of your own or a project workflow](#customising-workflows). You then own:

- the **publisher**: an `open_review` stage that follows the rules above. As
  under [Restarts and retries](#restarts-and-retries), it can run again after
  it has already written to the forge, so it must find and update the review it
  opened. Keeping what people edited in the review's description is its job
  too;
- every **observer**: the CI poll, the review watcher that turns comments or
  approvals into outcomes, and the merge-only watchers of parked gates;
- **authentication, host and policy** in those scripts (whose votes count, what
  counts as green);
- your **copies**: files you copied from the built-ins don't follow choco
  updates.

Pass agent-written text to a publisher through the stage's `env:`. The built-in
publishers get the latest writer summary (`{{ stages.describe_pr.summary }}`)
and the internal review's verdict and report this way. Each rendered `env:`
value is capped at 64 KiB; a longer one is cut, ends with a line saying so, and
is noted on the timeline.

A `poll` or `watch:` matches its `outcomes` against the command's standard
output even when the command exits non-zero. So print a line that decides an
outcome only after every read it depends on has succeeded.

## Parallel stages

A `kind: parallel` stage starts several agent turns (its *branches*) at the
same time, waits for all of them, and then moves on. Use it when independent
reviewers can read the same commit side by side. This example is
self-contained; its prompt files live next to the YAML, under `prompts/`:

```yaml
name: panel-example
worktree: true
roles:
  coder:
    cli: claude
    model: claude-sonnet-5-6
  security:
    cli: claude
    model: claude-sonnet-5-6
    read_only: true
    disallowed_tools: [edit, write, notebook_edit]
  architect:
    cli: claude
    model: claude-sonnet-5-6
    read_only: true
    disallowed_tools: [edit, write, notebook_edit]
  lead:
    cli: claude
    model: claude-opus-5-6
    read_only: true
    disallowed_tools: [edit, write, notebook_edit]

stages:
  coding:
    kind: agent_turn
    role: coder
    prompt_file: prompts/coder.md
    on: { done: review_panel }

  review_panel:
    kind: parallel
    branches:
      security_review:
        kind: agent_turn
        role: security
        prompt_file: prompts/security.md
        capture: json
        results: [clean, blocking]
      architecture_review:
        kind: agent_turn
        role: architect
        prompt_file: prompts/architecture.md
        capture: json
        results: [clean, blocking]
    on: { done: lead_review }

  lead_review:
    kind: agent_turn
    role: lead
    prompt_file: prompts/lead.md
    capture: json
    on: { approved: done, changes_requested: coding }
    loop_guard: { on: changes_requested, max: 3, then: done }

  done:
    kind: terminal
```

`prompts/lead.md` would contain `{{ stages.security_review.summary }}` and
`{{ stages.architecture_review.summary }}` (and the `.outcome` of each) so
the lead sees both reports.

The loader enforces these rules, and each failure names the stage:

- `branches:` is a map of at least two: `parallel stage '{stage}' has {count}
  branch(es), but a group needs at least two`.
- The group has exactly `on: { done: <stage> }`: `parallel stage '{stage}'
  must have exactly one 'on:' key, 'done'`. It has no `loop_guard`: `…has a
  'loop_guard', which a group does not support`.
- A branch is an `agent_turn`. Shell and poll branches are not supported yet:
  `branch '{branch}' of parallel stage '{group}' is a {kind} stage; {kind}
  branches are supported in a later version, only agent_turn branches are for
  now`. A `parallel`, `human_gate`, `open_review` or `terminal` branch is never allowed:
  `…is a {kind} stage; a branch must be an agent_turn`. So groups don't nest.
- A branch has no `on:` and no `loop_guard`. A group's own `done` edge is the
  only way out.
- Stage and branch names are unique across the whole workflow.
- No `on:` target and no `loop_guard.then` may name a branch: `…routes to
  '{target}', which is a branch of parallel stage '{group}'; route to the
  group instead`.
- Every branch role is `read_only` (see below).
- `prompt_file`, `capture` and `report_sections` work on a branch as they do
  on a stage.

### `results:`

`results:` lists the outcomes a branch may report. None of them route. The
default is `[done]`. Anything other than `[done]` needs `capture: json`, the
list can't be empty and can't repeat a value. The `report_outcome` tool's
allowed values come from it, as they come from `on:` on a stage; a branch
without `capture: json` may only report `done`.

### The join

Every branch starts at once when a slot is free for it; with an agent cap (see
[the README](../README.md#limiting-how-many-agents-run-at-once)) the first
branches in declaration order start and the rest wait in the queue, possibly
between other tasks' turns, and the group's time in stage includes that wait. A
running branch never waits on a queued one. The group waits for every branch, then always
leaves through `done`, whatever results the branches reported. Any decision
belongs to a later stage that reads the branches' captures, and that stage
owns the review loop's `loop_guard` too (a group can't have one). `choco task
send` to a task sitting at a group is only
[recorded](cli.md#standing-operator-context): a running branch doesn't see it,
and a branch launched later, by a retry for instance, gets it. Entering the group
again (after a revise lap, say) runs every branch again.

### When a branch fails

A branch fails when its turn can't complete: it ends without reporting (reason
such as `stage 'security_review': the agent's turn ended without calling
report_outcome`), crashes, is killed after the grace period with a process still
running, changes the worktree, or hits a usage limit. (Only a branch whose
process outlived the grace period and had to be killed is judged by its
cleanup: after an accepted report and a clean end of the branch's main turn,
verified cleanup does not fail the branch, while without that clean end, or
with an unverified cleanup, it does. A branch whose process exited on its own
before the grace period keeps its ordinary outcome, whatever its end-of-turn
cleanup found.) It also fails if it reports a result outside its
`results:`, and its capture is then dropped (the tool normally refuses such a
value, so this is a guard). The other branches keep running. When none is left
running, the task is marked `stuck` with a reason naming each failed branch,
joined with `; `:

```
parallel stage 'review_panel': 1 of 3 branch(es) failed: 'security_review': stage 'security_review': result 'maybe' is not one of its results [clean, blocking]
```

`choco task cancel` kills every branch's session.

### Retrying a group

`choco task retry <id>` re-runs only the failed branches. Done branches keep
their results and captures and are not paid for again. Each failed branch
resumes its interrupted session or starts fresh, by the same rules as a stage;
a branch whose last session belongs to an earlier entry of the group starts
fresh.

- `--resume` is refused, changing nothing, if any failed branch can't resume:
  `this stage's last session cannot be resumed: branch '<b>' of parallel
  stage '<g>': <why>`.
- `--fresh` starts every failed branch fresh.
- A retry is refused while any branch's session is still live: `branch '<b>'
  of parallel stage '<g>' still has a live session; wait for it to end, then
  retry (or cancel the task)`.
- If no branch failed it is refused: `every branch of parallel stage '<g>' is
  done; there is no failed branch to retry`.

```
Retrying parallel stage 'review_panel': re-running 2 failed branch(es); finished branches are kept.
  security_review: resuming its interrupted session (sess-1).
  architecture_review: from scratch, in a fresh session: <why>.
See `choco task status <id>`.
```

A branch line may also end `resuming its interrupted session.` or `from
scratch, in a fresh session.`, without the parenthesis or the reason.

### Watching a group

`choco task status` shows a `Branches` table while the task is in the group;
see the **Parallel groups** paragraph in
[cli.md](cli.md#a-full-walkthrough) for its columns. The dashboard's stage
cell reads `<group> settled/total`. `choco task events` has one line per
branch start and finish:

```
review_panel › security_review  started (agent_turn, entry 1)
review_panel › security_review  done: clean (entry 1)
review_panel › architecture_review  failed: <reason> (entry 1)
```

A start after a retry ends `, via retry` or `, via retry_resume`.

### When the daemon restarts

When the daemon restarts while a group runs, the startup sweep looks at each
branch that was running:

- A branch whose session is idle with no end reason (its turn was cut off) has
  that session marked `daemon_stopped`, and the branch becomes `failed`.
- The branch is resumable only if `choco task retry`'s normal resume check
  allows it. A branch with no session for the group's current entry, a session
  with no adapter id, or a turn that ended through the agent's own failure is
  not resumable; retry starts it fresh.
- A branch whose session is still active is left running. The task parks
  `stuck` only when no branch is left running.
- `choco task retry` then re-runs every failed branch, resuming it where it
  can and starting it fresh otherwise.
- While any branch runs, `choco server status` lists the task as in flight:
  its stage is the group and its kind is the running branches' kinds. A branch
  that is only waiting for an agent slot is not running and not in flight (it
  shows as `queued` in `choco task status`, and keeps its place across a
  restart).
  `choco update`, `choco server stop` and `choco server restart` warn or
  refuse as they do for a single running stage, and `--force` goes ahead.

### Branches must be read-only

Branches share one worktree and run concurrently, so each branch's role must
be `read_only: true`, or loading fails: `branch '{branch}' of parallel stage
'{group}' uses role '{role}', which is not 'read_only: true'; branches run
side by side so they must not edit the worktree`. Each branch's turn is
checked against its own baseline, as any [read-only](#read-only-roles) turn
is. A violation fails that branch rather than parking the task at once; its
reason is the usual `read-only role '…' changed the worktree in stage
'<branch>': …` and ends `; ran beside: <other branches>`. Build output in
ignored folders, and anything inside `.git`, is outside the check.

### Templates

A later stage reads a branch with `{{ stages.<branch>.<field> }}`. A branch
may read its own previous capture (as a re-reviewer in a custom workflow can) and anything
captured before the group was entered. It may not reference a sibling:
`branch '{branch}' of parallel stage '{group}' has {placeholder} in its
{field}, but '{sibling}' is a sibling branch that runs at the same time, so
its result does not exist yet` (the only value it could see would be last
lap's). `{{ stages.<group>… }}` is an error because a group captures nothing:
`stage '{stage}' has {placeholder} in its {field}, but stage '{referenced}'
declares no 'capture:' so it stores nothing to reference`. `{{
left_at.<branch> }}` is not supported (`…but '{referenced}' is not a stage in
this workflow`); `left_at.<group>` works. A later stage can read a branch
only if the branch has `capture:`.

A branch's previous capture is removed from the task's live state when its
attempt launches, after the prompt has been rendered, so it is never shown as
the new attempt's result. A stage entry's first rendered-and-delivered prompt
can include its own earlier summary, but after the capture is cleared, a later
fresh re-render (`choco task retry --fresh`, or recovery after a crash before
the prompt was delivered) may lack that text; a supported resume keeps the
session's existing transcript.

### What it costs

There is no cap on the number of branches. Unless an agent cap is set (see
[the README](../README.md#limiting-how-many-agents-run-at-once)), N branches
are N agent processes at once on one vendor account, so its rate limit is
reached N times as fast (a usage-limit cut-off parks the branch as resumable).
With a cap, the branches that don't fit wait in the queue and start as turns
end. Whatever a branch's prompt does
happens N times concurrently: if the prompts build the project, that is N
builds. Bound how many branches build; the example below lets exactly one.
Concurrent branches can't share one scratch build directory, because they
would race to create it. Re-entering the group re-runs every branch, so each
lap of a review loop costs every branch again.

### An example

`workflows/experimental/review-panel.yaml` is a full coding workflow with a
three-branch review panel and a lead who decides. It is experimental and not
built in. Run it with `choco task create --workflow
<checkout>/workflows/experimental/review-panel.yaml …`. Where it doesn't
change a shipped prompt or script, it links to the shipped file (relative
symlinks); to use the workflow elsewhere, copy it with the links dereferenced
(`cp -RL`).
