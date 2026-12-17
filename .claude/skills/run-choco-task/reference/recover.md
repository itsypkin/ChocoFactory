# Recover a choco task

## Contents
- Queued is not stuck
- `stuck`: retry
- `escalate_to_human`: watch again or send a note
- `blocker`: answer or cancel
- Getting your review items done when the coder ignores them
- Correcting a wrong instruction
- Pausing a task
- Cancelling a task
- The daemon won't launch because of config.yaml
- Stray processes

## Queued is not stuck

A task whose `choco task status` shows a `Queued` line (or `· queued N` in
`choco task list`) is waiting for an agent slot because the cap is reached.
It is `open`. Don't `retry` it (refused: the task is not stuck) and don't
`cancel` it unless you want to drop it (a `send` is accepted but only recorded;
the turn gets it when it starts): cancelling removes its place in line. It starts when a turn
ends. Read `choco server status` for the pool's running and queued counts; to
let it start sooner, raise `max_agents` in `config.yaml` or the project's
`--max-agents` (it applies within seconds, without a restart).

**A malformed `max_agents`** (for example `max_agents: two`) shows up as:

- a task whose turn was due to start parks `stuck`, with a reason that names
  the `config.yaml` path;
- `choco server status` prints `warning: queued turns cannot start: …` naming
  the same file;
- queued turns keep waiting; none is failed.

Fix the file (`max_agents: 2`, or delete the line). The queue drains within
seconds; then `choco task retry <id>` each task that parked `stuck`.

## `stuck`: retry

`stuck` means the engine gave up. `choco task status <id>` shows the reason,
and `choco task list --status stuck` finds every stuck task.

- `choco task retry <id>` re-enters the current stage. A turn that was cut
  off from outside (a usage limit, a daemon stop, the daemon closing an idle
  session) **resumes its session**, with the work already in the worktree. A
  turn that failed on its own (`no_report`, a crash) starts fresh, and
  can't be resumed; neither can a turn choco stopped because its
  `claude_settings` were not applied. `--fresh` forces a fresh start; `--resume` refuses,
  changing nothing, rather than start fresh when the turn can't resume.
- On a task stuck in a parallel group, `choco task retry <id>` re-runs only
  the failed branches. Each one resumes or starts fresh by the same rules as
  a stage, and finished branches are kept with their results. Retry is
  refused while any branch session is still live: wait for it to end, then
  retry, or cancel the task. `--resume` is refused, changing nothing, if any
  failed branch can't resume, and `--fresh` starts every failed branch
  fresh. The output lists each re-run branch and whether it resumed.
  A restart while branches run parks the task with those branches failed;
  retry resumes them where it can and starts the rest fresh.
- After a usage limit, wait for the reset time shown in the error event, then
  retry. omp's limit message gives no reset time, and on a free tier the limit
  covers every model on the account. To finish on another CLI instead, run
  `choco task reconfigure <id> --role-cli <role>=claude` (and `--role-model`),
  then `choco task retry <id> --fresh`, since a session can't resume on a
  different CLI.
- `no_report`: the turn did not produce an accepted `report_outcome` call
  followed by a later clean end of the agent's run. Usually it never called
  `report_outcome` and was nudged, or waited on pending background work for
  60 minutes in total across all its waits, was sent a final message to stop
  and report (a `job_wait_final` `session_note`: `choco task events` shows it
  and `choco task status` does not; it says what the turn waited on, and omp
  names no jobs, so for omp it says "pending background work; job list
  unavailable"), and ended again without an accepted report while choco was
  still handling the live turn. A final message that could not be handed over
  (the agent's input channel was closed) also ends `no_report`, with a note
  and no `job_wait_final`. A close already under way, such as the idle
  reaper's, keeps its own reason. A process that stays alive but has produced
  no output of any kind for the idle timeout is not `no_report`: the idle
  timeout reaps it as silent (output, answering or not, keeps that clock
  fresh). A process that exits on its own before answering, with no close
  under way, ends `no_report` (clean exit, no second note) or as an ordinary
  exit (crash). It can also be a report that was accepted while the
  process then ended cleanly with no later clean end: an accepted report in
  the history alone is not an applicable outcome, so read the last events
  before retrying. (A later run that errored or was aborted is not
  `no_report`: it ends the session as `exited`, or as an interruption after a
  usage limit.) A note is only
  present if its own write succeeded. The turn was closed. choco then tried
  to clean up after it: it signals the agent's process group and, by pid, the
  processes it can show the turn started outside that group, such as that job,
  and it reads the process table again. If the table cannot be read, or a
  signal is refused, it cannot select or signal them, and the notes say so.
  The `leftovers_killed` `session_note` lists by pid the processes it signalled
  that the last check no longer saw ("killed") and, separately, the ones it
  still saw ("still running at the last check"). A `leftovers_unchecked` note
  means the process table could not be read at least once, so nothing confirms
  they are gone: look for strays yourself. There is no outcome to route on, so
  read its last events before retrying. Blind spots, where a stray can survive:
  on macOS, a process the OS
  hides the environment of (`/bin/sleep`, `/bin/zsh`) that left the agent's
  tree early and shares no session with anything else of the turn's; on any
  OS, a process that dropped its environment (`env -i`) and left both the
  tree and its session before choco saw it; on Linux, a process whose
  environment is unreadable (setuid, or non-dumpable). `docs/workflows.md`
  has the details.
- A turn that reported, ended cleanly and left a process running past the
  grace period no longer parks when choco's cleanup is verified (the group
  and what it can prove the turn started were signalled, the last check saw
  nothing alive with no failed read of the process table, and the process was
  reaped): the session ends `idle` and the `lingered` and `leftovers_killed`
  notes are only a record of the kill. The task then goes through the checks
  any completed turn does (a read-only role's worktree check, the capture, the
  stage's routing), and if they pass the report is applied once; do not retry
  a task that advanced to apply the verdict again. If one of those checks
  parked it instead, the stuck reason says which, and a retry re-runs the
  stage; it does not replay the report. A task cancelled while the turn
  waited out the grace period is `cancelled`: it is terminal, has no stuck
  reason, cannot be retried, and its report is not applied. A usage-limit
  cutoff with verified cleanup ends `interrupted`, not `lingered`: it parks
  with "interrupted by a usage limit before completing" even if a report had
  been accepted, and `choco task retry <id>` attempts to resume the same
  conversation when the usual rules allow it (same CLI, a known adapter
  session, and not too many resumes in a row); otherwise `--resume` is refused
  and the default retry starts fresh. Verified only covers what choco can
  see. Cleaning up by hand later does not certify a row that was not
  verified, and does not replay its report.
- `lingered`: once the grace period after the turn ended (it reported,
  errored, was closed for never reporting, or was closed by the idle reaper)
  ran out, choco found cause to clean up what the turn may have left behind,
  and tried to SIGKILL it, and the run was neither a verified-clean completed
  turn nor a verified usage-limit cutoff (see above). The cause is the agent's
  process group seen alive, a process outside it that choco signalled, or a process table that could not
  be read, so a `lingered` run does not prove anything was running. The
  `lingered` note says which: what the check before the kill saw, or that it
  could not check, and whether the group signal was sent or refused. It does
  not say anything died, and it records the grace-period kill whatever the
  run's final reason turned out to be: it can sit on an `idle` or `interrupted`
  run whose cleanup was verified. The `leftovers_killed`
  `session_note`, when there is one, names what choco signalled outside the
  agent's own process group and what the last check still saw running. A
  `lingered` run with a successful last check and no `leftovers_*` note means
  that check found nothing left, which is the normal case of only the agent's
  group being alive. The "still running" clause of the note reports the
  final observation of a cleanup site's last check (a leader plus a process
  choco had signalled that dropped its marker is "2 still running": two
  processes seen, not two deaths), and a later cleanup site's check replaces
  an earlier one's. The daemon log's last-check warning reports the same
  observation, but only when the sweep used all its rounds; a sweep that ends
  sooner logs no such warning, and the note is the record. An extra check
  that finds a leftover after the first rounds does not by itself change
  whether the run is `lingered`, with one exception (one that makes the run
  lingering, not one that makes it verified): a process an earlier
  cleanup signalled in such a check still counts as left running at the grace
  check, even if it has exited by then (it may have exited on its own), and
  the `lingered` note then says an earlier cleanup of the turn sent SIGKILL
  to a process, not that it died. A failed read supplies no such check:
  `leftovers_unchecked` means nothing confirms the processes are gone,
  whatever else is said, and with every read
  failing it is the only `leftovers_*` note (the `lingered` note is written
  too). The turn may have been writing to the worktree until then, so
  check `git status` there before retrying.
- `claude_settings_rejected`: the reason says Claude Code did not apply role
  `<role>`'s `claude_settings` (it ignores the whole settings when one value is
  invalid). Choco normally sees this before the agent gets its prompt, so
  nothing ran. Fix the value in
  `~/.config/chocofactory/config.yaml` or the workflow file, then
  `choco task retry <id>`; it starts a fresh session.
- `claude_settings_unconfirmed`: choco could not confirm Claude Code applied the
  role's `claude_settings` (its tool server failed, or the CLI refused the status
  request). Read the session's
  `error` event for the status it saw, then `choco task retry <id>`; it starts
  fresh.
  A CLI that never answers the status request is not this: the turn waits
  until the idle reaper closes it (`reaped`).
- A stuck reason naming a role's `claude_settings` key (`sets claude_settings
  'hooks' in the global config, which only a workflow file may set`) or its
  `env` (`'env' must be a mapping`) or `cli omp` (`can't take`): config.yaml
  holds a value the role can't use. Nothing was spawned. Edit
  `~/.config/chocofactory/config.yaml` (move a workflow-only key into the
  workflow file), then `choco task retry <id>`.
- A read-only role changed its worktree (the reason starts `read-only role
  '...' changed the worktree`): the change is still there, nothing was
  reverted. Inspect it, reset or clean it yourself, then retry. A retry that
  resumes the interrupted session keeps its original baseline, but any
  other retry (a fresh session) baselines whatever is in the worktree at
  that point, so reset it first. The check also runs when a read-only turn
  crashes or ends without reporting; the stuck reason then carries both.
- An `error` event on the session whose message starts `malformed CLI output:`
  names native output choco did not count. Three cases: a whole line with a
  bad `parent_tool_use_id` (nothing from that line counted; if it was a
  `result` line, an error `turn_completed` with unknown usage is meant to
  follow, which fails an unfinished main turn because the end's scope can't
  be known, but that row is absent if its own write failed); one block of a
  line (a tool call or result with a bad id, name or `is_error`), after which
  a report that therefore never registered is the usual cause of the stuck
  state; or a `result` line whose own `is_error` was not `true`/`false`,
  which makes that line's scope end in an error rather than a clean end: for
  a main-agent line an unfinished turn ends as an error, and the
  `turn_completed` event with `is_error` true follows the diagnostic if its
  write succeeded, while a turn that had already completed is not reopened
  or reclassified by it (the late end is marked `after_completion`, and the
  run's final status still follows the usual cleanup rules, for example
  `lingered` if the process outlives the grace period and the cleanup is not
  verified); for a sub-agent line
  (the events carry a `parent_tool_use_id`) only that helper's end is an
  error and the main turn can still finish cleanly. Read it together with
  the turn's last events before retrying. It is not a reason to restart the
  daemon.

## `escalate_to_human`: watch again or send a note

`/approve` does nothing here; a reply that is only `/approve` or
`/request-changes` is refused. After a review or CI timeout,
`choco task retry <id>` watches the unmerged PR again from the start and costs
no lap. After a review timeout, comments and reviews posted before the timeout
no longer count, so post them again. `choco task send <id> --text "<note>"`
moves the task on, into `revising`.

- If the PR is already good, merge it and leave the task alone: while it waits
  here it reads the PR's state (every minute for 6 hours after arriving, then
  every 5 minutes, then every 30 minutes after 30 hours) and moves to `done`
  and `closed` when it sees `MERGED`. Don't cancel it, send a note or `retry`:
  a note starts a coder and reviewer lap and the next `open_pr` would open a
  fresh PR, and cancelling records merged work as cancelled. A PR that is open
  or closed without merging leaves the task waiting, and so does a failed read
  of GitHub (the task's events show the failure); it reads again at the next
  interval, and no time is promised while GitHub or `gh` is failing or the
  machine sleeps. Nothing is read while the task is paused, so after merging a
  paused task's PR run `choco task resume <id>`. A cancelled task stays
  cancelled.
- After 4 red CI results in a row, name the failing check and what it says
  in the note, or fix CI by hand first.
- After a CI timeout, or a cancelled, startup-failure or action-required
  check, fix or re-run CI on GitHub. A CI timeout can also be a bad
  `CI_RERUN_FAILED` value in the workflow file (not slow CI): look in
  `choco task events <id> --json` for a `stderr_tail` saying
  `CI_RERUN_FAILED is '...'`, fix the value in the workflow file (the task
  reloads it), then retry. Re-running CI on GitHub does not help there. Once it is green, after a CI timeout run
  `choco task retry <id>`: it polls CI again and costs no lap. After a
  cancelled, startup-failure or action-required check, either merge the PR
  and let the task notice (it moves to `done` by itself), or send a note
  saying CI is green and no code change is needed. The note costs a coder
  lap and a review lap, because resuming always goes through `revising`.
- The coder and the reviewer read the note with `get_context`, as the result
  that left `escalate_to_human`; it is not pasted into their prompts. It
  governs the branch through later internal review rounds until another human
  instruction replaces what it changes. Make it
  self-contained: list every item in full. List them under MUST DO and
  ACCEPTED COSTS, and ask the coder to copy the accepted costs into its work
  report, the text the PR description is written from.
- On every lap where the branch has an open PR, `open_pr` force-pushes with
  a lease on the commit the task itself last pushed (recorded in the
  worktree's git dir), so a rebase goes through. If the PR's head is not
  that commit, someone else pushed: `open_pr` then pushes without force,
  which succeeds only if the task's branch already contains their commits
  and otherwise fails with "someone else pushed" and removes nothing. Look
  at the branch on GitHub, merge their commits into the task's branch
  (`git fetch`, then merge in the worktree), then `choco task send` the
  note; the next push goes through. A plain non-fast-forward rejection
  means the branch on GitHub has commits the task's branch lacks: inspect
  it the same way. Read the message from `stderr_tail` in
  `choco --json task events <id>`; the one-line `choco task events` view
  cuts it off.

## `blocker`: answer or cancel

The coder reported `blocked`: the spec's rules left it no way forward, and it
stopped instead of breaking one. If its PR gets merged anyway, the task moves
to `done` by itself on the same schedule and merge-only check as
`escalate_to_human` (a task with no PR yet has nothing to read); don't cancel
it. Read the report:

```bash
choco --json task status <id> | jq -r '.workflow_state.payload.stages | (.revising // .coding).summary'
```

Then either answer with `choco task send <id> --text "<answer>"`, or run
`choco task cancel <id>` (`--keep` keeps the work for you to take over). An
answer can relax the rule, give a new way forward, or say the cause is fixed
outside the task (the registry is back, the version is published). A reply that
is only `/approve` is refused. The answer goes to `revising`, and the internal
reviewer is shown it too and treats it as your decision, so where it conflicts
with the spec the answer wins.

- The coder and the reviewer read the answer with `get_context`, as the result
  that left `blocker`, by following the links from where their turn started;
  each answer is its own recorded result (subject to event retention). Like
  every message, it is also appended as sent to the prompt of each later agent
  turn. Make it self-contained: say what to do and what to leave alone.
- If the answer doesn't settle it, the coder reports `blocked` again and the
  task waits here again. No loop count is used up by a block or an answer.

## A failed or parked `describe_pr`

The writer turn is read-only and already running, so a `choco task send` there
is only recorded: that turn doesn't see it, and a later one does. If it ended without a report or failed, the task is `stuck` at
`describe_pr` and nothing was published: `choco task retry <id>` runs it again.
If choco detected that the writer changed the worktree, the task is `stuck`
with a reason naming the change, and choco did not undo it. Before retrying,
inspect the worktree (`git -C <worktree> status`, `git -C <worktree> diff`,
`git -C <worktree> log`) and reset every change the writer made, even one you
would like to keep: it was never reviewed. What a plain retry does depends on
whether the turn can resume. A turn cut off from outside (a usage limit, a
daemon stop) resumes its session against its original baseline, and the change
is checked again, only when it is eligible: it has a recorded session ID, the
same CLI is still available, and it has not already been resumed three times
in a row. Otherwise a plain retry starts a fresh session. A turn that failed on
its own, or `--fresh`, also starts a fresh session. A fresh session takes
whatever is in the worktree as its starting point, so a retained change is
accepted and published without implementation review. A write to an ignored
path, to `.git`, or outside the worktree is not detected.

Wrong or incomplete description prose is corrected by hand on the PR, not with
`/request-changes`, which costs a coder lap and a review lap.

## Getting your review items done when the coder ignores them

After `/request-changes`, the coder and the internal reviewer both read your
request themselves, but items can still be dropped or answered wrongly. Work
in this order:

1. **Let the next `internal_review` run.** It treats your request as the bound
   of the round, and checks the coder's item-by-item answers (changed or not,
   why, commits) against git. It may block only on your items and defects the
   corrections introduced; other old defects it notices are reported as
   prominent non-blocking advisories. Its rejection reaches the coder through
   its recorded report. If it can't read the history it needs (a task from
   before results were recorded, or a pruned link) it refuses to approve and
   names what is unavailable: read that as missing context, not as a verdict
   on the code.
2. **If `internal_review` keeps rejecting and the task escalates**, paste every item in full into
   the note: `choco task send <id> --text "..."`. A note that only points at
   the PR ("same issues", "read the PR") doesn't work: the coder may never
   open the PR, even when told to.
3. **If the task comes back to `awaiting_human_review` with items still
   undone**, post a second `/request-changes`, or run `choco task send <id>`
   with text that lists the items in full and ends with a `/request-changes`
   line. That is the default: one more
   lap, with the reviewer backing it up again. The internal reviewer has
   three rejections available after each of your votes; your own 4th vote
   since the last escalation escalates.

The other options cost more:

- Cancel and create a new task with your items in the spec. It redoes the
  work from scratch unless `--repo` points at a checkout of the old task's
  branch, and you close the old PR either way.
- Leave the PR without a verdict until the review window (about 4 days) parks it,
  then send the note. No command moves a task from `awaiting_human_review` to
  `escalate_to_human`, so this is the last resort.

## Correcting a wrong instruction

Use this when a task is working from an instruction you now know is wrong: a
line in the ready planner report, in your `--prompt` or in an earlier message.
None of them is edited. A message amends them for every agent turn launched
after it, so you don't cancel and recreate the task.

```bash
choco task pause <id> --now
choco task status <id> --until paused --timeout 5m
```

The wait ends with exit 0 once it is paused, 3, 4 or 6 if it ended stuck,
cancelled or closed, and 5 on the timeout; it doesn't wait forever. `--now`
stops the turn that is working from the wrong text, and `resume` continues its
session where the CLI can, with your correction after the resume prompt.
Without `--now` that turn finishes first, without the correction.

Then read the stage in `choco task status <id>`. At a human gate a `send` is
the gate's answer, with that gate's markers. Anywhere else it is only recorded:

```bash
choco task send <id> --text "The report says to use X. Use Y instead; the rest stands."
choco task resume <id>
```

Say what to replace and what stays. The agents are told that a later message
wins only where two conflict; that is their prompt's rule, which a model can
get wrong, so check the result. Nothing shows that a model read the message,
and a message adds no lap: if the workflow runs no further coding turn, none
happens. A `stuck` task needs no pause: send, then `choco task retry <id>`.
Every later turn carries all your messages, which costs tokens.

## Pausing a task

`choco task pause <id>` holds a running task without losing anything, to free
the machine for a while or to stop one task while another finishes. The task
has two statuses on the way:

- `pausing`: the pause was asked for and has not yet settled to `paused`. An
  agent turn or shell command the task had already started may still be
  finishing, or its result may still be applied. It shows a `Paused` line,
  `waiting for <stage>'s turn to finish`.
- `paused`: nothing of the task's is running and every finished turn's
  result is applied. The line reads
  `since HH:MM — choco task resume <id>`.

A graceful pause stops polls and watchers at once, lets a running turn or
command finish and apply its result, and enters the next stage without
starting it. `--now` also stops the running turn (it ends as `paused`;
`resume` continues the same session where the CLI can, otherwise starts
fresh) and kills a running shell command (`resume` runs it again). A paused
poll keeps the part of its timeout it had left.

`choco task resume <id>` starts what was held. Queued turns keep their place
and start ahead of later arrivals. A reply at a gate while pausing or paused is
recorded and moves the task: a next stage that isn't terminal waits for
`resume`, while a reply that leads to a terminal stage closes the task at once,
and `resume` is then refused. Any other `send` to a pausing or paused task is
only recorded; every turn launched after it gets it, a resumed one included.

Refused with a `409`, nothing started and the status unchanged: `pause` of a
task that is already paused, pausing (without `--now`), stuck, closed or
cancelled; `resume` of an open, stuck, closed or cancelled task; `retry` on a
pausing or paused task (it names `choco task resume`).
One `resume` refusal does change the status: at an agent or group stage with
nothing to start and nothing running or queued, it marks the task `stuck`
and the `409` reads `stage '<stage>' cannot resume: …; retry continues it
(the task is now stuck)`; then `choco task retry <id>` continues it. A
paused task at a human gate or a chat stage resumes to `open` with nothing
started. A daemon restart keeps a paused task paused, except one whose turn
had failed unapplied: that task is `stuck`.
A turn that fails while the task is `pausing` makes it `stuck`, and
`choco task cancel` works from either status.

In `choco dashboard` a `pausing` task stays under IN PROGRESS, with its time
in stage (and `· pausing` after the stage where the column fits); it moves to
PAUSED only once its status is `paused`. The PAUSED "paused for" time counts
from when the pause was asked for, so it includes the time the finishing turn
took.

To wait for a pause: `choco task status <id> --until paused`. Any other
`--until` target ends with exit 7 when the task pauses, and `--until attention`
returns with exit 0.

## Cancelling a task

`choco task cancel <id>` is final. It kills the task's agents, marks it
cancelled and removes its worktree and its local branch, pushed or not, so
uncommitted work there and unpushed commits are lost: check
`git -C <worktree> status` and the branch first. The branch tip is recorded
on the task's timeline before deletion. To keep the work, use
`choco task cancel <id> --keep`: it keeps both the worktree and the branch
for you (`choco task status <id>` shows where). A task that finishes
(`done`) deletes its local branch only if it was pushed or already merged;
the remote `task/<id>` branch stays unless the repo deletes merged head
branches.

## The daemon won't launch because of config.yaml

`choco server start`, `restart` and `update` read `config.yaml` before they
launch a daemon. An error naming that file after `cannot read`, `cannot parse`
or `invalid setting in` means they launched none. It names the field or the YAML
line, never a value; don't quote the file's values when you report it, since
they may be secrets.

When one of those errors follows `chocofactoryd did not restart:`, the old
daemon is already stopped, and an `update` that says `updated, but` has already
replaced the binaries. If the daemon and the file are yours, fix the file, run
`choco server start` (add `--port <n>` if you had started it on a port other
than 4141), check `choco server status`, and `choco task retry` any task the
stop marked `stuck`. If they aren't yours, or you don't know what the setting
should be, tell the owner and stop there. Don't
delete the setting to get past the error: it may be what keeps credentials away
from agents. The rules are in
[the daemon's environment](https://github.com/itsypkin/ChocoFactory/blob/main/docs/cli.md#the-daemons-environment).

## Stray processes

After anything unusual, look for strays: `pgrep -f "claude --print"`. Your
own headless sessions match too, so compare each match's working directory
with the task's worktree.
