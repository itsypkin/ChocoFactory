# Plans

A plan is a list of steps. Choco opens an agent for each step, in its own terminal tab, once the steps it needs are done. You talk the work through with a planner agent, and it submits the list.

## You need

- herdr-app, with `hc` and `herdr-app` on the daemon's `PATH`.
- Claude Code, and omp for the example's `researcher`; without omp, set its `cli:` to `claude`. By default `planner`, `follower` and `driver` run on Claude Code and `researcher` on omp. All four also have a command for the other CLI: pick it with `--cli` at `plan start` for the planner or with a step's `cli:`, or change the role's default `cli:`.
- For the example's driver, the [`run-choco-task` skill](../README.md#using-choco-from-claude-code) in your project.

## A first plan

1. In your project's folder, copy the example roles. It copies nothing if you already have a `.chocofactory/plans/`.

   ```bash
   ver=$(choco --version | awk '{print $2}')
   d=$(mktemp -d) &&
     git -c advice.detachedHead=false clone -q --depth 1 --branch "v$ver" https://github.com/itsypkin/ChocoFactory.git "$d" &&
     mkdir -p .chocofactory && [ ! -e .chocofactory/plans ] &&
     cp -R "$d/workflows/experimental/plans" .chocofactory/plans &&
     rm -rf "$d"
   ```

2. Start the daemon from an ordinary terminal where `HC_SESSION`, `HC_SOCKET` and `XDG_STATE_HOME` are not set. With one of them set it can ask another terminal server and take open tabs for closed ones.

   `choco server restart` starts the daemon, too, if it isn't running. If this folder is already in `choco project list`, skip the second command and use that name below.

   ```bash
   choco server restart
   choco project create my-project --folder .
   ```

   Every agent of a plan starts in the project's registered folder.

3. Start a plan. `herdr-app ls` lists your spaces; put the name or id of one on this computer in place of `misc`.

   ```bash
   choco plan start --project my-project --space "misc" --title "Rate limiting" \
     --prompt "Add rate limiting to our API."
   ```

   The daemon then opens a planner tab. Claude Code may first ask there whether you trust the folder. Agents ask for permissions in their tabs as usual, so a step you aren't watching can wait for you; you can add your CLI's own flag to a role's command.

4. Agree the steps with the planner before it applies them: after that, ready steps open without asking again. Read the steps `apply` prints back. Agree by typing in the planner's own tab; an agent may refuse a "yes" passed on by another agent.

## Several repositories under one folder

A plan's folder need not be a Git repository. Say `shop/` is a plain folder that holds two Git repositories you already have, `api/` and `web/`. Copy the example roles into `shop/` as in step 1. Then, from `shop/`, run this in place of the `project create` in step 2 (if `my-project` is already registered to `shop/`, use it as it is):

```bash
choco project create my-project --folder .
```

The roles and `config.yaml` stay in `shop/.chocofactory/plans/`. Every agent of a plan starts in `shop/`, whichever repository its step names. A coding task runs in a linked worktree of the repository you give it, so name that repository in each step brief:

```yaml
- id: api
  role: driver
  brief: |
    In api/, add rate limiting.
- id: web
  role: driver
  needs: [api]
  brief: |
    In web/, show a message when the API refuses a request for being too frequent.
```

From `shop/`, the tasks for those steps look like this. This one takes the workflow by name:

```bash
choco task create --project my-project --workflow coding-task --repo "$(pwd -P)/api" --title 'Update API rate limiting' --prompt 'In api/, add rate limiting.'
```

This one names a workflow file that `web/` already has; choco doesn't create it. Without such a file, pass a name here too:

```bash
choco task create --project my-project --workflow "$(pwd -P)/web/.chocofactory/workflows/coding-task.yaml" --repo "$(pwd -P)/web" --title 'Handle rate limits in the web app' --prompt 'In web/, show a message when the API refuses a request for being too frequent.'
```

- `--repo` must be an absolute path for a worktree workflow such as `coding-task`: it is sent as written, and `./api` is refused. Without `--repo` the task would use `shop/`, which isn't a repository, so it is refused too.
- `--repo` never changes where a workflow name is looked up. A name uses `shop/.chocofactory/workflows/<name>.yaml` if that file exists, else the built-in of that name; a file in `api/` or `web/` is used only when you pass its path.

To have every agent of the plan follow the same rule, add this top-level key to `shop/.chocofactory/plans/config.yaml`:

```yaml
project_prompt_file: project.md
```

and write `project.md` in that folder, where the daemon can read it:

```markdown
Name the repository in every step brief. When driving a Choco task for a step, pass its repository's absolute path with task `--repo`.
```

The path is relative to `config.yaml`. The text joins the role's instructions in the first prompt of each agent of a plan (planner, follower and worker). It is not added to a coding task's prompt, and an agent that is already running doesn't get it.

## A company tool that starts the CLI

If this computer starts omp through another command, say `aig omp`, set that here rather than in the project's roles, which other people share. The daemon has to be running.

```bash
choco plan launchers set --omp "aig omp"
choco plan launchers get
```

Claude Code is set the same way with `--claude`. Where a role command's program is exactly `claude` or `omp`, each new agent, and each `retry`, then starts with the command set for it, followed by the role's own arguments. A path or another program runs as written. See [the CLI reference](cli.md#plan-roles-and-start-commands).

## Steps

```yaml
- id: research
  role: researcher
  brief: |
    How should we add rate limiting? Write docs/rate-limiting.md.
- id: build
  role: driver
  needs: [research]
  ticket_url: https://github.com/my-org/my-project/issues/12
  brief: |
    Add rate limiting as the research says, and open a pull request.
- id: check
  role: researcher
  needs: [build]
  delay: 24h
  brief: |
    Is the change merged and working? Write what you find.
```

`needs` names the steps a step waits for; leave it out if it waits for nothing (left blank means that too). `delay` counts from when the needed steps finish. `ticket_url` is optional: the step's ticket, as an `https` link.

## While it runs

`choco plan start` printed the plan ID; put it in place of `paste-the-plan-id`.

```bash
choco plan list --project my-project
plan=paste-the-plan-id
choco plan status $plan
```

`plan status` shows each step's ticket, pull request and ready mark, as far as there are any. The agent reports the pull request and ready mark while it works, and can replace the ticket. Ready is what the agent said: nothing checks the pull request.

With `choco plan pause $plan`, no more steps start by themselves; `choco plan resume $plan` ends the pause. `choco plan cancel $plan` ends the whole plan for good.

A plan with more than one step also gets a follower: ask it about the plan, or have it change the steps that haven't started. A started step can't be dropped. `cancel` leaves tabs and tasks as they are; clean them up yourself.

## A lost agent

Close its old tab first. Then, with the step ID, `@planner` or `@follower` as the target:

- `choco plan reopen $plan build`: the saved conversation. Then tell the agent to continue; if `/clear` or a handoff was used in it, check first which task it has.
- `choco plan retry $plan build`: a fresh agent, also for a first start that failed. It needs `status` to show the agent blocked, which a closed tab does once the daemon has checked it, usually within a minute or two (not the planner once there is a follower; `reopen` that one). It gets the work at once, so first check what the earlier one already changed. If `retry` still sees the tab you just closed as live, wait a few seconds and run it again.

After a reboot, start the daemon again the same way, on the same port. A restored shell is not an agent, and an agent herdr-app brought back without its command's flags or tools is not the one you configured: close that tab and `reopen`.

## Your own roles

`.chocofactory/plans/config.yaml` names your roles. Each has a prompt file, which must be in that folder, a default `cli`, and a command for `claude`, `omp` or both. A command whose program is exactly `claude` or `omp` starts with [this computer's start command](#a-company-tool-that-starts-the-cli) in its place. Choco already tells each agent its plan, its step and how to report, so a role's prompt only needs what is special about it. `on_attention`, if set, runs when an agent gets blocked, with the plan ID, step ID and reason added.

With `follower_pane: <mod name>` in the same file, Choco tries once to open that herdr-app mod in a pane to the right of the follower, each time it records the follower running in a tab it has just opened. That is best effort: a failure is only logged, and restarting the daemon doesn't open the pane again.
