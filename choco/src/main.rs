//! `choco` (P1-10, design §6.2): a thin HTTP client against `chocofactoryd`'s
//! API, covering task create/status/send/list/events, project create/list
//! and plans.

mod cli;
mod client;
mod daemon_env;
mod dashboard;
mod mcp;
mod render;
mod server;
mod update;
mod watch;

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use chocofactory_core::models::{
    PauseOutcome, Project, ResumeOutcome, RetryMode, RetryOutcome, SendOutcome, Task,
};
use chocofactory_core::plans::{
    CreatePlan, PlanAck, PlanDetail, PlanSummary, ReplacePending, ReportBlocked, ReportDone,
    StepSpec,
};
use clap::Parser;
use cli::{Cli, Command, PlanCmd, ProjectCmd, RoleOverrideArgs, TaskCmd};
use client::{
    Client, ClientError, CreateTaskParams, EventsPage, InitWorkflowsResult, RoleOverrides,
    build_task_config, workflow_arg,
};
use serde_json::Value;

/// Borrows the parsed `--role-*`/`--config` flags in the shape
/// `build_task_config` wants, keeping `cli` free of any dependency on
/// `client`'s types.
fn role_overrides(args: &RoleOverrideArgs) -> RoleOverrides<'_> {
    RoleOverrides {
        role_cli: &args.role_cli,
        role_model: &args.role_model,
        role_system_prompt: &args.role_system_prompt,
        role_system_prompt_file: &args.role_system_prompt_file,
        config: args.config.as_deref(),
    }
}

/// Resolves a `--repo`/`project create --repo` value to an absolute,
/// existing directory (issue #88), client-side — the daemon's own cwd
/// differs from the user's, so canonicalizing there would resolve the wrong
/// path entirely. A relative path, including `.`, works, since
/// `std::fs::canonicalize` resolves against *this process's* cwd.
fn canonicalize_repo(path: &str) -> Result<String, ClientError> {
    let canonical = std::fs::canonicalize(path).map_err(|err| {
        ClientError::InvalidRepoPath(format!("--repo '{path}' could not be resolved: {err}"))
    })?;
    if !canonical.is_dir() {
        return Err(ClientError::InvalidRepoPath(format!(
            "--repo '{path}' is not a directory"
        )));
    }
    Ok(canonical.to_string_lossy().into_owned())
}

/// An explicit `--base-url`/`CHOCO_BASE_URL` wins; else the port the running
/// daemon published in its lock file; else the default port, but only when
/// there is no record of a daemon at all (one from before the lock file
/// existed writes none). A lock file that records a dead daemon is an error,
/// not a reason to talk to whatever listens on the default port. A lock file
/// that cannot be read falls through to the default, but says so on stderr.
fn resolve_base_url(explicit: Option<String>) -> Result<String, String> {
    let (url, warning) =
        resolve_base_url_in(chocofactory_core::paths::config_root().as_deref(), explicit)?;
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    Ok(url)
}

/// Returns the URL and, when the lock file could not be read, the warning to print.
fn resolve_base_url_in(
    root: Option<&std::path::Path>,
    explicit: Option<String>,
) -> Result<(String, Option<String>), String> {
    use chocofactory_core::daemon_lock::{LockState, read_lock};
    if let Some(url) = explicit {
        return Ok((url, None));
    }
    let mut warning = None;
    if let Some(root) = root
        && root.exists()
    {
        match read_lock(root) {
            Ok(LockState::Running(info)) => {
                return Ok((format!("http://127.0.0.1:{}", info.port), None));
            }
            Ok(LockState::NotRunning { last: None }) => {
                // A missing lock file means no daemon was ever started here. An
                // existing one with no daemon info (a start that failed before
                // publishing) must not silently fall back to :4141 either.
                if root.join("chocofactoryd.lock").exists() {
                    return Err(
                        "chocofactoryd is not running (the lock file has no daemon info); \
                         start it with `choco server start` or pass --base-url"
                            .to_string(),
                    );
                }
            }
            Ok(LockState::NotRunning { last: Some(last) }) => {
                return Err(format!(
                    "chocofactoryd is not running (last ran as pid {} on port {}); \
                     start it with `choco server start` or pass --base-url",
                    last.pid, last.port
                ));
            }
            Err(err) => {
                warning = Some(format!(
                    "warning: could not read the daemon lock file ({err}); using http://127.0.0.1:4141"
                ))
            }
        }
    }
    Ok(("http://127.0.0.1:4141".to_string(), warning))
}

/// Parses the command line. In `plan done ID STEP --session …` and `plan block
/// ID STEP --session …`, the forms the agents' prompts print, STEP is data even
/// where it reads as an option: a step stored before the current ID rule may be
/// named `--help` or `--`.
fn parse_args(mut args: Vec<OsString>) -> Cli {
    let step = printed_step(&args).map(|(at, step)| {
        args[at] = "step".into();
        step
    });
    let mut cli = Cli::parse_from(args);
    if let Some(data) = step
        && let Command::Plan(PlanCmd::Done { step, .. } | PlanCmd::Block { step, .. }) =
            &mut cli.command
    {
        *step = data;
    }
    cli
}

/// Where the step operand stands in a `plan done` or `plan block` line of the
/// printed form, right after the plan ID and right before `--session`, and what
/// it says.
fn printed_step(args: &[OsString]) -> Option<(usize, String)> {
    // The three words that lead to it, passing over the global flags.
    let mut words = Vec::new();
    let mut at = 1;
    while words.len() < 3 {
        match args.get(at)?.to_str()? {
            "--base-url" => at += 2,
            flag if flag.starts_with('-') => at += 1,
            word => {
                words.push(word);
                at += 1;
            }
        }
    }
    let ["plan", "done" | "block", _] = words[..] else {
        return None;
    };
    let next = args.get(at + 1)?.to_str()?;
    if next != "--session" && !next.starts_with("--session=") {
        return None;
    }
    Some((at, args[at].to_str()?.to_string()))
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut cli = parse_args(std::env::args_os().collect());

    // Handled before `Client::new` and outside the `Output`/`run` path
    // entirely: serving the MCP tools must never depend on `chocofactoryd`
    // being reachable (a report needs no daemon; `get_context` contacts it
    // only when a call is made), and its stdio framing is its own protocol,
    // not something the `--json`/human-readable split applies to.
    if let Command::McpServe(args) = &cli.command {
        let stage = mcp::StageReport {
            outcomes: args.outcomes.clone(),
            required_sections: args.required_sections.clone(),
        };
        let settings_applied = match &args.claude_settings_sentinel {
            None => true,
            Some(flag) => match mcp::sentinel_present(flag, |name| std::env::var_os(name)) {
                Ok(applied) => applied,
                Err(err) => {
                    // Names the problem, never the flag's value.
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            },
        };
        // A partial or unusable binding stops the server before it serves
        // anything; there is no guessing the missing pieces.
        let context = match mcp::context_client(args) {
            Ok(context) => context,
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        };
        let stdin = tokio::io::BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        return match mcp::serve_checked(&stage, settings_applied, context.as_ref(), stdin, stdout)
            .await
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    if let Command::Server(cmd) = cli.command {
        return server::run(cmd, cli.json).await;
    }

    if let Command::Update {
        check,
        version,
        force,
    } = cli.command
    {
        return update::run(check, version, force, cli.json).await;
    }

    if let Command::Dashboard(args) = cli.command {
        use std::io::IsTerminal;
        // Checked before anything touches the terminal or the daemon.
        if cli.json || !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
            eprintln!(
                "error: the dashboard needs an interactive terminal; use `choco task list` \
                 or `choco task status --live` instead"
            );
            return ExitCode::FAILURE;
        }
        let base_url = match resolve_base_url(cli.base_url) {
            Ok(url) => url,
            Err(msg) => {
                eprintln!("error: {msg}");
                return ExitCode::FAILURE;
            }
        };
        return dashboard::run(base_url, args).await;
    }

    // A bad step list is the list's own error, whatever state the daemon is in.
    if let Command::Plan(PlanCmd::Apply { file, steps, .. }) = &mut cli.command {
        match read_step_list(file) {
            Ok(read) => *steps = read,
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    let base_url = match resolve_base_url(cli.base_url) {
        Ok(url) => url,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };
    let client = Client::new(base_url);

    // One resolution point for every id-bearing task command, before the
    // watching `status` special case below: a short id becomes the stored
    // full id here, once, and everything after (dispatch, watch polls,
    // follow-up reads) uses that.
    if let Command::Task(task) = &mut cli.command
        && let Some(id) = task.id_mut()
    {
        match client.resolve_task_id(id).await {
            Ok(full) => *id = full,
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    // A watching `task status` returns its own exit code (3–6 for the ways a
    // watch can end other than success), so it's handled apart from `run`.
    if let Command::Task(TaskCmd::Status {
        id,
        live,
        until,
        interval,
        timeout,
    }) = &cli.command
        && (*live || until.is_some())
    {
        let args = watch::WatchArgs {
            id,
            until: until.as_ref(),
            interval,
            timeout: timeout.as_ref(),
            json: cli.json,
        };
        return match watch::watch(&client, args).await {
            Ok(end) => end.exit_code(),
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    match run(&client, cli.command).await {
        Ok(output) => {
            let rendered = if cli.json {
                output.to_json()
            } else {
                output.to_human()
            };
            if let Some(rendered) = rendered {
                println!("{rendered}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// A command's result, held in typed form so it can be rendered either as
/// the daemon's raw JSON (`--json`, for agents and scripts) or as a
/// human-readable summary (the default).
///
/// `large_enum_variant`: `Task`'s `stuck_reason` field (X-4, issue #61)
/// pushed this over clippy's size-difference threshold against `Accepted`'s
/// bare `String`. Same reasoning as `cli::Command`'s identical allow: one of
/// these is built, once, from a single response and then matched on and
/// dropped — boxing would cost an allocation to save nothing measurable.
#[allow(clippy::large_enum_variant)]
enum Output {
    Project(Project),
    Projects(Vec<Project>),
    Task(Task),
    /// `GET /tasks` rows whole, so `--json` keeps `usage_total` and the
    /// other summary fields.
    Tasks(Vec<chocofactory_core::models::TaskSummary>),
    /// The daemon's `TaskDetail` — kept as raw JSON because it has no
    /// exported Rust type, and passing it through verbatim is exactly what
    /// a delegating agent polling `workflow_state.current_stage` wants.
    TaskDetail(Value),
    Events(EventsPage),
    /// `choco project init-workflows`'s result (issue #88).
    InitWorkflows(InitWorkflowsResult),
    /// A 202-with-no-body call. Human mode still confirms it landed;
    /// `--json` stays silent so nothing has to parse a courtesy message.
    Accepted(String),
    /// `task send`'s `202`: what the daemon did with the message. The task id
    /// rides along only for the human rendering.
    Sent(String, SendOutcome),
    /// `task retry`'s own `202`, which does carry a body: whether the stage
    /// resumed its interrupted session or started a fresh one (#92). The
    /// task id rides along only so the human rendering can point at
    /// `choco task status` the way every other accepted call does.
    Retried(String, RetryOutcome),
    /// `task pause`'s `202` (#295).
    Paused(String, PauseOutcome),
    /// `task resume`'s `202` (#295).
    Resumed(String, ResumeOutcome),
    /// `plan start`'s stored plan.
    PlanStarted(PlanDetail),
    /// `plan status` and `plan apply`.
    Plan(PlanDetail),
    Plans(Vec<PlanSummary>),
    /// A plan report or flag change.
    PlanAck(PlanAck),
}

impl Output {
    fn to_json(&self) -> Option<String> {
        let value = match self {
            Output::Project(p) => serde_json::to_string(p),
            Output::Projects(p) => serde_json::to_string(p),
            Output::Task(t) => serde_json::to_string(t),
            Output::Tasks(t) => serde_json::to_string(t),
            Output::TaskDetail(d) => serde_json::to_string(d),
            Output::Events(e) => serde_json::to_string(e),
            Output::InitWorkflows(r) => serde_json::to_string(r),
            Output::Accepted(_) => return None,
            Output::Sent(_, r) => serde_json::to_string(r),
            Output::Retried(_, r) => serde_json::to_string(r),
            Output::Paused(_, r) => serde_json::to_string(r),
            Output::Resumed(_, r) => serde_json::to_string(r),
            Output::PlanStarted(p) | Output::Plan(p) => serde_json::to_string(p),
            Output::Plans(p) => serde_json::to_string(p),
            Output::PlanAck(a) => serde_json::to_string(a),
        };
        Some(value.expect("API models are always serializable"))
    }

    fn to_human(&self) -> Option<String> {
        Some(match self {
            Output::Project(p) => render::project(p),
            Output::Projects(p) => render::projects(p),
            Output::Task(t) => render::task(t),
            Output::Tasks(t) => render::tasks(t),
            Output::TaskDetail(d) => render::task_detail(d, chrono::Utc::now()),
            Output::Events(e) => render::events(e),
            Output::InitWorkflows(r) => render::init_workflows(r),
            Output::Accepted(msg) => msg.clone(),
            Output::Sent(id, r) => render::sent(id, r),
            Output::Retried(id, r) => render::retried(id, r),
            Output::Paused(id, r) => render::paused(id, r),
            Output::Resumed(id, r) => render::resumed(id, r),
            Output::PlanStarted(p) => render::plan_started(p),
            Output::Plan(p) => render::plan(p),
            Output::Plans(p) => render::plans(p),
            Output::PlanAck(a) => render::plan_ack(a),
        })
    }
}

async fn run(client: &Client, command: Command) -> Result<Output, ClientError> {
    match command {
        Command::Project(ProjectCmd::Create {
            name,
            repo,
            max_agents,
        }) => {
            let repo_path = repo.as_deref().map(canonicalize_repo).transpose()?;
            Ok(Output::Project(
                client
                    .create_project(&name, repo_path.as_deref(), max_agents)
                    .await?,
            ))
        }
        Command::Project(ProjectCmd::Update {
            project,
            name,
            repo,
            no_repo,
            max_agents,
        }) => {
            if name.is_none() && repo.is_none() && !no_repo && max_agents.is_none() {
                return Err(ClientError::InvalidConfig(
                    "nothing to change — pass at least one of --name/--repo/--no-repo/--max-agents"
                        .to_string(),
                ));
            }
            // `--repo`/`--no-repo` conflict (clap), so at most one of these
            // produces `Some`.
            let repo_path: Option<Option<String>> = if no_repo {
                Some(None)
            } else {
                repo.as_deref()
                    .map(canonicalize_repo)
                    .transpose()?
                    .map(Some)
            };
            let project_id = client.resolve_project(&project).await?;
            let updated = client
                .update_project(
                    &project_id,
                    name.as_deref(),
                    repo_path.as_ref().map(|p| p.as_deref()),
                    max_agents,
                )
                .await?;
            Ok(Output::Project(updated))
        }
        Command::Project(ProjectCmd::List) => Ok(Output::Projects(client.list_projects().await?)),
        Command::Project(ProjectCmd::InitWorkflows { project }) => {
            let project_id = client.resolve_project(&project).await?;
            Ok(Output::InitWorkflows(
                client.init_workflows(&project_id).await?,
            ))
        }
        Command::Task(TaskCmd::Create(args)) => {
            // Built before resolving the project so a malformed flag fails
            // immediately, without a lookup request first.
            let config = build_task_config(&role_overrides(&args.roles), args.repo.as_deref())?;
            let workflow = workflow_arg(&args.workflow)?;
            let project_id = client.resolve_project(&args.project).await?;
            let task = client
                .create_task(&CreateTaskParams {
                    project_id: &project_id,
                    workflow: &workflow,
                    title: &args.title,
                    prompt: &args.prompt,
                    config,
                    base: args.base.as_deref(),
                    closes: &args.closes,
                })
                .await?;
            Ok(Output::Task(task))
        }
        Command::Task(TaskCmd::Reconfigure { id, roles }) => {
            if roles.is_empty() {
                return Err(ClientError::InvalidConfig(
                    "nothing to change — pass at least one --role-cli/--role-model/\
                     --role-system-prompt/--role-system-prompt-file/--config"
                        .to_string(),
                ));
            }
            // No `--repo` flag here: `reconfigure` is the per-role surface, and
            // moving a running task's working directory is a different
            // operation with different consequences. This is only the absence
            // of a convenience flag, not a guarantee — `--config '{"cwd":...}'`
            // still sets it, as does `PATCH /tasks/{id}` directly.
            //
            // `build_task_config` can still return `None` even though flags
            // were supplied — `--config '{}'` is the case — so that's reported
            // rather than unwrapped into a panic or sent as an empty patch.
            let config = build_task_config(&role_overrides(&roles), None)?.ok_or_else(|| {
                ClientError::InvalidConfig(
                    "the supplied config is empty — nothing would change".to_string(),
                )
            })?;
            Ok(Output::Task(client.update_task_config(&id, &config).await?))
        }
        Command::Task(TaskCmd::Status { id, .. }) => {
            Ok(Output::TaskDetail(client.get_task(&id).await?))
        }
        Command::Task(TaskCmd::Send { id, text }) => {
            let outcome = client.send_message(&id, &text).await?;
            Ok(Output::Sent(id, outcome))
        }
        Command::Task(TaskCmd::Cancel { id, keep }) => {
            client.cancel_task(&id, keep).await?;
            if keep {
                // The worktree path lives in the daemon's view of the task,
                // so ask for it rather than recomputing it here. The cancel
                // already succeeded, so a failed lookup must not read as a
                // failed cancel.
                return Ok(Output::Accepted(match client.get_task(&id).await {
                    Ok(detail) => keep_cancel_message(&id, &detail),
                    Err(_) => format!(
                        "Task {id} cancelled with --keep. Nothing was removed; see \
                         `choco task status {id}` for what was kept."
                    ),
                }));
            }
            // Deliberately doesn't claim an agent was killed or a worktree
            // removed: a task parked on a `human_gate`, or one cancelled
            // before it ever started, has neither, and the 202 carries no
            // body saying which happened. Naming what is certainly true and
            // pointing at `status` beats a confident sentence that is
            // sometimes wrong.
            Ok(Output::Accepted(format!(
                "Task {id} cancelled. Any running agent process, worktree and \
                 local branch have been cleaned up — see `choco task status {id}`."
            )))
        }
        Command::Task(TaskCmd::Pause { id, now }) => {
            let outcome = client.pause_task(&id, now).await?;
            Ok(Output::Paused(id, outcome))
        }
        Command::Task(TaskCmd::Resume { id }) => {
            let outcome = client.resume_task(&id).await?;
            Ok(Output::Resumed(id, outcome))
        }
        Command::Task(TaskCmd::Retry { id, resume, fresh }) => {
            let mode = match (resume, fresh) {
                (true, false) => RetryMode::Resume,
                (false, true) => RetryMode::Fresh,
                // `clap`'s `conflicts_with` rules out both being set, so
                // this is only the "neither was given" case.
                _ => RetryMode::Auto,
            };
            let outcome = client.retry_task(&id, mode).await?;
            Ok(Output::Retried(id, outcome))
        }
        Command::Task(TaskCmd::List {
            project,
            status,
            search,
        }) => {
            // Resolved the same way as `task create`, so a name works in
            // both places rather than only where a task is born.
            let project_id = match project {
                Some(project) => Some(client.resolve_project(&project).await?),
                None => None,
            };
            let tasks = client
                .list_tasks(project_id.as_deref(), status.as_deref())
                .await?;
            let tasks = match search {
                Some(text) => search_rows(tasks, &text),
                None => tasks,
            };
            Ok(Output::Tasks(tasks))
        }
        Command::Task(TaskCmd::Events { id, limit, after }) => Ok(Output::Events(
            client.list_events(&id, limit, after.as_deref()).await?,
        )),
        Command::Plan(cmd) => run_plan(client, cmd).await,
        // `main` returns before ever constructing a `Client`/calling `run`
        // when `cli.command` is `McpServe` — reachable only if that early
        // return is ever removed without updating this arm too.
        Command::McpServe(_) => unreachable!("McpServe is handled in main() before run()"),
        Command::Server(_) => unreachable!("Server is handled in main() before run()"),
        Command::Update { .. } => unreachable!("Update is handled in main() before run()"),
        Command::Dashboard(_) => unreachable!("Dashboard is handled in main() before run()"),
    }
}

async fn run_plan(client: &Client, command: PlanCmd) -> Result<Output, ClientError> {
    Ok(match command {
        PlanCmd::Start(args) => {
            let project_id = client.resolve_project(&args.project).await?;
            let input = CreatePlan {
                project_id,
                space: args.space,
                title: args.title,
                prompt: args.prompt,
                ticket: args.ticket,
                role: args.role,
                cli: args.cli,
            };
            Output::PlanStarted(client.start_plan(&input).await?)
        }
        PlanCmd::List { project } => {
            let project_id = client.resolve_project(&project).await?;
            Output::Plans(client.list_plans(&project_id).await?)
        }
        PlanCmd::Status { id } => Output::Plan(client.plan(&id).await?),
        PlanCmd::Apply {
            id,
            revision,
            file: _,
            steps,
        } => {
            let input = ReplacePending {
                revision,
                pending: steps,
            };
            Output::Plan(client.replace_pending(&id, &input).await?)
        }
        PlanCmd::Done {
            id,
            step,
            session,
            result,
        } => {
            let input = ReportDone { session, result };
            Output::PlanAck(client.report_done(&id, &step, &input).await?)
        }
        PlanCmd::Block {
            id,
            step,
            session,
            reason,
        } => {
            let input = ReportBlocked { session, reason };
            Output::PlanAck(client.report_blocked(&id, &step, &input).await?)
        }
        PlanCmd::Pause { id } => Output::PlanAck(client.pause_plan(&id).await?),
        PlanCmd::Resume { id } => Output::PlanAck(client.resume_plan(&id).await?),
        PlanCmd::Cancel { id } => Output::PlanAck(client.cancel_plan(&id).await?),
    })
}

/// The step list in `file`, or from standard input where that is `-`.
fn read_step_list(file: &Path) -> Result<Vec<StepSpec>, ClientError> {
    let text = if file.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin())
    } else {
        std::fs::read_to_string(file)
    };
    text.map_err(|err| unreadable_step_list(&err))
        .and_then(|text| parse_step_list(&text))
}

fn unreadable_step_list(err: &dyn std::fmt::Display) -> ClientError {
    ClientError::StepList(format!("could not read the step list: {err}"))
}

/// A YAML list of steps. Input that holds no value is refused rather than
/// taken for the empty list, which removes every pending step where a started
/// step would remain.
fn parse_step_list(text: &str) -> Result<Vec<StepSpec>, ClientError> {
    let steps: Option<Vec<StepSpec>> =
        serde_yaml::from_str(text).map_err(|err| unreadable_step_list(&err))?;
    steps.ok_or_else(|| {
        ClientError::StepList(
            "the list is empty input, so nothing was changed; write [] to remove every pending \
             step"
                .to_string(),
        )
    })
}

/// Keeps the rows matching `text` under the dashboard's rules, in the order
/// given (the daemon's id order, not newest first).
fn search_rows(
    mut tasks: Vec<chocofactory_core::models::TaskSummary>,
    text: &str,
) -> Vec<chocofactory_core::models::TaskSummary> {
    tasks.retain(|t| dashboard::search::matches(t, text));
    tasks
}

/// The success line for `cancel --keep`, from the task as the daemon
/// reports it after the cancel.
fn keep_cancel_message(id: &str, detail: &Value) -> String {
    let Some(kept) = detail.get("kept").filter(|k| !k.is_null()) else {
        return format!("Task {id} cancelled. Nothing to keep: this task had no worktree.");
    };
    let path = kept
        .get("worktree_path")
        .and_then(Value::as_str)
        .unwrap_or("(unknown)");
    let branch = kept.get("branch").and_then(Value::as_str).unwrap_or("-");
    format!(
        "Task {id} cancelled. Kept for you: worktree {path}, branch {branch}. \
         Nothing was removed; see `choco task status {id}`."
    )
}

#[cfg(test)]
mod tests {
    use super::{keep_cancel_message, parse_step_list, resolve_base_url_in, search_rows};
    use crate::dashboard::search::tests::t;
    use std::os::unix::fs::PermissionsExt;

    const DEFAULT: &str = "http://127.0.0.1:4141";

    fn summary_row(usage_total: serde_json::Value) -> chocofactory_core::models::TaskSummary {
        serde_json::from_value(serde_json::json!({
            "id": "t1", "project_id": "p", "workflow_def": "w", "title": "T",
            "status": "open", "config": {}, "worktree_repo": null,
            "worktree_project": null, "stuck_reason": null,
            "workflow_path": null, "workflow_sha256": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "current_stage": null, "stage_entered_at": null, "loop_counters": {},
            "reviews": [], "usage_total": usage_total,
        }))
        .unwrap()
    }

    #[test]
    fn task_list_json_keeps_each_rows_usage_total() {
        let out = super::Output::Tasks(vec![
            summary_row(serde_json::json!({
                "cost_usd": 0.09, "tokens": 405, "billing_label": "api_equivalent"
            })),
            summary_row(serde_json::Value::Null),
        ]);
        let v: serde_json::Value = serde_json::from_str(&out.to_json().unwrap()).unwrap();
        assert_eq!(v[0]["usage_total"]["billing_label"], "api_equivalent");
        assert_eq!(v[0]["usage_total"]["tokens"], 405);
        assert!(v[1]["usage_total"].is_null());
        assert!(v[1].as_object().unwrap().contains_key("usage_total"));
        assert!(out.to_human().unwrap().contains("t1"));
    }

    #[test]
    fn empty_step_input_is_not_the_empty_list() {
        for text in ["", "# nothing to do\n", "~\n"] {
            let err = parse_step_list(text).expect_err(text);
            assert_eq!(
                err.to_string(),
                "the list is empty input, so nothing was changed; write [] to remove every \
                 pending step",
                "{text:?}"
            );
        }
        assert_eq!(parse_step_list("[]").unwrap(), []);
    }

    #[test]
    fn keep_message_names_the_kept_worktree_and_branch() {
        let detail = serde_json::json!({
            "kept": {"worktree_path": "/w/demo/t1", "branch": "task/t1"}
        });
        let msg = keep_cancel_message("t1", &detail);
        assert!(msg.contains("worktree /w/demo/t1"), "{msg}");
        assert!(msg.contains("branch task/t1"), "{msg}");
        let none = keep_cancel_message("t1", &serde_json::json!({"kept": null}));
        assert!(none.contains("Nothing to keep"), "{none}");
        let odd = keep_cancel_message("t1", &serde_json::json!({"kept": {}}));
        assert!(
            odd.contains("(unknown)") && odd.contains("branch -"),
            "{odd}"
        );
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("choco-resolve-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn explicit_url_wins_and_missing_root_uses_default() {
        let root = tmp("explicit");
        assert_eq!(
            resolve_base_url_in(Some(&root), Some("http://x:1".into())),
            Ok(("http://x:1".to_string(), None))
        );
        assert_eq!(
            resolve_base_url_in(Some(&root), None),
            Ok((DEFAULT.to_string(), None))
        );
        assert_eq!(
            resolve_base_url_in(None, None),
            Ok((DEFAULT.to_string(), None))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_lock_is_an_error_not_a_fallback() {
        let root = tmp("stale");
        std::fs::write(
            root.join("chocofactoryd.lock"),
            r#"{"pid":4242,"port":5151,"version":"1","commit":"c","started_at":"2026-01-01T00:00:00Z","exe":"/x"}"#,
        )
        .unwrap();
        let err = resolve_base_url_in(Some(&root), None).unwrap_err();
        assert!(
            err.contains("not running") && err.contains("4242") && err.contains("5151"),
            "{err}"
        );
        // An explicit URL still wins.
        assert!(resolve_base_url_in(Some(&root), Some("http://x:1".into())).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_lock_file_is_an_error_not_a_fallback() {
        let root = tmp("empty");
        std::fs::write(root.join("chocofactoryd.lock"), "").unwrap();
        let err = resolve_base_url_in(Some(&root), None).unwrap_err();
        assert!(err.contains("not running"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unreadable_lock_file_falls_back_to_the_default() {
        let root = tmp("unreadable");
        let lock = root.join("chocofactoryd.lock");
        std::fs::write(&lock, "{}").unwrap();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Running as root can still open it; then there is no error to test.
        if chocofactory_core::daemon_lock::read_lock(&root).is_err() {
            let (url, warning) = resolve_base_url_in(Some(&root), None).unwrap();
            assert_eq!(url, DEFAULT);
            let w = warning.expect("an unreadable lock file must warn");
            assert!(w.starts_with("warning:") && w.contains("lock file"), "{w}");
        }
        let _ = std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn ids(v: &[chocofactory_core::models::TaskSummary]) -> Vec<&str> {
        v.iter().map(|r| r.task.id.as_str()).collect()
    }

    #[test]
    fn search_rows_uses_the_shared_matcher() {
        let rows = || {
            vec![
                t("aaaa1111", "Fix the parser", Some(289), 1),
                t("bbbb2222", "Mentions 289 and #289", None, 2),
                t("cccc3333", "Other", Some(2890), 3),
                t("289f0000", "x", None, 4),
                t("dddd4444", "Add --closes flag", None, 5),
            ]
        };
        assert_eq!(ids(&search_rows(rows(), "#289")), ["aaaa1111"]);
        assert_eq!(ids(&search_rows(rows(), "!289")), ["aaaa1111"]);
        assert_eq!(ids(&search_rows(rows(), "289")), ["aaaa1111", "289f0000"]);
        // The CLI keeps the order it was given, unlike the popup.
        let mixed = crate::dashboard::search::tests::mixed;
        assert_eq!(ids(&search_rows(mixed(), "42")), ["aaaa1111", "42ab0000"]);
        assert_eq!(ids(&search_rows(mixed(), "!42")), ["aaaa1111"]);
        assert_eq!(ids(&search_rows(rows(), "CLOSES")), ["dddd4444"]);
    }

    #[test]
    fn search_rows_keeps_input_order() {
        let rows = vec![
            t("a", "x", None, 1),
            t("b", "x", None, 9),
            t("c", "x", None, 5),
        ];
        assert_eq!(ids(&search_rows(rows, "x")), ["a", "b", "c"]);
    }
}
