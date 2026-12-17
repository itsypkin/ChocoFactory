# What each `coding-task` stage does

Read this while watching a task, when its behaviour surprises you.

- **spec_check** (`coding-task-planned` only). A planning agent checks
  the spec against the task's starting commit and the remote's default
  branch, fixes what it finds, and decides the design choices your
  intent implies. It asks only when it would have to guess what you
  want.
  Its report replaces your `--prompt` for every later coder and reviewer turn:
  they fetch it with `get_context` (the latest `spec_check` result with
  outcome `ready`) and read the whole report. The planner
  can't use the file-editing tools, and a turn that changes HEAD or
  `git status` anyway parks the task as `stuck`, with the change left in
  place for you to inspect. The check covers HEAD, the branch, `git status`
  and file contents; it doesn't cover ignored paths (`target/`, `.omc/`) or
  anything inside `.git` (refs, config, hooks). It also runs when the turn
  crashes or ends without reporting.
- **spec_questions** (`coding-task-planned` only). Waits, with no time
  limit, for `choco task send`. The answer sends the task back to
  `spec_check`, not on to `coding`. Like every message, it is also appended to
  each later agent turn's prompt.
- **coding / revising.** The coder's turn is complete when
  it has called `report_outcome` and its run then ends cleanly, and the
  process exits and is cleaned up; the call alone does not complete it, and
  neither does stopping output. The initial coder turn's rendered prompt
  carries only the title and the closing issues, with no arrival; a revision
  turn's carries the title, the closing issues and the arrival. As in every
  agent turn, any operator messages follow it. The task text (or the planner's report) and, on `revising`, the
  reviewer's report, your hand-offs and its own earlier reports are read with
  `get_context`, by following the result links from where the turn started.
  When it can't read what it essentially needs, it reports `blocked` naming
  the missing lookup instead of guessing. It answers every requested item and
  in-scope blocking finding with changed or not, the reason and the commits.
  It reports `done`, or
  `blocked` when the spec's rules leave it no way forward (see the `blocker`
  entry). A turn that goes quiet
  without reporting is nudged, then closed, unless its CLI says background
  work it started is still pending (Claude Code and omp): then it is not
  nudged. Once its waits add up to 60 minutes in total for the turn (a later
  wait gets only what is left, never a fresh 60 minutes), choco attempts to
  send it one final message to stop its jobs and report; after that it gets
  no further nudge or wait. If it reports (accepted) and then ends cleanly,
  the turn completes; if it ends again without an accepted report, it is
  closed as `no_report`. The `job_wait_final` note is in `choco task events` when its write succeeded.
  The final message is attempted, not guaranteed: the other existing end paths
  still apply as before (the idle reaper, a clean exit before answering, a
  pending-clear at the deadline instant, and the usual ranking of end
  reasons). Work
  the CLI does not signal as pending, such as a named omp service, gets the
  ordinary nudges. In `revising`, the coder decides
  which PR comments are new by comparing their times with its last commit,
  and it can get that wrong across time zones, so a comment of yours may be
  treated as already handled.
- **blocker.** Reached when the coder reports `blocked` from `coding` or
  `revising`. Waits, with no time limit, for `choco task send`. The answer goes
  to `revising`, and the coder and the internal reviewer read it with
  `get_context` as your decision: where it conflicts with the spec, the answer
  wins. Each answer the task acted on is recorded as its own stage result (see
  `docs/context.md`), subject to the daemon's event retention.
  It resets no loop count, and a reply that is only `/approve` is refused.
  If the task's PR is merged meanwhile, the task moves to `done` by itself
  (the same merge-only check as `escalate_to_human`; with no PR yet, nothing
  to check).
- **internal_review.** The reviewer reads the task or spec, its own previous
  report and your hand-offs with `get_context`, and decides the round before
  weighing anything else. A first review (called first only when the recorded
  chain is positively the initial one) covers the whole branch. After a
  reviewer's own rejection, only its unresolved blockers and defects the
  corrections caused may block; an older defect it newly notices is a
  prominent non-blocking advisory, however serious. After your hand-off, only
  your request, what it needs and defects within those corrections may block,
  through later internal rounds, until you replace it; a cost you accepted
  stays accepted. It checks the coder's commits against git. If the history it
  needs is unavailable (for example before results were recorded, or pruned),
  it refuses to approve and says exactly what is missing, which sends the task
  to a human instead of resetting the scope. The reviewer is told the task's closes list. It checks
  the coder's work report against the code: a report claim that hides
  missing work blocks, and any other inaccuracy (such as a claim that the PR
  closes another issue) is a minor finding listed for the writer to correct.
  The reviewer doesn't judge a description's form. The reviewer can't use the file-editing tools, and a
  turn that changes HEAD or `git status` anyway parks the task as `stuck`,
  with the change left in place for you to inspect (same coverage and gaps
  as `spec_check`: not ignored paths, not anything inside `.git`). Before it
  approves, it runs the repo's whole gate (the commands the repo's
  instruction files say a change must pass) in its own scratch copy of HEAD,
  never in the task's worktree, and gives a failing test the change doesn't
  touch one re-run on its own, and it blocks only if it fails again. It
  approves only after a gate that ran to the end. It routes the task on its
  own verdict. Its loop guard counts rejections in a row: the 4th in a
  row sends the task to `escalate_to_human`. An approval or escalating
  starts the count over, so your `/request-changes` always gets a fresh
  internal budget. It reads the PR's comments too; only those from OWNER,
  MEMBER or COLLABORATOR accounts that aren't bots count as instruction.
- **describe_pr.** A read-only `writer` turn, after every approval (the first
  open and each human-review, red-CI or conflict round), that writes the PR
  description from the spec, the coder's work report, the internal reviewer's
  report and the branch's whole diff, and reports it as its summary. It
  shortens and arranges what those say and adds nothing; it carries what was
  not done or not verified, and where the reviewer corrects the coder's
  report, the reviewer wins. It never sees PR comments or hand edits. If
  it fails, the task is `stuck` at `describe_pr` and `open_pr` does not run.
  The writer can't use the file-editing tools, and choco detects a change
  to HEAD, the branch or `git status` when its turn ends and parks the task as
  `stuck`; it does not undo the change. Inspect the worktree and reset any
  change before `choco task retry`: a plain retry can take the retained change
  as its new starting point. A write to an ignored path, to `.git`, or outside
  the worktree is not seen.
- **open_pr.** Pushes the branch `task/<task-id>` and opens or refreshes the
  PR. The title comes from the task title; the body is the writer's
  description plus the internal reviewer's report. The issue lines at the top
  come from the task's `--closes` list (`Closes #N` each); a `#N` in the title
  only gives `Refs #N`. A closing keyword followed
  by an issue reference in the body is rewritten so it can't close anything,
  but markdown-wrapped forms (`**Fixes** #N`, `[#N](url)`, `GH-N`) aren't
  verified. Commit messages are not rewritten at all: the coder is told not
  to write `Closes #N` in one, and that is all. The pre-merge checks in the
  skill catch both.
  Each lap replaces only its own marker-delimited block of the body; text
  outside it is kept. With the copy of the last published block that `open_pr`
  saves, a line inside the block that is in neither the copy nor the new block
  (usually a hand edit) moves below its end marker on the next lap, under
  "Kept from choco's section: lines not in choco's last published copy". Without a copy (an older PR) the block is replaced and no inside
  line is moved out (a live line the new text also has is simply still in the
  new block), and a line deleted by hand is not kept either; a body with
  no single block is left entirely unchanged and nothing is moved (details in
  [docs/coding-task.md](https://github.com/itsypkin/ChocoFactory/blob/main/docs/coding-task.md#editing-the-pr-body-by-hand)).
  It is an `open_review` stage: the PR's number and URL it prints become the
  task's review (the `Review` row of `choco task status`). A later lap that
  fails to publish leaves the earlier link in place.
- **checks_polling.** Polls every 30 seconds for up to 30 minutes.
  It goes green when every check passed or was skipped. It goes red on a
  failed, errored or timed-out check, as soon as one has finished. Only if the
  workflow sets `CI_RERUN_FAILED: "on"` in `checks_polling`'s `env:` is the
  failed Actions job re-run once for this head first, and then red means still
  red after that re-run (a failing check that is not an Actions job is red at
  once). A `CI_RERUN_FAILED` value other than `on`, `off` or empty fails every
  poll and ends as a timeout (see recover.md). Red starts a paid `revising` lap (the
  4th red in a row parks the task at `escalate_to_human`). It escalates to
  `escalate_to_human` on a cancelled, startup-failure or action-required
  check (the outcome name in `choco task status` says which), and when CI
  has not finished in 30 minutes (it takes one last look at the deadline, and
  watches up to 30 more minutes if the machine slept through it, unless the
  daemon restarts meanwhile). A real failure wins over those three. A PR
  with no checks at all goes to `awaiting_human_review` as `no_checks` after
  3 minutes, so on a repo without CI, or on a conflicting PR, you review
  without CI (the gate then sends a conflicting PR to rebase). The timeline lists each check with its state.
- **awaiting_human_review.** A human gate that watches the PR's comments and reviews
  every minute for 6 hours, every 5 minutes for the next 24 hours and every
  30 minutes for the next 3 days, takes one last look, then parks at
  `escalate_to_human`. It also takes
  `choco task send <id> --text "..."` carrying `/approve` or
  `/request-changes` on a line of its own; a reply with neither or both is
  refused. A merged PR counts as approval and moves the task to `done`; a PR
  closed without merging does not. A third finding is `conflicting`: an open
  PR whose `mergeable` is `CONFLICTING` goes to `base_conflict` (a stage that
  only counts these rounds; the 4th since the last escalation parks the task)
  and then `revising` to rebase. Order: merged, `/request-changes`, conflict,
  `/approve`. An approval of a conflicting PR is set aside; an `UNKNOWN`
  `mergeable` holds an approval for one more poll.
- **escalate_to_human.** Arriving here starts all four loop counts over (internal rejections, red CI
  results, your votes, conflict rounds).
  It waits for you, with no time limit. If the PR is merged while the task
  waits here, the task moves to `done` by itself, with no `/approve`, note or
  coder lap: the gate reads only the PR's state (never comments, reviews or
  conflicts), every minute for 6 hours after arriving, every 5 minutes up to
  30 hours, then every 30 minutes. An open or closed-unmerged PR, a failed
  read, or a task with no PR keeps it waiting for a later read, with no
  promise of how soon. After a review or CI timeout, `choco task retry <id>`
  watches the unmerged PR again at no cost. Otherwise
  `choco task send <id> --text "<note>"` moves the task into `revising`.
