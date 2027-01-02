---
name: run-choco-task
description: Drives a coding task through a ChocoFactory (choco) daemon end to end — check choco and its daemon (updating it when it is yours), write the task spec, create and watch the task, review its PR and cast the verdict, and recover a stuck, escalated or interrupted task. Use when asked to have choco implement an issue, or to run, watch, review or rescue a choco task.
---

# Run a choco task

You are the operator. Choco's agents write and review the code; you decide
what they are asked for, whether the result is good, and what happens when
they get stuck. Every stage runs the real `claude` CLI, so every lap costs
real money: read [Cost and safety](#cost-and-safety) before you start.

Flags are in `choco <command> --help`; this skill is the judgement around
them.

The built-in `coding-task-planned` workflow is the default for coding work;
plain `coding-task` is for when you have already checked the spec against the
code yourself:

```
[spec_check ⇄ spec_questions →] coding → internal_review → describe_pr → open_pr → checks_polling → awaiting_human_review → done
```

The bracketed part is `coding-task-planned` only.

Every way back goes through `revising`, which returns to `internal_review` (or stops at `blocker`):
`internal_review` requests changes, `checks_polling` sees a failed check, you
post `/request-changes`, the PR starts conflicting with its base (`base_conflict`
sends it to `revising` to rebase), you answer a blocker, or someone resumes
the task from `escalate_to_human`.

`describe_pr` is a read-only `writer` turn that writes the PR description after
every approval, from the spec, the coder's work report, the internal reviewer's
report and the branch's diff. If it fails, the task is `stuck` there and
nothing is published. Read-only is detection, not undo: when choco detects that
the writer changed the worktree, it parks the task and does not revert the
change. Inspect the worktree and reset any change before `choco task retry`: a
plain retry can take the retained change as its new starting point.

A coder that hits a rule the spec sets and that leaves no way forward (for
example, a pinned dependency that doesn't build, where the spec forbids
substituting another) reports `blocked` instead of finishing, from `coding` or
`revising`, and the task waits at `blocker` for your answer. It costs no
rejection count.

A task parks at `escalate_to_human` after a 4th rejection in a row by
`internal_review`, a 4th red CI result in a row from `checks_polling`, a 4th
`/request-changes` from you since the last escalation, a 4th conflict round
(`base_conflict`) since the last escalation (each counted
separately), after about 4 days with no verdict from you, when CI has not
finished in 30 minutes (after a last look, and up to 30 more minutes if the
machine slept through the deadline), when a check is cancelled, failed to start or needs
an action (approval) before it can run, or when `open_pr` fails. A failed `describe_pr` leaves it `stuck` instead.

Copy this checklist and tick it off:

```
- [ ] 1. Prepare: choco up to date, or a shared daemon's version noted; daemon running
- [ ] 2. Write the spec
- [ ] 3. Create the task and wait for awaiting_human_review (or a parked state)
- [ ] 4. Review the PR, vote, run the pre-merge checks, and wrap up after the merge
- [ ] 5. Recover if it got stuck or escalated
```

## 1. Prepare

**Update choco first, if the daemon is yours.** This skill describes the
latest release. Agents' prompts ship inside the daemon, so an older daemon
behaves differently from what follows.

```bash
choco update             # installs the latest release and restarts a daemon running from the install folder
choco --version
```

- **A daemon shared with other operators, or pinned to a version by someone
  else:** don't update, stop or restart it; that would kill their work. Run
  `choco server status`, note the daemon's version from its first line
  (`chocofactoryd <version> … running`), and go on. Behaviour can then
  differ from what this skill describes.
- `choco: command not found`: install it as in the
  [README](https://github.com/itsypkin/ChocoFactory#install), then go on.
- `choco update` refuses while work is in flight, meaning a task's agent turn
  or shell step that is running. A turn only waiting for an agent slot is not in
  flight; see [Cost and safety](#cost-and-safety).
- It refuses with exit 1 for a copy that wasn't installed by the install
  script; the error says what to run instead.

**First run.** Once per machine and project, from the folder choco will work
on:

```bash
claude --version
gh auth status
choco server start && choco server status
choco project list
```

Agents run the `claude` CLI, logged in as you. `open_pr` and the polls run `gh`
as the account `gh auth status` shows; it is who "you" are when voting. If the
list doesn't have your project, register its folder, from inside it:

```bash
choco project create my-project --folder .
```

**Before each task**, check the daemon:

```bash
choco server status
```

Replace `origin/main` with your default branch if it differs, in the create
command in step 3 and the pre-merge check in step 4.

- **A task forks from `--base <ref>`.** Without it, from the remote's default
  branch, freshly fetched (`origin`, or the only remote), or from the repo's
  HEAD when the repo has no remote. A `<remote>/<branch>` base is fetched
  first; any other ref is used as the repo has it. A ref that doesn't
  resolve, or a failed fetch, creates nothing. `choco task status` shows the
  `Base` line.
- **Agent caps.** A cap on how many agent turns run at once is off by
  default. Set the server's with `max_agents: N` in
  `~/.config/chocofactory/config.yaml`, and one project's own with
  `choco project create|update --max-agents N` (`0` removes it; a project with
  a cap is its own pool and doesn't use the server's slots). Unset or `0`
  means no limit, and an edit to `max_agents` applies within seconds, without a
  restart. After
  editing, read the `agent slots` line of `choco server status`: it always
  shows the server pool's limit (`no limit` when unset), so a mistyped key
  shows up there. A turn waiting for a slot reads `Queued` in `choco task
  status` and `· queued N` in `choco task list`; it is waiting, not stuck
  (see [reference/watch.md](reference/watch.md#a-turn-waiting-for-an-agent-slot)).
- **The daemon's environment is what agents and shell stages get.** By
  default it is that of the shell that launched the daemon. `daemon.env` in
  `~/.config/chocofactory/config.yaml` (`clear`, `pass`, `set`) changes it, and
  with `clear: true` nothing is inherited, so `pass` or `set` must name what the
  daemon needs, `PATH`, `HOME` and API keys included, and `PATH` must reach
  `claude`/`omp`, `git`, `gh` and the tools agents and stages run, such as `cargo`
  ([how to write it](https://github.com/itsypkin/ChocoFactory/blob/main/docs/cli.md#the-daemons-environment)).
  It is read only when `choco server start`, `restart` or `update` launches a
  new daemon. So when a stage lacks a variable or a program, exporting it in your
  shell or `choco task retry` alone changes nothing. If the daemon is yours, fix
  the setting (or your shell), run `choco server restart` once nothing is in
  flight, then retry the task. If the daemon is shared, tell its owner. A launch
  that fails with `cannot read`, `cannot parse` or `invalid setting in`
  `config.yaml` started nothing: see
  [reference/recover.md](reference/recover.md#the-daemon-wont-launch-because-of-configyaml).
- **`choco server status`** shows the daemon's version, open tasks,
  in-flight work and agent slots (each pool's running count, limit and
  queued turns). It warns when `choco` and the daemon differ in version, or
  the daemon binary changed on disk since it started: run
  `choco server restart` then if the daemon is yours, otherwise tell its
  owner.
- **`choco task status <id>`** shows which workflow a task runs
  (`builtin:<name>@<version>`, or a file path with a hash) and marks it
  `(built-in updated since task start)`, or `(changed since task start)` for
  a workflow file, when it changed. Check that line and the
  daemon's version before blaming a prompt for a run's behaviour. A workflow
  file's name line reads like a built-in; see
  [reference/watch.md](reference/watch.md#the-workflow-file-line).
  A task in a parallel group shows a `Branches` table under its `Stage`
  line: branch, kind, state, result or reason, time and cost. `no data` in
  cost means no turn recorded usage for that branch's entry, and `-` in time
  means the branch is not running (the task is not open) or a time is
  missing. `choco --json task status <id> | jq '.workflow_state.branches'`
  gives the same as JSON. The dashboard's stage cell reads
  `<group> settled/total`, and `choco task events` has one line per branch
  start and finish. See
  [reference/watch.md](reference/watch.md#reading-a-parallel-group).
  It ends with a `Cost & time` block: the task's cost (`≈ $…`, marked
  `(API-equivalent)` when every turn ran under a subscription login and
  `(estimated)` otherwise), tokens, wall and active time, and the same split
  by stage, role, lap and model. A figure the CLI did not report reads `no
  data`, `cost unknown` or `?`, never zero, and a partial total says so
  (`(N sessions without data)`, `(N turns without a cost)`). `choco --json task list` carries
  each task's total as `usage_total`, and the dashboard shows it in a `cost`
  column on wide terminals.
- **A project with no folder** (`-` in the `FOLDER` column of `choco project
  list`) finds workflow names only among the built-ins (a `--workflow` file
  path still works), and supplies no repository: for a task of a worktree
  workflow, such as `coding-task`, pass `--repo <absolute-path>`.
- **A project folder need not be a Git repository.** One that isn't in a Git
  repository, such as a plain folder holding several, supplies none either:
  pass `--repo <absolute-path>`, naming the repository the task works in. A
  worktree task that is given no repository is refused; a task without a
  worktree needs none.
- **A project folder can override a built-in.** If the *project's* folder has
  `.chocofactory/workflows/<name>.yaml`, that file wins over the built-in of
  that name, whatever `--repo` says, and choco updates don't change it (`choco
  project init-workflows` creates exactly that folder). To change a workflow, see
  the [customize-choco-workflow skill](../customize-choco-workflow/SKILL.md).
- **Don't stop or restart the daemon while a task's agent turn (including a
  parallel group's running branches) or shell step runs.** `stop` and
  `restart` refuse (see [Cost and safety](#cost-and-safety)).
  Plan launches and plan agents are not counted: these commands don't refuse
  for them, and terminal tabs are left open.
  Tasks waiting on a poll or a human survive a restart, and so do turns
  queued for an agent slot: they don't block `update`, `stop` or `restart`,
  and they start in their order after the restart.
  A forced restart while a parallel group's branches run parks the task
  `stuck` with those branches failed; `choco task retry` resumes them
  where it can and starts the rest fresh.
  The daemon logs to `~/.config/chocofactory/logs/chocofactoryd.log`; kills,
  `stuck` marks and nudges show up there first.
- **Keeping the machine awake is optional for the idle reaper, and still
  worth it for progress.** Time the host spends asleep (macOS and Linux) does
  not count towards the 30-minute idle timeout, so sleeping alone no longer
  gets a turn reaped. A sleeping laptop still makes no
  progress, and wall-clock windows keep running: the review window (about 4
  days) can park the task overnight, and a poll or review deadline that passes
  during sleep is not extended. A stage that wakes after its deadline takes a
  last look, and watches up to 30 more minutes if it slept through the
  deadline, but that does not give the lost time back, and a restart drops it.
  To keep work moving, on macOS run `caffeinate -dims` in a spare terminal.
  Don't tie it to the daemon with `-w <pid>`: the pid changes on restart.
  An unfinished turn that stays silent for 30 minutes of awake time is
  closed and the task goes `stuck`; look at its events before retrying. That
  does not apply to a turn waiting on background jobs it has signalled: the
  idle timeout leaves it alone, and the job-wait limit (one hour by default)
  bounds it instead: when the budget runs out, choco attempts one final
  message asking it to report. That message is attempted, not guaranteed, and
  the other existing end paths still apply as before.

## 2. Write the spec

The `--prompt` is the whole brief. The coder and the reviewer read it with the
read-only `get_context` tool at the start of each of their turns, `revising`
laps included; it is not pasted into their prompts. Write a technical spec, not a
sentence: the problem grounded in real symptoms, what to build, the design
decisions with their reasons, the required tests, done criteria, and an
explicit out-of-scope list.

- **Decide the design before you write it.** A spec that leaves a real
  choice open gets one invented, and the reviewer then checks the code
  against the invention. For a contested design, get a person to approve it
  first, then paste the decision in.
- **Say the test list is a floor, not the bar.** Reviewers read a detailed
  spec as a checklist; without this line, gaps the spec didn't list get
  approved.
- **Name what not to build.** Agents gold-plate, and the reviewer then
  defends whatever they added.
- **Inline everything the task needs.** The task's worktree only has what is
  committed. A design note in a gitignored folder is invisible to it.
- **Repo-wide rules go in the repo's instruction files.** An agent reads the
  repo's own `CLAUDE.md` and `AGENTS.md` (the root ones at start, nested ones
  when it reads a file in that folder), but not your `~/.claude/CLAUDE.md` or
  instruction files in folders above the repo. Anything from your personal
  setup that the task needs goes in the spec.
- **State a stop condition for any rule the coder must not work around.**
  A coder that can't keep such a rule can report `blocked` and wait for you,
  when the spec tells it to stop in that situation or every way forward breaks
  a rule the spec sets; see
  [reference/spec.md](reference/spec.md#stop-conditions).
- **Check that the design holds, not only that it builds.** List every way a
  protected event can end and say whether the protection runs on each, and
  carry in any spec checks your project's instruction files name; see
  [reference/spec.md](reference/spec.md#check-that-the-design-holds).
- **Read the issue with comments:** `gh issue view <n> --json title,body,comments`
  (`gh issue view <n> --comments` can print nothing and exit 0).
- **A task that reads an external API:** name the endpoints and fields, check
  them read-only on a real object, and paste what you saw into the spec. A
  task whose coder runs a real third-party CLI needs a budget and opt-in
  tests. Both are in [reference/spec.md](reference/spec.md).
- **Which `--help`:** the installed `choco --help` matches your daemon. For a
  task that documents or changes the CLI, build the default branch and use
  its `--help` (see [reference/spec.md](reference/spec.md#which---help-to-trust)).
- **Check for collisions against your default branch, open PRs and running tasks:**
  numbered files such as database migrations above all, then file names and
  flags, including a file another PR's tests copy or pin. Two tasks that
  both take the next number conflict, and the second PR's CI may not run.
  A running task's files show before its PR with
  `git -C <task-repo> diff --stat <base> task/<task-id>`, where `<task-repo>`
  is the task's `worktree_repo` (see
  [reference/watch.md](reference/watch.md#watching-commits-in-a-revise-lap)).
- **`--closes` decides what the PR closes.** Each `--closes <n>` makes the
  PR say `Closes #n` (repeat the flag for several issues); a `#N` anywhere in
  the title, including a trailing `(#N)`, only gives `Refs #N`. For one part
  of a multi-part issue, don't pass `--closes`: merging would close the whole
  issue. `open_pr` also keeps PR titles to 100 bytes, cutting at a word
  boundary and keeping a trailing `(#N)`, so keep the task title well under
  that.
- **Recommended: have choco check the spec before coding**, with
  `--workflow coding-task-planned`. A planning agent checks the spec against
  the code, fixes stale references, decides the design choices your intent
  implies, and asks you only when it can't go on without guessing. The coder
  and reviewer then work from its report, not your `--prompt`, on either CLI:
  text that must reach them exactly goes in a block you mark to be carried
  word for word, which the planner copies unchanged (see
  [reference/spec.md](reference/spec.md#text-that-must-arrive-word-for-word)).
  A claim it couldn't run read-only is marked **unverified**: treat it as open
  until the coder reports the probe's result. Read the report, answer
  questions and see the rest in [reference/spec.md](reference/spec.md#having-choco-check-the-spec-first-coding-task-planned).
- **Docs-only task:** every link and anchor resolves (from a copy outside the
  repo, for a skill or doc meant to be copied), every command matches `--help`,
  no fact is lost, and for a skill or doc meant to be copied every snippet
  route is taken on a throwaway daemon (by the operator, not the coder, when it
  needs an agent turn or GitHub); see
  [reference/spec.md](reference/spec.md#docs-only-tasks).
- **Text an agent or a reader acts on** (a prompt, a skill, docs): the spec
  carries behavioural acceptance criteria and names the runs that prove them,
  each with a budget and a way out that tells the internal reviewer to carry a
  "not made: <reason>" item to the human gate; see
  [reference/spec.md](reference/spec.md#text-an-agent-or-a-reader-acts-on).
  To see what an omp role reads from a commit's files, ask one omp turn with
  `${CLAUDE_SKILL_DIR}/scripts/omp-probe.sh`; see
  [reference/spec.md](reference/spec.md#probing-what-an-omp-role-sees).

## 3. Create and watch

```bash
choco task create --project <p> --workflow coding-task-planned \
  --title "<what it does>" --closes <n> --base origin/main \
  --prompt "$(cat spec.md)"
```

- Keep `spec.md` outside the repository, in a temp directory, for example.
  The task reads only the text `--prompt` passes, not files in your checkout.
- To keep the new task's id in a script, use
  `id=$(choco --json task create … | jq -r .id)`.
- Every `choco task` command that takes `<id>` (status, events, send, cancel,
  retry, pause, resume, reconfigure) accepts the full id or a unique
  case-sensitive prefix of at least 8 characters, such as the first 8
  characters of a full id. An ambiguous prefix fails listing every match and
  does nothing; a prefix with no match, or under 8 characters, fails with
  `no such task`. The daemon's HTTP API takes full ids only.
- Per-task overrides beat editing shared config:
  `--role-model <role>=<model>`, `--role-system-prompt-file <role>=<path>`,
  `--role-cli <role>=<cli>`. A model may end in an effort level, for example
  `--role-model coder=claude-sonnet-5-6:xhigh` (`low`, `medium`, `high`,
  `xhigh`, `max`); set effort only this way. See
  [docs/models.md](https://github.com/itsypkin/ChocoFactory/blob/main/docs/models.md#effort-level).
- After creating, compare the `Base` line in `choco task status` with the
  commit you wrote the spec against. If they differ and the commits between
  them touch files the spec names, check the spec still holds.
- **Running a role on omp** (`--role-cli <role>=omp`): see
  [reference/spec.md](reference/spec.md#running-a-role-on-omp).
- **Wait for the task to stop.** One command covers the whole run:
  `choco task status <id> --until attention --timeout <dur>`. It returns
  when the task is open at `spec_questions` (the planner needs your answer;
  reply with `choco task send <id> --text "<answers>"`), at
  `awaiting_human_review` (vote, step 4), at `escalate_to_human`
  (`choco task retry` or `choco task send`, step 5) or at `blocker` (the
  coder reported `blocked`: read its report with
  `choco --json task status <id> | jq -r '.workflow_state.payload.stages | (.revising // .coding).summary'`,
  then answer with `choco task send <id> --text "<answer>"` or cancel), or when it is paused,
  stuck, cancelled or closed. Its stderr line and exit code say which. The exit codes are in
  [reference/watch.md](reference/watch.md#waiting-with---until); typical
  stage times for choosing `--timeout` are in
  [reference/watch.md](reference/watch.md#stage-times).
- **Read a stage's verdict text** with
  `choco --json task status <id> | jq -r '.workflow_state.payload.stages.<stage>.summary'`
  for `spec_check` or `internal_review`. It is empty while a launched new lap
  of that stage runs, is interrupted or is stuck, and empty is neither approval
  nor rejection. (Before the agent launches, while the turn is queued, held by
  a pause, or failed before it started, the previous run's text can still
  show.) An earlier lap's applied verdict is read from the task's recorded
  history (see
  [reference/watch.md](reference/watch.md#reading-an-earlier-applied-verdict)).
  For the coder's report when the task is parked at `blocker`, which holds the
  reason it stopped, use
  `choco --json task status <id> | jq -r '.workflow_state.payload.stages | (.revising // .coding).summary'`
  (only while parked at `blocker`; during a revise lap it is the first coding
  report, so read the latest from the history).
  The description the writer wrote is `.workflow_state.payload.stages.describe_pr.summary`.
  While the task is open, the coder's work report (what the reviewer checks
  and the writer reads) is in the worktree's private git directory, never
  committed: `cat "$(git -C <worktree> rev-parse --git-dir)/choco-work-report.md"`.
  Every report, and watching
  commits while a revise lap is still open, are in
  [reference/watch.md](reference/watch.md#reading-a-stages-verdict-text).
- **Find the task's PR** in the `Review` row of `choco task status <id>`
  (label and URL), or print just the URL with
  `choco --json task status <id> | jq -r '.reviews[0].url // empty'`. It is
  there once a publication succeeded. Printing nothing means choco has recorded
  no review for the task, not that there is no PR: ask GitHub with
  `gh pr list --head task/<task-id>` (add `--state all` once it is merged or
  closed).
  Going the other way, `choco task list --search '#<n>'` (`'!<n>'` is the same;
  bare `<n>` also matches task ids starting with it) lists the tasks whose
  review has that number. The list shows no link, and the number can repeat
  across repos, so narrow it with `--project` and check the `Review` row of
  `choco task status <id>` before you act on a task. A review number is not a
  task id: `<id>` arguments don't take it.
- **Read the newest events** by running
  `${CLAUDE_SKILL_DIR}/scripts/tail-events.sh <task-id> [n]` (needs `jq`).
  `choco task events` is oldest first, so `choco task events | tail` shows
  the task's first minutes and looks stale.
  If you capture `choco --json …` output in a variable, replay it with
  `printf '%s\n' "$x" | jq`, never `echo "$x"`: zsh's `echo` turns the JSON's
  `\n` and `\u001b` escapes into raw characters, and `sh`'s (macOS `sh`, dash)
  turns `\n` and `\\` (not `\u001b`) into them, so a replay can pass by luck
  and still be unsafe. When it fails, jq says
  `control characters from U+0000 through U+001F must be escaped`
  (or `Invalid escape`). The JSON itself is valid.

What each stage does, and what can mislead you while it runs, is in
[reference/stages.md](reference/stages.md).

## 4. Review the PR and vote

Choco's internal approval is not your review. Read the diff yourself, or have
an independent reviewer do it, and look for what agents systematically miss:

- **Does the branch still merge into your default branch?** GitHub runs no
  `pull_request` workflows on a conflicting PR, so its checks stay empty.
  Choco now rebases a PR that starts conflicting while it waits: the gate
  sends it through `base_conflict` and `revising`. Comments you posted since the last hand-off, marker or not, go with it. An `/approve` of a
  conflicting PR is set aside, so approve again when the rebased PR is back.
  An approval sent with `choco task send` is not conflict-checked: run
  `gh pr view <n> --json mergeable` first.
- **Did CI actually pass?** Green from `checks_polling` means every check
  passed or was skipped. A task that arrives through `no_checks` means no CI
  ran on the PR (a repo without CI, or a PR GitHub runs no workflows on).
  Either way, run `gh pr checks <n>`.
- **Tests for the new branches**, not only the ones the spec listed. Break
  the main fix in a scratch copy and confirm a test fails.
- **Claims are not evidence.** Code comments ("deliberately untested"),
  commit messages and "addressed in <sha>" replies are claims to verify.
  Check the readings the coder took and what it did not do against the
  spec. They reach you through the PR description (written by the writer from
  the coder's work report) and the internal reviewer's report, so read both,
  not only the coder's summary. A coder's
  "not re-run" on a run the spec requires is an unmet requirement, unless it
  reported the run as "not made: <reason>" within the spec's budget and way
  out, and finished. Every
  required run has a budget in the spec.
- **Where to put facts you add to the PR body.** Put CI versions, probe results
  or required sections below `<!-- choco:pr-description:end -->`: laps keep
  text outside choco's block. A line you add or change inside the block moves
  below the end marker on the next refresh only when choco has a saved copy of
  its last block and the line is in neither that copy nor the new block (a PR
  from an older choco gets its copy on its first refresh, so protection starts
  the lap after). A line that the new text also contains stays inside and is
  gone once the writer drops it; a line you delete inside the block is not kept,
  and is back only if the writer's new text has it. A later lap can still drop a
  section the writer wrote there.
- **Numbered artifacts** (migrations above all) against what has landed on
  the default branch since the task started.
- **New messages and states**: read each one with the values its own path
  passes, and check every new state has a way out.
- **Your repo's own recurring review findings**, if you know them.
- **A docs PR** has no code tests to break; check it against the
  [docs-only criteria](reference/spec.md#docs-only-tasks) and check that the
  spec's acceptance runs were run and reported.

**The verdict is a PR comment or a GitHub review**: `/approve` or
`/request-changes` on a line of its own, anywhere in the text. A
collaborator's Approve or Request changes review votes by its state. On your
own PR, GitHub only allows a Comment review, so put the marker on a line of
its body. You can
also answer with `choco task send <id> --text "..."` carrying exactly one of
the two markers on a line of its own; a reply with neither or both is
refused, and nothing is posted to the PR. What counts as a vote (the head
commit fence, edits, ties, who can vote, fenced markers) is in
[reference/review.md](reference/review.md).

**Batch your findings into one `/request-changes`.** Each one costs a coder
lap and a review lap. Prefer approve-and-file-a-follow-up for minor points.
Fix wrong or incomplete description prose by hand on the PR instead: the writer
never reads PR comments or hand edits.

The coder makes only the changes you ask for, so repeat in your comment any
earlier review finding you want fixed.

**Your vote isn't charged against earlier internal rejections.**
`internal_review`'s count starts over every time it approves, and a task only
reaches you after an approval. What does accumulate is your own votes: the 4th
since the last escalation parks the task. Conflict rounds are counted
separately from your votes (the 4th since the last escalation parks it). `choco task status` shows the
current counts on its `Loop counters` line.

**The coder often ignores your `/request-changes` comment** and works from
the internal reviewer's earlier summary instead. After each lap, check that
each of your items maps to a commit (while the task is still open, see
[reference/watch.md](reference/watch.md#watching-commits-in-a-revise-lap)),
then read the rest of the lap's diff for changes nobody asked for. Watch for an **empty commit**: the coder
makes one when every item you asked for is about the PR description, records
the request in its work report, and the description is written again; the commit
moves the head past your comment without changing anything. A short lap is
not by itself an empty one: check its commits. What to do next
is in [reference/recover.md](reference/recover.md).

**`/approve` moves the task to `done`; merging the PR is still your job.**
Merging the PR also moves the task to `done` at the gate's next check
(every minute for its first 6 hours, then every 5 minutes, then every 30
minutes after 30 hours), without a vote, so don't post `/approve` after
merging; a PR closed without merging doesn't move the task. A task parked at
`escalate_to_human` or `blocker` notices a merge the same way, on the same
schedule counted from when it parked, with no time limit: don't cancel it or
send a note. `done` deletes the task's local branch only if it was
pushed or merged; the remote `task/<id>` branch stays unless the repo
deletes merged head branches.

Before you merge, check what it will close:

1. `gh pr view <n> --json closingIssuesReferences` shows what the PR body
   closes.
2. Commit messages are not covered by that, and each one lands with a merge
   commit and closes what it names. Check the pushed branch (the PR's
   `headRefName`); the task's worktree is gone once it is `done`. No output
   means no commit closes anything:

   ```bash
   git fetch origin
   git log --format=%B origin/main..origin/<head-branch> \
     | grep -inE '(close[sd]?|fix(e[sd])?|resolve[sd]?)[*_]*:?[*_]* +(([a-z0-9_.-]+/[a-z0-9_.-]+)?#[0-9]+|https?://github\.com/[^ ]+/issues/[0-9]+)'
   ```

**After the merge,** check that `choco task status <id>` shows the task
`closed` once the gate's next check has run, and remove what you made for
it outside the repo: spec drafts, probe files, scratch worktrees and any
throwaway daemon.

**When someone else reviews,** drive the task to `awaiting_human_review`
and run the sanity checks above: the PR merges cleanly, CI passed
(`gh pr checks <n>`), and what the PR and its commits close. Then hand the PR
number to the reviewer and stop; don't vote or merge. Anything commenting
under your account votes as you, so don't paste the markers on their own
line in a comment.

## 5. Recover

Read [reference/recover.md](reference/recover.md) when a task is `stuck`,
parked at `escalate_to_human`, ignoring your review items, working from a wrong
instruction, or needs cancelling. In short:

- `choco task send <id> --text "..."` works on every unfinished task. The
  message is kept, and every agent turn launched later gets all of them after
  its prompt. At a human gate (task not `stuck`) it is the gate's answer, so
  markers apply; at an open task's chat stage it is also relayed; anywhere else
  it is only recorded: it starts nothing, a running turn doesn't see it, and it
  adds no coding lap. Success is no proof a model read it.
- A wrong instruction (in the planner's report or your own text) → don't cancel
  and recreate the task: `choco task pause <id> --now`,
  `choco task status <id> --until paused --timeout 5m`, check the stage, `send`
  the correction, `choco task resume <id>`; see
  [reference/recover.md](reference/recover.md#correcting-a-wrong-instruction).

- A task showing `Queued` is waiting for an agent slot, not stuck: don't
  `retry` or `cancel` it (a `send` is only recorded, and the turn gets it when
  it starts); see
  [reference/recover.md](reference/recover.md#queued-is-not-stuck).
- `pausing` or `paused` → you (or someone) held the task:
  `choco task resume <id>` continues it. `retry` is refused on it, and the
  message names `resume`. A `send` is accepted: at a gate it is the answer, and
  a next stage that isn't terminal starts on resume (an answer that leads to a
  terminal stage closes the task at once, and `resume` is then refused);
  anywhere else, a chat included, it is only recorded. `resume` itself
  can refuse: at an agent or group stage with nothing to start or wait for it
  marks the task `stuck`, and `retry` then continues it. See
  [reference/recover.md](reference/recover.md#pausing-a-task).
- `stuck` → find out why in `choco task status <id>`, then
  `choco task retry <id>`. On a task stuck in a parallel group, retry
  re-runs only the failed branches and keeps the finished ones, listing
  each branch and whether it resumed (`--resume` is refused if a failed
  branch can't resume; `--fresh` starts every failed branch fresh); it is
  refused while a branch session is still live (wait for it to end, then
  retry, or cancel).
- `escalate_to_human` → if you merged the PR, wait: the task moves to `done`
  by itself at its next check (don't cancel it or send a note); after a review
  timeout of an unmerged PR, `choco task retry <id>`
  watches again at no cost; after a CI timeout, re-run CI on GitHub, then
  `choco task retry <id>` (if `choco task events <id> --json` shows a
  `CI_RERUN_FAILED is '...'` note instead, fix that value in the workflow file,
  then retry); after any other escalation (a cancelled or
  failed-to-start check, a loop guard), `choco task send <id> --text "<note>"`
  moves on through a coder lap. `/approve` alone is refused there.
- `blocker` → the coder stopped on a rule the spec sets. Read its report,
  then `choco task send <id> --text "<answer>"` (a reply that is only
  `/approve` is refused) or `choco task cancel <id>`; a merged PR closes the
  task by itself; see
  [reference/recover.md](reference/recover.md#blocker-answer-or-cancel).
- `choco task cancel <id>` is final and deletes the task's worktree and
  local branch; `--keep` keeps both for you to take over.

## Cost and safety

- **Every workflow role runs at effort `high` by default** on both CLIs, which is
  slower and costs more than `medium`; add `:medium` to a role's model to
  lower it.
- **Every stage runs a real agent CLI** (`claude`, or `omp` for a role with
  `cli: omp`). Don't create a task to try something out, except the budgeted acceptance tasks a spec assigns to the operator or another named person (see [reference/spec.md](reference/spec.md#docs-only-tasks)). For a first run, pick a small, real change.
- **A project folder's `.chocofactory/workflows/` and any `--workflow` file
  can run shell commands as you.** Registering a folder on a project trusts its
  workflows, whether or not the folder is a repository.
- **To free the machine for a while, or to hold one task while another
  finishes, pause it** instead of cancelling it: `choco task pause <id>` lets
  a running turn finish and starts nothing new; `--now` also stops the turn
  (`choco task resume <id>` continues the same session where the CLI can).
- **Cancel a task that is going round in circles** rather than letting it
  spend a coder lap per round.
- **`choco update`, `choco server stop` and `choco server restart` refuse
  with exit 3 while a task's agent turn (including a parallel group's running
  branches) or shell step is running, and while a `pausing` task still has
  one running (a `paused` task never blocks them).** Plan launches and plan
  agents never block them. `--force` goes
  ahead and marks that work `stuck`; use it only if you are prepared to
  `choco task retry` those tasks. Turns queued for an agent slot are not
  running: they never block these commands, and the commands print `N queued
  turns will wait and start in order after the restart.`
