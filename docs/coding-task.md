# The built-in coding workflows

ChocoFactory ships two coding workflows: `coding-task`, which takes a spec to a reviewed pull request, and `coding-task-planned`, which checks the spec first. This page describes their stages, how to give a verdict on a PR, and the limits that stop them looping. Back to the [README](../README.md).

## The stages of `coding-task`

| Stage | What happens |
|---|---|
| `coding` | The `coder` agent implements the spec in the task's own git worktree. If the spec's rules leave it no way forward (for example, a pinned dependency that doesn't build and a spec that forbids substituting another), it can instead stop at `blocker`. |
| `internal_review` | A separate, read-only `reviewer` agent reviews the work against the spec, and checks the coder's work report against the code. It approves (the task goes to `describe_pr`), or sends the task to `revising`. It reads the spec, its earlier report and your hand-offs through the context tool (see [docs/context.md](context.md)), and what may block depends on the round: see "What the internal reviewer may block on" below. |
| `revising` | The coder fixes what a review, CI or you asked for, then goes back to `internal_review`, or stops at `blocker`. |
| `describe_pr` | A separate, read-only `writer` agent writes the PR's description from the spec, the coder's work report, the internal reviewer's report and the branch's commits and diff, and reports it as its summary. Every approval goes through it, so the first open and every round after a `/request-changes`, red CI or a conflict get a freshly written description. Read-only means choco checks the worktree when the turn ends: a change it detects (files, git state or branch) parks the task as stuck, and choco does not undo the change. Inspect the worktree and reset any change before `choco task retry`; a plain retry can take the retained change as its new starting point. Ignored files, other git metadata and anything outside the worktree are not checked. |
| `open_pr` | A script pushes the branch `task/<id>` and opens the pull request, with the writer's description in the body. It is an [`open_review` stage](workflows.md#publishing-a-review-open_review), so the pull request is the task's [review link](cli.md#a-full-walkthrough): `choco task status` shows it as a `Review` row, `o` in the dashboard opens it, and `choco task list --search '#<n>'` finds tasks by its number. |
| `checks_polling` | Polls the PR's CI checks. Green goes on; red goes to `revising` as soon as a check has failed. Optionally (off by default) the failed GitHub Actions jobs are re-run once for the PR's current head first; see [CI re-run](#ci-re-run-of-failed-jobs-opt-in). |
| `awaiting_human_review` | Waits for your verdict on the PR (see below). |
| `base_conflict` | Reached when the PR stops merging cleanly into its base branch while it waits. It does nothing but count these rounds, then sends the task to `revising` to rebase. |
| `done` | The task is finished. |
| `escalate_to_human` | A parking stage: the task waits here for a human when a limit is hit (see [Escalation limits](#escalation-limits-and-ci-polling)). It has no time limit, and if the PR is merged while the task waits here, the task moves to `done` by itself (see [A PR merged while the task is parked](#a-pr-merged-while-the-task-is-parked)). |
| `blocker` | A parking stage: the coder reported a blocker it must not work around, from `coding` or `revising`. The task waits, with no time limit, for your answer (`choco task send <id> --text "..."`). The answer goes to `revising`, and the internal reviewer sees it too and treats it as your decision; like every message, it is also [standing operator context](cli.md#standing-operator-context) for each later agent turn. It resets no loop count. If the PR is merged while the task waits here, the task moves to `done` by itself, as at `escalate_to_human`. |

Every way back (a rejected internal review, red CI, a `/request-changes` from
you, a resumed escalation, an answered blocker, a PR that started conflicting with its base) goes through `revising`. The `coder` and the `writer` run on
`claude-sonnet-5-5` and the `reviewer` on `claude-opus-5-5` by default; see
[models.md](models.md) to change that.

## Checking the spec first: `coding-task-planned`

`coding-task-planned` is `coding-task` with a spec check in front. Its first
stage, `spec_check`, has a planning agent read your `--prompt` against the
code the task starts from. It makes the spec buildable (fixing stale
references, commands that don't work here, loose test requirements and tests a
wrong change could still pass) and decides the design choices your intent
implies, listing each with its reason.
It stops and asks you only when it would otherwise have to guess what you
want: the spec contradicts itself, the goal is missing or unclear, or every
way forward is irreversible, weakens security or costs far more than the
spec suggests.

From then on the coder, the internal reviewer and the writer work from the
planner's report, not from your `--prompt` (the coder and reviewer read it
through the context tool; the writer's prompt carries it). Read it once
`spec_check` has finished a lap; while a new lap of `spec_check` runs, this
text is empty, not the earlier lap's:

```
choco --json task status <id> | jq -r '.workflow_state.payload.stages.spec_check.summary'
```

Text whose exact wording matters goes in a fenced block, with the line "Carry
this block word for word into the Spec." above it. The planner copies a marked
block into its report unchanged; if it finds a fault inside one, it asks you
rather than fixing it.

A task waiting at `spec_questions` is answered with
`choco task send <id> --text "..."`. The answer goes back to the planner,
which folds it into the spec and checks again; you can tell it to decide a
question itself. Like every message, it also reaches each later agent turn as
sent ([standing operator context](cli.md#standing-operator-context)); to
correct a report the planner already filed, [add a
correction](cli.md#correcting-a-wrong-instruction). The stage has no time limit. The workflow is offered
alongside `coding-task` so the two can be compared.

## Reviewing a `coding-task` PR

When a `coding-task` reaches `awaiting_human_review` it has already pushed
a branch, opened a PR and waited for CI. What it wants from you is a
verdict — and it reads that from the PR's **comments** or from a GitHub
**review** (the green *Review changes* button).

That is deliberate rather than a shortcut. `open_pr` pushes under whatever
identity the daemon inherited, so on a solo repo the PR belongs to the same
account that would review it, and GitHub refuses a formal review from a
PR's own author:

```
failed to create review: GraphQL: Review Can not request changes on your
own pull request (addPullRequestReview)
```

Commenting on your own PR is allowed, so on your own PR the verdict lives in
a comment, or in the body of a *Comment* review. Leave an ordinary PR comment
or a *Comment* review containing one of these markers, **alone on its own
line**:

| Marker             | Effect                          |
| ------------------ | ------------------------------- |
| `/approve`         | the task moves to `done`, unless the PR has merge conflicts (see below) |
| `/request-changes` | the task goes back to `revising` |

Merging the PR counts as approval too: while the task waits here, a merged
PR moves it to `done` exactly as `/approve` would, even with no marker
comment, and even if a `/request-changes` comment is also there, since
there is nothing left to revise once the work has landed. A PR closed
without merging is not a verdict; the task keeps reading markers until its
timeout.

**A PR that conflicts.** If the open PR can no longer merge into its base
branch (GitHub reports `mergeable: CONFLICTING`), the task does not wait for
you: it goes to `base_conflict`, then `revising`, where the coder rebases the
branch; it then runs through `internal_review`, `describe_pr`, `open_pr` (which
pushes the rebased branch) and `checks_polling` and comes back here. The order of
findings is: merged, then `/request-changes` (that round's coder lap rebases
too), then a conflict, then `/approve`. Comments you posted since the last
hand-off, marker or not, travel with the conflict note, and the coder
addresses them in the same lap (an approval among them is optional to act on). **An `/approve` on a conflicting PR is
set aside**: the task does not finish, the watcher event says so, and you
approve again once the rebased PR is back. While GitHub still reports
`UNKNOWN` (it computes this lazily, for a poll or two after a push) an
approval is held until the next poll. Two exceptions: an approval read in the
few seconds after the base branch moved can still see a stale `MERGEABLE`,
and an approval sent with `choco task send <id> --text /approve` is not
checked for conflicts at all (run `gh pr view <n> --json mergeable` first).
Rewriting history also marks your earlier comments as outdated on GitHub.

The rest of the comment is yours to write however you like — put the marker
on the last line and your review above it. A comment that reads "Two
findings, one worth fixing before merge." followed by your prose, and then
a final line containing only `/request-changes`, sends the coder back round.
The workflow records every qualifying comment (see the points below), oldest
first, and after them every qualifying review (oldest first) with that review's
inline comments, as your hand-off. The coder and the internal reviewer read it
through the context tool; it is not in their prompts, and the coder doesn't
have to fetch it from GitHub. Anything posted after the poll read the PR isn't
in the hand-off, so the coder is told to check for it.

The coder makes only the changes you ask for, so repeat in your comment any
earlier review finding you want fixed.

### What the internal reviewer may block on

The reviewer fixes the round's scope before it weighs severity. A *first review*
covers the whole branch, and the reviewer calls it first only when the recorded
history is positively the initial one. In a round the reviewer started, only
its unresolved earlier blockers and defects or regressions the correction
commits caused can block; a defect that was already there at the previously
reviewed commit is reported as a prominent non-blocking advisory, even if it is
serious. In a round your request started, only your request, what it needs and
defects within those corrections can block, and that stays true through later
internal rounds until you send another instruction. A cost you accept (for
example a check that was not made) stays accepted. The coder answers every item
with whether it changed it, why and the commits, and the reviewer checks those
commits against git. When the history a review depends on is unavailable (a
task from before results were recorded, a pruned link, an unreadable capture),
the reviewer refuses to approve and names exactly what is missing; a GitHub
hand-off can also carry its own truncation notice, so what the reviewer reads
is not always the complete original request. These are instructions to models,
not enforced rules, and the repository's own build and test gate always
applies.

Reviews follow these rules:

- **State or marker.** A collaborator's `Approve` review (`APPROVED`) votes
  `/approve` and `Request changes` (`CHANGES_REQUESTED`) votes
  `/request-changes`, with no marker needed. A `Comment` review votes only
  through a marker line in its body. Requesting changes (by
  state or by marker) is tested first, so an `Approve` review with a
  `/request-changes` line requests changes, and a `Request changes` review
  with an `/approve` line does too.
- **Newer than the last hand-off.** A review counts by the time it was
  submitted, the same bound as for comments: later than the last time the task
  left the review gate (before the first hand-off, later than the head commit).
  A review submitted while the coder revises is carried into the next round. Pending (unsubmitted) and
  dismissed reviews never count.
- **Same author fence** as comments (below).
- **The newest vote wins** across comments and reviews together. If a comment
  and a review carry different verdicts at the same second, the tie resolves
  to request changes. A comment votes at the later of its creation and its
  last edit, so editing an older marker comment makes it the newest vote.
- **Inline comments go with their review.** An inline comment is handed over
  when its review qualifies and its own author passes the same author check
  (an owner, member or collaborator, and not a bot), whatever its own date,
  and never when its review does not qualify.
- **Editing is limited.** A review has no edited time, so editing its body or
  its inline comments counts only while the review is still newer than the
  last hand-off. Edits after the hand-off do not count; post a new comment or
  review.

Five things worth knowing:

- **Only comments and reviews newer than the last hand-off count.** Once a
  verdict has been handed to the coder it will not be read again, with or
  without a new commit, so there is nothing to clear between rounds. Before
  the first hand-off the bound is the head commit. A vote cast while the coder
  revises, approval included, is read when the task next reaches the gate; if
  it is the newest vote and an approval, the task goes to `done` without you
  seeing the revision (`done` merges nothing). The hand-off time is the daemon
  host's clock, so a clock far behind GitHub's can repeat a verdict.
- **Prose does not retract a verdict.** Only the markers are read, so a
  follow-up comment saying "wait, hold off" does not undo an `/approve` —
  and `/approve` moves the task to `done` within a minute. To change your
  mind, post the other marker.
- **Editing an earlier comment to add the marker works.** The check is on
  a comment's last-edited time, not the time it was first posted, so
  appending `/approve` to the review you already wrote counts.
- **The marker must be the whole line.** It is compared by equality once
  trailing spaces are stripped, so `> /approve` (GitHub's quote-reply
  prefix), `use /approve to vote` and `/approved` are all *not* verdicts.
  A typo is silently not a verdict either; the task just keeps waiting.
  One thing this does not exempt is a fenced code block — GitHub's API
  returns raw markdown, so a bare marker line inside triple backticks
  still votes. Indent it, or break it up, when you are quoting the
  convention rather than using it.
- **Only people with standing in the repo can vote.** A comment or review
  counts only if GitHub reports its author as `OWNER`, `MEMBER` or `COLLABORATOR`
  — this repo is public, so without that fence any passer-by could
  `/approve` a task to `done`, or burn a coder+reviewer lap at a time with
  `/request-changes`. Comments from `[bot]` accounts are skipped on top of
  that, so a CI reviewer is never mistaken for your verdict. Neither fence
  distinguishes *you* from an agent acting as you: anything commenting
  under your account counts as you.

**Answering from choco instead.** You can also answer without touching the
PR, with `choco task send`:

```
choco task send <id> --text /approve
choco task send <id> --text $'Two things to fix: …\n/request-changes'
```

The marker rules are the ones listed above for comments: `/approve` or
`/request-changes`, alone on its own line. A reply with no marker, or with
both, is refused and nothing is sent. This differs from a comment carrying
both, which counts as `/request-changes`. The rest of the reply goes to the
coder as the review. Nothing is posted to the PR. Use one channel at a time:
a choco `/approve` sent within a minute of a newer PR `/request-changes`,
before the task has read it, wins.


## Escalation limits and CI polling

`awaiting_human_review` backs off while it waits for a verdict: it checks the
PR every minute for the first 6 hours, every 5 minutes for the next 24 hours,
and every 30 minutes for the next 3 days. A verdict anywhere in that window
works as an early one, at most one polling interval late. If none arrives
within 102 hours (about four days) the task stops waiting and parks at
`escalate_to_human`, where `choco task send <id> --text "<note>"` resumes it into
`revising`. A reply that is only `/approve` or `/request-changes` is refused
there: the gate doesn't read markers, so it would be a note that starts a coder
lap. To watch again, run `choco task retry <id>`; the schedule starts over and
no coder lap is spent. Comments and reviews posted before the timeout are not
counted after that, except what the gate's last look at the deadline reads
(it runs the check once more before it gives up); post them again. `retry`
after a `checks_polling` timeout re-watches CI the same way. A merge needs no
`retry`: see below. A fourth `/request-changes`, after three revise rounds, parks
it the same way instead of looping; so does the 4th conflict round
(`base_conflict`) since the last escalation, which is counted separately from
your `/request-changes` rounds and in total, not in a row, and resuming from there starts the
count over. `internal_review` parks the task there on its 4th rejection in a
row (an approval starts its count over), and `checks_polling` does the same
on the 4th red CI result in a row (any other outcome starts it over). A red
result is the first finished red by default; with the opt-in re-run on, it is
one that is still red after the failed Actions jobs were re-run once for that
head, and while the re-run is pending the stage keeps polling and counts
nothing.
`checks_polling` polls every 30 seconds for up to 30 minutes and takes one last
look at CI when the time is up. If the machine slept through the deadline, it
watches up to 30 more minutes first, so a CI result that landed while it slept
is still seen (keep the machine awake all the same: a daemon restart drops that
extra time). A timeout, and
a cancelled, startup-failure or action-required check (`ci_cancelled`,
`ci_startup_failure`, `ci_action_required`), park the task at
`escalate_to_human`. Green (every check passed or was skipped) and
`no_checks` (no check reported for 3 minutes) go to `awaiting_human_review`.

### A PR merged while the task is parked

`escalate_to_human` and `blocker` each watch for one thing: that the task's PR
was merged. They read only the PR's state (`gh pr view <number> --json state`),
never its comments, reviews or conflicts, so a `/approve`, a `/request-changes`
or a conflict cannot move a parked task. When the state is exactly `MERGED` the
task moves to `done` (and is closed, not cancelled), with no coder or reviewer
lap, so merging the PR by hand is all it takes: do not cancel the task and do
not send a note.

The check runs every minute for the first 6 hours after the task parks, every
5 minutes for the next 24 hours, and every 30 minutes after that, with no time
limit. A PR that is open or closed without merging leaves the task waiting
(a closed-unmerged PR is not a merge). A read that fails (GitHub unreachable,
`gh` logged out) is shown in the task's events and leaves the task waiting; it
reads again at the next interval, and a hung `gh` call can hold the check
until the task is cancelled or paused. While a task is paused or cancelled
nothing is read, so a merge made then is seen after `choco task resume`, never
for a cancelled task. If the task has no PR yet (it parked before `open_pr`,
for example at `blocker`), there is nothing to read and it keeps waiting for
your answer. A note sent with `choco task send` still goes to `revising` as
before, and stops this check.

After a review or CI timeout, `choco task retry <id>` is only for watching an
unmerged PR again; it is not needed to notice a merge. It works at either
parked gate when the task got there by a timeout, even when the gate also
watches for the merge, and the check for the merge stops while the original
watcher runs.

Workflow files already copied into a project are never rewritten, so they
do not have this check until you add it to them from the built-in files.

## The PR body and the issue it closes

The PR body `open_pr` publishes holds the description the `describe_pr` writer
wrote and the internal reviewer's report. If the writer's text is empty, the
body says the writer wrote no description, in place of it. A closing keyword
followed by an issue reference in either is rewritten (`Resolves #84` becomes `Resolves issue 84`, inside
code blocks too, since GitHub doesn't say whether it skips code), so only the
lines the script builds from the task's closes list can close an issue.

`choco task create --closes N` (repeat it for several issues) decides what the
PR closes. Each number puts one `Closes #N` line at the top of the generated
block, so merging the PR closes those issues. A task created without
`--closes` closes nothing. The title is plain text: every `#N` in it, including
a trailing `(#N)`, only gets a `Refs #N` line, which links but doesn't close
(an issue that is also closed gets just its `Closes` line). With neither, the
PR body says so. The internal reviewer is told the closes list. It checks the coder's work
report against the code: a report claim that the PR closes or fixes another
issue is a minor inaccuracy that it lists for the writer to correct, and the
writer is told not to write that claim either.

Wrong or incomplete description prose is corrected by hand on the PR (see
below), not with `/request-changes`: a request for changes costs a coder lap
and a review lap, and the writer never reads PR comments or hand edits. A
`/request-changes` that asks only for description changes is still accepted:
the coder records it in its work report and makes an empty commit, and the
description is written again on the way back to `open_pr`.

### Editing the PR body by hand

`open_pr` writes its text between `<!-- choco:pr-description:begin -->` and
`<!-- choco:pr-description:end -->`. When the body has exactly one such block
(the begin line, then the end line), each lap replaces only that block and
keeps every line outside it unchanged (apart from adding a final newline
when the body lacks one). After each successful publish it
saves a copy of the block it published in the worktree's private git
directory (`choco-open-pr-published.md`).

With that copy, a line inside the block that is in neither the copy nor the
new block is moved below the end marker, under the heading
`## Kept from choco's section: lines not in choco's last published copy`, with
a timeline note saying how many lines moved. The test is membership in the
saved copy, not authorship: usually such a line is a hand edit, but choco
doesn't claim a person wrote it. Later moves add a new heading and group
after everything already outside the block. Moved lines are rewritten like any
other text so they can't close an issue, and after that they are outside text:
edit or delete them freely.

What this does and doesn't keep:

- Lines are compared whole, ignoring only trailing spaces, tabs and CRs. A
  line already in the copy or in the new block needs no move.
- A line you delete inside the block is not kept: the block is rebuilt from the
  writer's new text, so the line is back only if that text has it. A line you add
  that equals another line of the copy or of the new block, such as a second
  `- none`, isn't moved: if the writer's text later drops it, it is gone.
- A PR opened by an older choco has no copy. Its next update replaces the block
  as before and says so in a timeline note; it saves its first copy then, so
  hand edits are kept from the update after that.
- If the copy can't be saved after publishing, the stage fails with a message
  saying so. The copy can then be missing (the next lap may replace the block
  with a note), stale (the write was refused before it began, for example a
  read-only copy, so the old complete copy stays) or partial (a kill or a full
  disk partway). The same holds if a lap is killed while the copy is being
  written. From a stale or partial copy the next lap compares as usual and may
  move some of choco's own text as if you had written it.
- A body without exactly one block is left unchanged, with a note, and nothing
  is moved.
- Only the body as read at the start of the lap is protected: an edit saved
  to GitHub after that read can still be overwritten.

Put your own text and any ruling the PR must keep (CI versions, probe results,
required sections) below the end marker, where laps keep it. A later lap can
still drop a section the writer itself wrote inside the block.

## CI re-run of failed jobs (opt-in)

By default the first finished red CI result is final: `checks_polling` goes to
`revising` at once, even while other checks still run, and nothing is re-run.

A project can turn on a one-time re-run: before reporting red, the failed
GitHub Actions jobs are re-run once for the PR's current head (a failing check
that is not an Actions job is red at once, and a cancelled check is never
re-run). While the re-run is pending the stage keeps polling. With it on,
behaviour is exactly the earlier one.

The setting is `CI_RERUN_FAILED` in `checks_polling`'s `env:`:

- unset, empty or `"off"`: off (the default);
- `"on"`: on;
- anything else (`On`, `yes`, `true`, `1`, ...): each poll attempt fails with a
  note naming the variable, the stage makes no progress and times out to
  `escalate_to_human`. It never re-runs a job.

To turn it on, eject the workflow with `choco project init-workflows <project>`
(or open an existing copy) and set `CI_RERUN_FAILED: "on"`, quoted, in
`checks_polling`'s `env:`.

A key in the workflow always wins over the daemon's environment. A workflow
whose `checks_polling` has no `CI_RERUN_FAILED` key (a hand-written file, or a
copy ejected before this setting existed) inherits the variable from the
daemon's environment, so "unset means off" holds only if the daemon was launched
without it. It gets it if [`daemon.env`](cli.md#the-daemons-environment) gives
it in `set`, or if the launching shell exports it and `daemon.env` doesn't drop
it (`clear: true` without it in `pass`).

An ejected copy keeps the script it was ejected with. Copies made before this
setting existed still re-run. `init-workflows` never overwrites an existing
file: running it again over an old copy prints `existing` and keeps the old
YAML and script. To get the new default, delete the copied workflow files and
`scripts/ci-checks.sh` first, then eject again. Deleting only the script leaves
a keyless YAML running the new script, which takes the daemon's environment
as above.

A misspelled key name is not noticed: it reads as off.

A bad value shows in `choco task status` only as a `checks_polling` timeout
and `escalate_to_human`, the same as slow CI. The note is in `choco task
events <id> --json` (`stderr_tail`).
