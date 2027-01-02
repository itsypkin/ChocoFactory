---
name: customize-choco-workflow
description: Helps change how a ChocoFactory (choco) workflow runs on your own repo — different stages, roles, models, prompts or checks. Picks the lightest place for the change (a per-task override, a workflow file of your own, or a workflow in the project's folder), explains what ejecting the built-ins costs, and gives the rules for editing a workflow safely. Use when asked to change a choco workflow's stages, roles, models, prompts or checks, or to choose between a per-task override, a workflow file and a project workflow.
---

# Customise a choco workflow

This is for people who use choco on their own repos. Pick the lightest
option that does the job, and try it on one task before you commit it.

## 1. Choose where the change lives

| Option | Use it when | It can't | It costs |
|---|---|---|---|
| **1. Per-task flags** | Only a role's model, CLI or system prompt changes, for one task. | Change stages, routing or turn prompts. | Nothing. No file changes. |
| **2. Your own workflow file** | You want to try a changed stage or prompt, or run a personal variant, without touching the project's folder. | Reach teammates or other tasks. | A file to keep. A live-read caveat (below). |
| **3. A project workflow** | Every task of the project that names the workflow should get the change. A team shares it if the project's folder is a Git repository and you commit it. | Keep following choco updates for the names you edit. | An eject (section 2). |

### Option 1: per-task flags

On `choco task create`, and on `choco task reconfigure <id>` for a task that
already exists:

- `--role-model ROLE=MODEL`
- `--role-cli ROLE=CLI`
- `--role-system-prompt ROLE=TEXT`
- `--role-system-prompt-file ROLE=PATH`
- `--config '<json>'`, for anything the typed flags don't cover

Each role flag is `ROLE=VALUE` and can repeat. `ROLE` is a key of the
workflow's `roles:`: `coder`, `reviewer` and `writer` in `coding-task`, plus
`planner` in `coding-task-planned`. A name that isn't in `roles:` applies to nothing.
A model is set per role, not per stage: `--role-model coder=…` changes both
the `coding` and `revising` stages. To give one stage its own model, give it
a new role in a workflow file.

```bash
choco task create --project myproj --workflow coding-task \
  --title "…" --prompt "…" --role-model reviewer=sonnet
```

- `reconfigure` takes effect on the next turn. A session that is already
  running keeps the config it started with.
- The system-prompt flags replace the role's whole system prompt from the
  workflow. They don't add to it, so an override of the reviewer's drops the
  built-in review rules. The turn prompts don't change.
- They can't change stages, routing, prompts other than the system prompt,
  or the role fields only a workflow can set: `read_only`,
  `disallowed_tools`, `skills`, `memory`, `inherit_operator_config`,
  `mcp_servers`, `disallowed_mcp_tools`, `claude_settings`. Task config ignores those keys.
- The machine-wide `~/.config/chocofactory/config.yaml` ranks below a
  workflow's `roles:`. The built-ins set the CLI, model and system prompt
  of every role, so it doesn't change those fields of a built-in role. It
  can still give a built-in role `claude_settings` (Claude Code settings for
  the role's agents, such as `attribution` to drop the `Co-Authored-By`
  trailer), because the built-ins set none.

More: [per-role flags](https://github.com/itsypkin/ChocoFactory/blob/main/docs/cli.md#per-role-flags-and-changing-a-tasks-config),
[how a role is configured](https://github.com/itsypkin/ChocoFactory/blob/main/docs/models.md#how-a-role-is-configured).

### Option 2: a workflow file

`choco task create --workflow <path>.yaml`. A value that contains `/` or ends
in `.yaml` or `.yml` is a path. Its prompts and scripts resolve next to it.

Start from a whole folder, not a lone YAML: the file fails to load without
its `prompts/` and `scripts/`. Copy the whole
`~/.config/chocofactory/.builtin-workflows/` folder somewhere outside your
project's folder and run `chmod -R u+w` on the copy, because the built-in
files are read-only. Don't use `choco project init-workflows` for this: it
writes into the project's folder, and by-name tasks then run those copies
(that is option 3).

**Caveat:** a task started from a `--workflow` file reads that file's
prompts and scripts from where they are while it runs. Don't edit those
files, and don't switch branches in a checkout that holds them, while a task
from it is running. This holds for the YAML too.

`choco task status` marks the `Workflow file` line `(changed since task
start)` only when the YAML file itself changes, and `(missing)` when it is
gone. It doesn't flag edits to the prompt and script files, or a branch
switch that leaves the YAML's bytes the same.

### Option 3: a project workflow

`choco project init-workflows <project>` (the project must have a folder,
which need not be a Git repository) copies the built-ins into
`<folder>/.chocofactory/workflows/`. Edit them. If the folder is a Git
repository, commit `.chocofactory/`.

A task started by name from a project workflow reads these files from the
project's folder while it runs. The caveat above applies to that folder too.
A coding task still needs a Git repository: the folder, or the task's
`--repo`.

## 2. The cost of ejecting

Once the folder has `.chocofactory/workflows/<name>.yaml`, that file wins over
the built-in of that name. Choco updates stop reaching it and its prompts
and scripts. When a release changes a built-in's default, your copy keeps
the old one until you bring that change across or delete the copy and
eject again.

- **Eject only what you change.** `init-workflows` seeds all three
  built-ins (`chat`, `coding-task`, `coding-task-planned`) with their
  `prompts/` and `scripts/`. Delete the YAMLs you won't edit, so those names
  keep following the daemon. Keep `prompts/` and `scripts/` whole, because
  the YAMLs share them. Running `init-workflows` again never overwrites a
  file, but it re-creates the ones you deleted.
- **Commit twice,** if the folder is a Git repository. First the seeded
  files, untouched, with the daemon version in the message (the first line of
  `choco server status`). The ejected files don't record it. Your edits go in
  later commits. If it isn't a repository, keep an untouched copy of the
  seeded files and note the version with it.
- Renaming an ejected file, say `coding-task.yaml` to `my-flow.yaml`, makes
  the built-in name resolve to the built-in again. Set `name:` inside to
  match.

Comparing with the current built-ins and bringing their changes across:
[reference/ejecting.md](reference/ejecting.md).

## 3. Edit safely

The stage kinds and their keys, routing, loop guards, poll and watch
timing, templates, shell stages and roles are in
[reference/editing.md](reference/editing.md). Read it before you edit a
stage. The short version: a misspelt stage key or role field is rejected
when the workflow loads, but a misspelt top-level key is silently ignored.

**Another forge or CI.** The built-in coding workflows' scripts use GitHub
through `gh`; choco has no forge setting and bundles scripts for no other
forge. In a workflow of your own, with your own script and prompt paths, you
own:

- the publisher (an `open_review` stage). It can run again after it already
  wrote to the forge, so it must find and update the review it opened, and
  keeping hand edits to the description is its job;
- the CI poll, the review watcher and the merge-only watchers of parked gates;
- authentication, host and policy in those scripts;
- your copies of ejected files (section 2).

Pass agent-written text through `env:` (each rendered value is capped at
64 KiB), and have a watcher print a deciding line only after its reads
succeeded, because its output is matched even when it exits non-zero. The
publisher's output rules are in
[publishing a review](https://github.com/itsypkin/ChocoFactory/blob/main/docs/workflows.md#publishing-a-review-open_review).

## 4. Try a change first

1. Run one task with `--workflow <path>` before you commit or share the change.
2. Read `choco task status <id>`. For a file, the `Workflow file` line shows
   the path and `[hash]` the task actually runs, with `(changed since task
   start)` or `(missing)` when it changed or is gone. For a built-in, a
   second `Workflow` line reads `builtin:<name>@<version>`, with `(built-in updated since task
   start)` when the daemon's built-in changed since the task began. The first
   `Workflow` line is the YAML's `name:`, so check the path line.
3. `--workflow` takes the workflow from wherever the file is. The task's code
   still forks from `--repo`'s checkout (default: the project's folder, which
   must then be a Git repository) and `--base`. To try a project-workflow
   change on a branch, point `--workflow` at a separate checkout or
   `git worktree` of that branch.
4. To wait for every stop that needs you, run
   `choco task status <id> --until attention --timeout <dur>`. It returns at
   any open `human_gate` stage, including ones you added, and when the task
   is stuck, cancelled or closed. Exit codes: 0 at a gate, 3 stuck, 4
   cancelled, 6 closed, 5 timed out. See
   [watching a task](https://github.com/itsypkin/ChocoFactory/blob/main/docs/cli.md#watching-a-task).

Every agent stage runs the real CLI and costs money. Try it on a small, real
change.

## 5. Security

A project folder's `.chocofactory/workflows/` and any `--workflow` file can
run shell commands as you, whether or not the folder is a repository: shell
stages, poll and watch commands, and scripts. They
run with the daemon's environment. Treat `.chocofactory/` like a Makefile
or CI config, and review changes to it like code. See
[Security](https://github.com/itsypkin/ChocoFactory/blob/main/docs/workflows.md#security).

More on where a workflow comes from:
[project workflows](https://github.com/itsypkin/ChocoFactory/blob/main/docs/workflows.md#project-workflows),
[which workflow file a task ran](https://github.com/itsypkin/ChocoFactory/blob/main/docs/workflows.md#which-workflow-file-a-task-ran),
[customising workflows](https://github.com/itsypkin/ChocoFactory/blob/main/docs/workflows.md#customising-workflows).
