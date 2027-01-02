//! `choco` argument parsing (P1-10, design §6.2). Pure `clap` derive
//! definitions — no I/O, no HTTP. `--workflow`/`--status` are plain
//! `String`s rather than fixed enums: workflow definitions (§2.2) and task
//! status (`chocofactory_core::models::Task::status`) are both free-form,
//! driven by data on disk/in the DB, not fixed by this crate.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};

/// A `--interval`/`--timeout` value: parsed with the same
/// `chocofactory_core::duration::parse_duration` the workflow YAML uses,
/// with the spelling as typed kept for messages.
#[derive(Clone, Debug)]
pub struct DurationArg {
    pub raw: String,
    pub duration: Duration,
}

fn parse_duration_arg(s: &str) -> Result<DurationArg, String> {
    chocofactory_core::duration::parse_duration(s)
        .map(|duration| DurationArg {
            raw: s.to_string(),
            duration,
        })
        .map_err(|_| {
            format!("'{s}' is not a duration — use <integer><s|m|h>, non-zero (e.g. 5s, 5m, 1h)")
        })
}

/// What `task status --until` waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Until {
    /// The task's `status` equals this (`closed`, `cancelled`, `stuck`,
    /// `paused`).
    Status(String),
    /// The task has entered this stage (`stage:<name>`).
    Stage(String),
    /// The task needs the user: open at a `human_gate` stage, or paused,
    /// stuck, cancelled or closed.
    Attention,
}

impl FromStr for Until {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "attention" => Ok(Until::Attention),
            "closed" | "cancelled" | "stuck" | "paused" => Ok(Until::Status(s.to_string())),
            _ => match s.strip_prefix("stage:") {
                Some(name) if !name.is_empty() => Ok(Until::Stage(name.to_string())),
                _ => Err(format!(
                    "'{s}' is not a valid target — use attention, closed, cancelled, stuck, paused or stage:<name>"
                )),
            },
        }
    }
}

impl fmt::Display for Until {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Until::Status(s) => write!(f, "{s}"),
            Until::Stage(s) => write!(f, "stage:{s}"),
            Until::Attention => write!(f, "attention"),
        }
    }
}

#[derive(Parser)]
#[command(
    name = "choco",
    about = "HTTP client for chocofactoryd",
    version = chocofactory_core::version::long_version()
)]
pub struct Cli {
    /// Base URL of a running `chocofactoryd`. Also read from `CHOCO_BASE_URL`.
    /// Defaults to the running daemon's port from its lock file, else
    /// `http://127.0.0.1:4141`. Ignored by `server` commands.
    #[arg(long, env = "CHOCO_BASE_URL")]
    pub base_url: Option<String>,

    /// Print machine-readable output instead of a human-readable summary:
    /// one JSON value per command, or one JSON object per line for
    /// `task status --until/--live`. `task cancel` prints nothing at all;
    /// `server start|stop|restart` and `update` (without
    /// `--check`) print nothing on stdout, and their messages go to stderr.
    /// `update --check` prints `{"current","latest","update_available"}`. `choco` is meant to
    /// be both human-scriptable and agent-callable (design Q12) — this is
    /// the machine-facing half.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

/// `large_enum_variant`: the task variants carry every `--role-*` flag list,
/// making them much wider than `Project`'s. Boxing to even them out would buy
/// nothing — exactly one of these is built, once, from `argv` at startup, and
/// then matched on and dropped. The indirection would cost a heap allocation
/// and fight `clap`'s derive for no measurable gain.
#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// Task create/status/send/cancel/list/events.
    #[command(subcommand)]
    Task(TaskCmd),
    /// Project create/list.
    #[command(subcommand)]
    Project(ProjectCmd),
    /// Plans: ordered steps for independent agents that choco opens in terminal tabs
    #[command(subcommand)]
    Plan(PlanCmd),
    /// Start, stop, restart or inspect the chocofactoryd daemon.
    #[command(subcommand)]
    Server(ServerCmd),
    /// Interactive terminal dashboard of every task: what needs you, what is
    /// running, what is stuck and what just finished. Needs a terminal.
    #[command(alias = "dash")]
    Dashboard(DashboardArgs),
    /// Update choco and chocofactoryd to the latest release (only for copies
    /// installed by install.sh). Refuses, exit 3, while a task's agent turn or
    /// shell step is running unless `--force`. A turn only waiting for an agent
    /// slot is not running: it never blocks, and starts in its place after the
    /// restart. Exit codes: 0 updated or up to date; 1 error or not updatable;
    /// 3 refused because work is in flight. Plan launches are not counted as
    /// in-flight work, so this command does not refuse for one.
    Update {
        /// Only report whether an update is available.
        #[arg(long)]
        check: bool,
        /// Install this version instead of the latest.
        #[arg(long)]
        version: Option<String>,
        /// Update even when already on that version or work is in flight
        /// (that work is marked stuck; `choco task retry` continues it).
        #[arg(long)]
        force: bool,
    },
    /// Serves the `report_outcome` MCP tool over stdio (issue #73), and
    /// `get_context` when launched with a task binding (#369): a stage's
    /// agent turn calls the first to state its outcome explicitly instead
    /// of leaving the engine to infer one from prose, and the second to read
    /// one recorded fact about its own task. `chocofactoryd` spawns this
    /// itself via `--mcp-config` as part of every agent turn; it isn't
    /// meant to be run by hand, hence hidden from `--help`.
    #[command(hide = true)]
    McpServe(McpServeArgs),
}

/// `choco dashboard` (#164).
#[derive(Args, Debug)]
pub struct DashboardArgs {
    /// Show only this project (name or id).
    #[arg(long)]
    pub project: Option<String>,
    /// How often to poll the daemon.
    #[arg(long, value_parser = parse_duration_arg, default_value = "2s")]
    pub interval: DurationArg,
    /// How many recently closed or cancelled tasks to show.
    #[arg(long, default_value_t = 10)]
    pub closed: usize,
}

/// `choco server ...`: manages the local daemon through its lock file.
#[derive(Subcommand)]
pub enum ServerCmd {
    /// Start chocofactoryd in the background (its own session) and wait
    /// until it answers. Logs go to ~/.config/chocofactory/logs/chocofactoryd.log.
    /// Does nothing if it is already running. Running tasks are unaffected.
    /// Exit codes: 0 started or already running; 1 error.
    Start {
        /// Port to listen on (0 picks a free one). Default: the daemon's own.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Stop chocofactoryd gracefully (SIGTERM). Refuses, exit 3, while a task's
    /// agent turn or shell step is running, since stopping marks those tasks
    /// stuck (`choco task retry` continues them); `--force` stops anyway. Tasks
    /// waiting on a poll or a human are not affected, nor are turns waiting
    /// for an agent slot: they start in order after the restart.
    /// Exit codes: 0 stopped or not running; 1 error; 3 refused.
    /// Plan launches are not counted as in-flight work, so this command does
    /// not refuse for one.
    Stop {
        /// Stop even if work is in flight; that work is marked stuck.
        #[arg(long)]
        force: bool,
    },
    /// Stop (as `stop`) then start chocofactoryd, keeping its port unless
    /// `--port` is given. Starts it if it was not running.
    /// Exit codes: 0 ok; 1 error, or the old daemon had to be killed (a new
    /// one is started only if the old one's lock was released); 3 refused because work is in flight.
    /// Plan launches are not counted as in-flight work, so this command does
    /// not refuse for one.
    Restart {
        /// Stop even if work is in flight; that work is marked stuck.
        #[arg(long)]
        force: bool,
        /// Port for the new daemon. Default: the old daemon's port.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Show whether chocofactoryd is running, its version, open tasks and
    /// in-flight work. Exit codes: 0 running; 1 holds the lock but does not
    /// answer; 3 not running. Plan launches are not counted in the in-flight
    /// work it lists.
    Status,
}

/// `choco plan …`: stored plans. A plan ID is always given in full.
#[derive(Subcommand)]
pub enum PlanCmd {
    /// Store a new plan. This command does not launch its planner
    Start(PlanStartArgs),
    /// List a project's plans
    List {
        /// Project name or id.
        #[arg(long)]
        project: String,
    },
    /// Show one plan. A saved tab address does not show that an agent is running there
    Status { id: String },
    /// List a project's plan roles and the CLIs each one can run on
    Roles {
        /// Project name or id.
        #[arg(long)]
        project: String,
    },
    /// How Claude Code and omp are started on this computer for a plan's agents
    #[command(subcommand)]
    Launchers(LaunchersCmd),
    /// Replace the steps that have not started with the YAML list in --file (- reads stdin)
    Apply {
        id: String,
        /// The plan's revision, as `plan status` shows it.
        #[arg(long)]
        revision: i64,
        /// The complete ordered list of the steps that have not started.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
    /// Report that a step's work is finished
    Done {
        id: String,
        // Steps stored before the current ID rule may start with a hyphen.
        #[arg(allow_hyphen_values = true)]
        step: String,
        /// The session ID the step's agent was given.
        #[arg(long, value_name = "UUID")]
        session: String,
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        result: String,
    },
    /// Report that a step cannot go on
    Block {
        id: String,
        #[arg(allow_hyphen_values = true)]
        step: String,
        /// The session ID the step's agent was given.
        #[arg(long, value_name = "UUID")]
        session: String,
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        reason: String,
    },
    /// Record a step's ticket, pull request or ready mark. It does not finish the step
    #[command(group(
        clap::ArgGroup::new("report")
            .args(["pr", "ready", "ticket"])
            .required(true)
            .multiple(true)
    ))]
    Progress {
        id: String,
        #[arg(allow_hyphen_values = true)]
        step: String,
        /// The session ID the step's agent was given.
        #[arg(long, value_name = "UUID")]
        session: String,
        /// The step's pull request, an https URL.
        #[arg(long, value_name = "URL")]
        pr: Option<String>,
        /// Whether only the merge is left.
        #[arg(long)]
        ready: Option<YesNo>,
        /// The step's ticket, an https URL.
        #[arg(long, value_name = "URL")]
        ticket: Option<String>,
    },
    /// Stop choco from launching further steps on its own. `reopen` and `retry` still work
    Pause { id: String },
    /// Let choco start steps again
    Resume { id: String },
    /// Cancel a plan. Its terminal tabs and any tasks it created are left as they are
    Cancel { id: String },
    /// Open a new tab on a lost agent's saved conversation
    Reopen {
        id: String,
        /// A step ID, `@planner` or `@follower`.
        target: String,
    },
    /// Start a fresh agent for a blocked step. Before you run it, check what the earlier agent already changed.
    #[command(verbatim_doc_comment)]
    Retry {
        id: String,
        /// A step ID, `@planner` or `@follower`.
        target: String,
    },
}

/// The value of `plan progress --ready`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum YesNo {
    Yes,
    No,
}

/// `choco plan launchers …`: the start commands, in this computer's config
/// folder.
#[derive(Subcommand)]
pub enum LaunchersCmd {
    /// Show both start commands
    Get,
    /// Save a start command. An empty one goes back to the bare CLI name
    Set {
        /// What starts Claude Code, quoted as one argument. No shell runs it.
        #[arg(long, value_name = "COMMAND", required_unless_present = "omp")]
        claude: Option<String>,
        /// What starts omp, quoted as one argument. No shell runs it.
        #[arg(long, value_name = "COMMAND")]
        omp: Option<String>,
    },
}

#[derive(Args)]
pub struct PlanStartArgs {
    /// Project name or id the plan belongs to.
    #[arg(long)]
    pub project: String,
    /// The herdr space the plan's tabs open in, by id or name.
    #[arg(long)]
    pub space: String,
    #[arg(long)]
    pub title: String,
    /// The request the planner works from.
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
    pub prompt: String,
    /// A ticket link to keep with the plan.
    #[arg(long, value_name = "LINK")]
    pub ticket: Option<String>,
    /// The planner's role. Default: the plan configuration's `planner_role`.
    #[arg(long)]
    pub role: Option<String>,
    /// The planner's CLI, `claude` or `omp`. Default: the role's.
    #[arg(long)]
    pub cli: Option<String>,
}

#[derive(Args)]
pub struct McpServeArgs {
    /// One of the current stage's `on:` edge names; repeat for each one.
    /// Determines both the tool's `outcome` schema (an `enum` of exactly
    /// these values) and whether a report routes the workflow at all —
    /// omitted entirely means the stage has no edges to route on, so
    /// `outcome` is left free-form and purely informational.
    ///
    /// A repeatable flag rather than one comma-joined value (review, #75):
    /// an `on:` edge name is an arbitrary YAML string key and could itself
    /// contain a comma, which a `value_delimiter` would misparse on both
    /// ends of the round trip.
    ///
    /// `allow_hyphen_values` (review, #75 round 2): an edge name starting
    /// with `-` (e.g. `-needs-work`) would otherwise make clap treat it as
    /// an unrecognised flag rather than this one's value, failing the whole
    /// subcommand — which would silently degrade every turn on that stage to
    /// the text-fallback path, recreating #73's original bug through a new
    /// door.
    #[arg(long = "outcome", allow_hyphen_values = true)]
    pub outcomes: Vec<String>,

    /// A section the stage requires this turn's report to carry; repeat for
    /// each one (issue #95). Comes from the stage's `report_sections:`.
    /// Omitted entirely — every stage that hasn't opted in — means a report
    /// is only checked for its `outcome`, exactly as before.
    ///
    /// Repeatable and `allow_hyphen_values` for the same two reasons
    /// `--outcome` is: a section name is free text from a YAML list, so no
    /// delimiter can round-trip it, and one starting with `-` would
    /// otherwise fail the whole subcommand and take the tool down with it.
    #[arg(long = "require-section", allow_hyphen_values = true)]
    pub required_sections: Vec<String>,

    /// `NAME=VALUE`: an environment variable the daemon put in the role's
    /// `claude_settings` `env`. The server checks, once at startup, that it
    /// holds exactly this value; if not, Claude Code did not apply the
    /// settings and the server offers no `report_outcome`. Passed as an
    /// argument, never through the server's own environment, so the check
    /// can only pass when Claude Code applied the settings.
    #[arg(long = "claude-settings-sentinel", allow_hyphen_values = true)]
    pub claude_settings_sentinel: Option<String>,

    /// The task `get_context` reads (#369). The daemon fixes the whole
    /// `--context-*` binding at launch; there is no environment, lock-file
    /// or default-port fallback. Giving any one binding flag requires all
    /// of: this, `--context-session-id`, `--context-base-url` and exactly
    /// one of `--context-anchor-id` or `--context-no-anchor`. With none of
    /// them the server offers `report_outcome` only and needs no daemon.
    #[arg(long = "context-task-id")]
    pub context_task_id: Option<String>,

    /// The session this launch created or resumed. Launch metadata; never
    /// sent as a lookup selector.
    #[arg(long = "context-session-id")]
    pub context_session_id: Option<String>,

    /// The running daemon's address, e.g. `http://127.0.0.1:4141`: an
    /// absolute http(s) URL, as `chocofactoryd` actually bound it.
    #[arg(long = "context-base-url")]
    pub context_base_url: Option<String>,

    /// The newest stage result recorded when the turn launched: the point
    /// in history `get_context` may read back from.
    #[arg(long = "context-anchor-id", conflicts_with = "context_no_anchor")]
    pub context_anchor_id: Option<String>,

    /// The turn launched before any stage result existed. `get_context`
    /// then answers task questions only and reports stage results as
    /// unavailable; it never reads results recorded later.
    #[arg(long = "context-no-anchor")]
    pub context_no_anchor: bool,
}

#[derive(Subcommand)]
pub enum TaskCmd {
    /// Create a task under a project, starting the named workflow.
    Create(TaskCreateArgs),
    /// Show a task, its stage and history; optionally watch or wait for it.
    ///
    /// With --live or --until the command keeps polling and its exit code
    /// says how the watch ended:
    ///
    ///   0  the awaited target was reached (with --live alone: the task closed)
    ///   1  an error (unknown task, API error, daemon unreachable)
    ///   2  a usage error
    ///   3  the task became stuck, and stuck was not the target
    ///   4  the task was cancelled, and cancelled was not the target
    ///   5  --timeout elapsed first
    ///   6  the task closed without reaching the target
    ///   7  the task paused, and paused was not the target
    ///
    /// With --until attention the codes mean: 0 the task is open at a
    /// human_gate stage or paused (stderr names it); 3 stuck; 4 cancelled;
    /// 6 closed. A pausing task never ends a watch; --live alone keeps
    /// watching through a pause.
    ///
    /// --live alone does not stop at stuck (a human may retry it).
    #[command(verbatim_doc_comment)]
    #[command(group(ArgGroup::new("watching").args(["live", "until"]).multiple(true)))]
    Status {
        /// Task id: the full id, or a unique prefix of at least 8 characters
        /// (case-sensitive; an ambiguous prefix lists its matches and does nothing).
        id: String,
        /// Keep the view current until the task closes or is cancelled.
        /// On a terminal the view is redrawn every poll; piped, one line is
        /// printed per change; with --json, one JSON object per change.
        #[arg(long)]
        live: bool,
        /// Block until the task reaches TARGET, then exit 0: `closed`,
        /// `cancelled`, `stuck`, `paused`, `stage:<name>`, or `attention`
        /// (the task needs you: open at a human_gate stage, or paused,
        /// stuck, cancelled or closed; looks at the current state only).
        /// Implies watching.
        #[arg(long, value_name = "TARGET")]
        until: Option<Until>,
        /// Poll cadence, `<integer><s|m|h>`. Needs --live or --until.
        #[arg(long, value_parser = parse_duration_arg, default_value = "2s", requires = "watching")]
        interval: DurationArg,
        /// Give up after this long and exit 5. Needs --live or --until.
        #[arg(long, value_parser = parse_duration_arg, requires = "watching")]
        timeout: Option<DurationArg>,
    },
    /// Send an unfinished task a message: it is kept as standing context that
    /// every later agent turn is launched with.
    ///
    /// At a human gate (unless the task is stuck) it is also the gate's
    /// answer, so the gate's verdict markers apply. At the chat stage of an
    /// open task it is also relayed into the chat session, when there is one
    /// that can take it. Anywhere else — an agent, shell, poll or parallel
    /// stage, a queued turn, a pausing, paused or stuck task — it is only
    /// recorded: nothing is started, resumed, retried or interrupted, and a
    /// turn already running doesn't see it. A closed or cancelled task
    /// refuses it. No answer is proof a model read the message.
    Send {
        /// Task id: the full id, or a unique prefix of at least 8 characters
        /// (case-sensitive; an ambiguous prefix lists its matches and does nothing).
        id: String,
        #[arg(long)]
        text: String,
    },
    /// Stop a task: kills its agent subprocess, marks it cancelled, and
    /// removes its worktree and its local branch, pushed or not.
    ///
    /// Ends the task's work, not its record — its events and the stage it
    /// stopped in stay readable via `choco task status`/`events`. Cannot be
    /// undone: a cancelled task accepts no further messages. The branch tip
    /// is recorded on the task's timeline before the branch is deleted.
    Cancel {
        /// Task id: the full id, or a unique prefix of at least 8 characters
        /// (case-sensitive; an ambiguous prefix lists its matches and does nothing).
        id: String,
        /// Keep both the worktree and the branch and hand them to a person.
        /// Anything re-entering the task later would collide with them.
        #[arg(long)]
        keep: bool,
    },
    /// Re-run a stuck task's current stage (X-4, issue #61), or watch again.
    ///
    /// On a `stuck` task: reopens it and re-enters whatever stage it stopped
    /// in — not a replay of the outcome that got it stuck, since the daemon
    /// never persisted one. See `choco task status` for the reason.
    ///
    /// On an `open` task waiting at a gate because a watcher (the PR review
    /// watch, CI polling) timed out: goes back to that watcher with its
    /// schedule starting over. No agent lap is spent, and `--resume` and
    /// `--fresh` do not apply. Any other open task cannot be retried, including
    /// one whose turn is waiting for an agent slot.
    ///
    /// When the stage's last agent turn was cut off from outside — a usage
    /// limit, or the daemon closing an idle session — the retry continues
    /// that session instead of starting a new one over a working tree full
    /// of work it knows nothing about (#92). Anything the agent itself did
    /// wrong starts fresh.
    Retry {
        /// Task id: the full id, or a unique prefix of at least 8 characters
        /// (case-sensitive; an ambiguous prefix lists its matches and does nothing).
        id: String,
        /// Resume the interrupted session, and fail if it cannot be resumed
        /// rather than quietly starting a fresh one.
        #[arg(long, conflicts_with = "fresh")]
        resume: bool,
        /// Start a fresh session even if the interrupted one could be
        /// resumed — the way out of a turn that keeps failing on resume.
        #[arg(long)]
        fresh: bool,
    },
    /// Hold a running task: its polls and watchers stop, nothing new starts.
    ///
    /// Without --now, an agent turn or shell command that is already running
    /// finishes and its result is applied; the next stage is entered but not
    /// started. The task is `pausing` until that work ends, then `paused`.
    /// With --now, running agent turns are stopped (`choco task resume`
    /// continues the same session where it can) and shell commands are
    /// killed (resume runs them again). `choco task resume` undoes either.
    Pause {
        /// Task id: the full id, or a unique prefix of at least 8 characters
        /// (case-sensitive; an ambiguous prefix lists its matches and does nothing).
        id: String,
        /// Also stop running agent turns and kill running shell commands.
        #[arg(long)]
        now: bool,
    },
    /// Continue a pausing or paused task: starts what was held.
    ///
    /// A poll or watcher goes on with the time it had left. A queued turn
    /// keeps its place in line. An agent turn stopped by `pause --now` picks
    /// up its session where it can.
    Resume {
        /// Task id: the full id, or a unique prefix of at least 8 characters
        /// (case-sensitive; an ambiguous prefix lists its matches and does nothing).
        id: String,
    },
    /// List tasks, optionally filtered by project, status and/or a search.
    List {
        /// Project name or id to filter by.
        #[arg(long)]
        project: Option<String>,
        /// Status to filter by — free-form (driven by workflow
        /// definitions), but the daemon itself writes one of `open`,
        /// `closed`, `cancelled`, or `stuck`.
        #[arg(long)]
        status: Option<String>,
        /// Keep only tasks matching TEXT: `#289` or `!289` is review number
        /// 289 exactly; digits match that review number or an id prefix; other
        /// text matches a title substring or id prefix (any case). Combines
        /// with --project/--status.
        #[arg(long, value_name = "TEXT", value_parser = parse_search_text)]
        search: Option<String>,
    },
    /// Change a task's per-role config after creation (design §5.5).
    ///
    /// Merges into the task's existing config, so overriding one role leaves
    /// the task-wide `--repo` and every other role untouched. Takes effect on
    /// the task's next turn — a session already running keeps the config it
    /// started with.
    Reconfigure {
        /// Task id: the full id, or a unique prefix of at least 8 characters
        /// (case-sensitive; an ambiguous prefix lists its matches and does nothing).
        id: String,
        #[command(flatten)]
        roles: RoleOverrideArgs,
    },
    /// Show a task's recorded events (the agent conversation and tool calls).
    Events {
        /// Task id: the full id, or a unique prefix of at least 8 characters
        /// (case-sensitive; an ambiguous prefix lists its matches and does nothing).
        id: String,
        /// Maximum events to return. The daemon caps this at 500.
        #[arg(long)]
        limit: Option<usize>,
        /// Continue from a previous page: pass the `next_token` field of
        /// `--json` output, or the token in the "More events available" hint.
        #[arg(long, value_name = "NEXT_TOKEN")]
        after: Option<String>,
    },
}

impl TaskCmd {
    /// The task id argument of the commands that act on one existing task;
    /// `None` for `create` and `list`. Pure: it does no I/O, so `main` can
    /// resolve a short id into it in one place before anything is dispatched.
    pub fn id_mut(&mut self) -> Option<&mut String> {
        match self {
            TaskCmd::Status { id, .. }
            | TaskCmd::Send { id, .. }
            | TaskCmd::Cancel { id, .. }
            | TaskCmd::Retry { id, .. }
            | TaskCmd::Pause { id, .. }
            | TaskCmd::Resume { id }
            | TaskCmd::Reconfigure { id, .. }
            | TaskCmd::Events { id, .. } => Some(id),
            TaskCmd::Create(_) | TaskCmd::List { .. } => None,
        }
    }
}

#[derive(Args)]
pub struct TaskCreateArgs {
    /// Project name or id this task belongs to. A name is resolved against
    /// `project list`, and is rejected if it matches more than one project.
    #[arg(long)]
    pub project: String,
    /// A workflow name, or a path to a workflow `.yaml` file. A name resolves
    /// to `<folder>/.chocofactory/workflows/<name>.yaml` in the project's
    /// folder when that file exists, else to the built-in of that name;
    /// `--repo` does not change this. For a path (anything containing `/` or
    /// ending in `.yaml` or `.yml`), `choco` resolves it to an absolute path
    /// and the daemon reads the file, so the daemon must be able to read it;
    /// its prompts and scripts resolve next to it.
    #[arg(long)]
    pub workflow: String,
    #[arg(long)]
    pub title: String,
    /// The task's initial message.
    #[arg(long)]
    pub prompt: String,
    /// The task's directory: `config.cwd`, sent as written. Defaults to the
    /// project's folder when no task cwd is supplied. A task without a
    /// worktree runs in it. A worktree task forks from it, so it must be an
    /// absolute path to a Git repository; the task then runs in its own
    /// linked worktree, not in this directory.
    #[arg(long)]
    pub repo: Option<String>,
    /// Commit to fork the task's worktree from: a `<remote>/<branch>`
    /// (fetched first), or any local branch, tag, SHA or `HEAD`. Default: the
    /// remote's default branch, freshly fetched, or HEAD when the repo has no
    /// remote. Only for a workflow that creates a worktree. A local branch
    /// literally named `origin/x` is shadowed by the remote form.
    #[arg(long)]
    pub base: Option<String>,
    /// An issue the task's pull request closes. Repeat for several. Without
    /// it the PR closes nothing; a `#N` in the title only links.
    #[arg(long = "closes", value_name = "ISSUE", value_parser = parse_issue_number)]
    pub closes: Vec<u64>,
    #[command(flatten)]
    pub roles: RoleOverrideArgs,
}

/// Parses one `--closes` value. An issue number is `^[1-9][0-9]*$`: checked
/// on the text first, because `u64::from_str` takes `+5` and `012` would
/// silently become 12.
fn parse_issue_number(value: &str) -> Result<u64, String> {
    if value == "0" {
        return Err("closes has 0; issue numbers start at 1".to_string());
    }
    if let Some(digits) = value.strip_prefix('#') {
        return Err(format!(
            "'{value}' is not an issue number: write {digits}, not {value}"
        ));
    }
    let well_formed = value.starts_with(|c: char| ('1'..='9').contains(&c))
        && value.bytes().all(|b| b.is_ascii_digit());
    well_formed
        .then(|| value.parse::<u64>().ok())
        .flatten()
        .ok_or_else(|| {
            format!("'{value}' is not an issue number (a positive whole number such as 12)")
        })
}

/// Per-role task-level config overrides (design §5.5, Q8) — shared by
/// `task create` and `task reconfigure` via `#[command(flatten)]` so the two
/// commands can't drift apart.
///
/// Every flag is `ROLE=VALUE` and repeatable, because a workflow can declare
/// several roles (`coder`/`reviewer`) and each is configured independently.
/// That's also why there's no bare `--model`: with more than one role it
/// would be ambiguous which one it meant.
#[derive(Args, Default)]
pub struct RoleOverrideArgs {
    /// Override a role's CLI, as `ROLE=CLI` (repeatable, e.g.
    /// `--role-cli coder=claude`). Sets `config.roles.<ROLE>.cli`.
    #[arg(long = "role-cli", value_name = "ROLE=CLI")]
    pub role_cli: Vec<String>,
    /// Override a role's model, as `ROLE=MODEL` (repeatable, e.g.
    /// `--role-model coder=opus --role-model reviewer=sonnet`). Sets
    /// `config.roles.<ROLE>.model`.
    #[arg(long = "role-model", value_name = "ROLE=MODEL")]
    pub role_model: Vec<String>,
    /// Override a role's system prompt with literal text, as `ROLE=TEXT`
    /// (repeatable). Sets `config.roles.<ROLE>.system_prompt`.
    #[arg(long = "role-system-prompt", value_name = "ROLE=TEXT")]
    pub role_system_prompt: Vec<String>,
    /// Override a role's system prompt with a file's contents, as
    /// `ROLE=PATH` (repeatable). `choco` reads `PATH` itself and sends the
    /// text, so the daemon is never asked to read a path from task config.
    #[arg(long = "role-system-prompt-file", value_name = "ROLE=PATH")]
    pub role_system_prompt_file: Vec<String>,
    /// Raw task-level config JSON object, applied *before* the typed
    /// `--role-*` flags above (which win per field). The escape hatch for
    /// agent callers and for any field the typed flags don't cover.
    #[arg(long, value_name = "JSON")]
    pub config: Option<String>,
}

impl RoleOverrideArgs {
    /// True when the user supplied nothing at all — lets `task reconfigure`
    /// reject an empty patch instead of issuing a no-op request.
    pub fn is_empty(&self) -> bool {
        self.role_cli.is_empty()
            && self.role_model.is_empty()
            && self.role_system_prompt.is_empty()
            && self.role_system_prompt_file.is_empty()
            && self.config.is_none()
    }
}

#[derive(Subcommand)]
pub enum ProjectCmd {
    /// Create a project.
    Create {
        /// Project name.
        name: String,
        /// The project's folder, which its tasks default `--repo` to. It
        /// need not be a Git repository. Resolved to an absolute path
        /// client-side (a relative path, including `.`, works); a path that
        /// doesn't exist or isn't a directory fails before any request
        /// reaches the daemon.
        #[arg(long, alias = "repo")]
        folder: Option<String>,
        /// The project's own cap on agent turns running at once. A project
        /// with a cap is its own pool: its turns neither use nor wait for the
        /// server's slots. `0` means no cap of its own.
        #[arg(long, value_name = "N")]
        max_agents: Option<u32>,
    },
    /// Change a project's name, folder and/or agent cap.
    Update {
        /// Project name or id.
        project: String,
        /// New name.
        #[arg(long)]
        name: Option<String>,
        /// New project folder, resolved to an absolute path client-side like
        /// `project create --folder`. Conflicts with `--no-folder`.
        #[arg(long, alias = "repo", conflicts_with = "no_folder")]
        folder: Option<String>,
        /// Clears the project's folder. Conflicts with `--folder`.
        #[arg(long, alias = "no-repo", conflicts_with = "folder")]
        no_folder: bool,
        /// The project's own cap on agent turns running at once; `0` removes
        /// it, so the project shares the server's cap again. Applies to the
        /// next start decision, with no restart.
        #[arg(long, value_name = "N")]
        max_agents: Option<u32>,
    },
    /// List all projects.
    List,
    /// Seed this project's folder with the built-in workflows and their
    /// prompt files, under `<folder>/.chocofactory/workflows/` (issue #88).
    ///
    /// Never overwrites an existing file. Copies the built-ins in this
    /// version of chocofactoryd as a starting point (an eject); later
    /// upgrades don't change the copies.
    /// If the project folder is a Git repository, commit the seeded directory
    /// to share it with the team. From the project folder, run
    /// `git add .chocofactory/ && git commit`.
    InitWorkflows {
        /// Project name or id.
        project: String,
    },
}

/// Refuses blank `--search` text, which would otherwise list every task.
fn parse_search_text(s: &str) -> Result<String, String> {
    if s.trim().is_empty() {
        Err("--search needs non-blank text".to_string())
    } else {
        Ok(s.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_help_says_after_takes_next_token() {
        let err = Cli::try_parse_from(["choco", "task", "events", "--help"])
            .err()
            .expect("--help is reported as an error");
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = err.to_string();
        assert!(text.contains("--after <NEXT_TOKEN>"), "{text}");
        assert!(text.contains("next_token"), "{text}");
    }

    /// Setting and clearing the project folder at once is a usage error,
    /// under the public spellings and the hidden old ones.
    #[test]
    fn project_update_refuses_setting_and_clearing_the_folder_at_once() {
        for (set, clear) in [("--folder", "--no-folder"), ("--repo", "--no-repo")] {
            let argv = ["choco", "project", "update", "p", set, "/x", clear];
            let parsed = Cli::try_parse_from(argv)
                .map(|_| ())
                .map_err(|err| err.kind());
            assert_eq!(
                parsed,
                Err(clap::error::ErrorKind::ArgumentConflict),
                "{set} with {clear}"
            );
        }
    }

    #[test]
    fn version_flags_display_version() {
        for flag in ["--version", "-V"] {
            let err = Cli::try_parse_from(["choco", flag])
                .err()
                .expect("should not parse");
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion, "{flag}");
        }
    }

    #[test]
    fn update_version_arg_is_not_the_top_level_flag() {
        let cli = Cli::try_parse_from(["choco", "update", "--version", "0.2.0"]).unwrap();
        match cli.command {
            Command::Update { version, .. } => assert_eq!(version, Some("0.2.0".to_string())),
            _ => panic!("expected Command::Update"),
        }
    }

    #[test]
    fn task_create_base_is_its_own_flag_next_to_the_global_base_url() {
        let argv = [
            "choco",
            "--base-url",
            "http://x:1",
            "task",
            "create",
            "--project",
            "p",
            "--workflow",
            "w",
            "--title",
            "t",
            "--prompt",
            "x",
        ];
        let without = Cli::try_parse_from(argv).unwrap();
        let Command::Task(TaskCmd::Create(args)) = without.command else {
            panic!("expected task create");
        };
        assert_eq!(args.base, None);

        let mut with = argv.to_vec();
        with.extend(["--base", "origin/main"]);
        let cli = Cli::try_parse_from(with).unwrap();
        assert_eq!(cli.base_url.as_deref(), Some("http://x:1"));
        let Command::Task(TaskCmd::Create(args)) = cli.command else {
            panic!("expected task create");
        };
        assert_eq!(args.base.as_deref(), Some("origin/main"));
    }

    fn create_argv<'a>(extra: &[&'a str]) -> Vec<&'a str> {
        let mut argv = vec![
            "choco",
            "task",
            "create",
            "--project",
            "p",
            "--workflow",
            "w",
            "--title",
            "t",
            "--prompt",
            "x",
        ];
        argv.extend(extra);
        argv
    }

    #[test]
    fn closes_repeats_in_order_and_defaults_to_none() {
        let Command::Task(TaskCmd::Create(args)) =
            Cli::try_parse_from(create_argv(&["--closes", "152", "--closes", "126"]))
                .unwrap()
                .command
        else {
            panic!("expected task create");
        };
        assert_eq!(args.closes, vec![152, 126]);
        let Command::Task(TaskCmd::Create(args)) =
            Cli::try_parse_from(create_argv(&[])).unwrap().command
        else {
            panic!("expected task create");
        };
        assert!(args.closes.is_empty());
    }

    #[test]
    fn closes_rejects_anything_but_a_positive_whole_number() {
        for (value, needle) in [
            ("0", "closes has 0; issue numbers start at 1"),
            ("abc", "'abc' is not an issue number"),
            ("#12", "write 12, not #12"),
            ("+5", "'+5' is not an issue number"),
            ("012", "'012' is not an issue number"),
            ("99999999999999999999999", "is not an issue number"),
        ] {
            let err = Cli::try_parse_from(create_argv(&["--closes", value]))
                .err()
                .unwrap_or_else(|| panic!("{value} was accepted"))
                .to_string();
            assert!(err.contains(needle), "{value}: {err}");
        }
    }

    #[test]
    fn server_flags_parse() {
        let cli = Cli::parse_from(["choco", "server", "stop", "--force"]);
        assert!(matches!(
            cli.command,
            Command::Server(ServerCmd::Stop { force: true })
        ));
        let cli = Cli::parse_from(["choco", "server", "restart", "--force", "--port", "0"]);
        assert!(matches!(
            cli.command,
            Command::Server(ServerCmd::Restart {
                force: true,
                port: Some(0)
            })
        ));
        let cli = Cli::parse_from(["choco", "server", "start", "--port", "4242"]);
        assert!(matches!(
            cli.command,
            Command::Server(ServerCmd::Start { port: Some(4242) })
        ));
        assert!(Cli::try_parse_from(["choco", "server", "start", "--port", "x"]).is_err());
    }

    #[test]
    fn base_url_is_none_without_flag_or_env() {
        // SAFETY-free check: only meaningful when the env var is unset.
        if std::env::var_os("CHOCO_BASE_URL").is_none() {
            let cli = Cli::parse_from(["choco", "project", "list"]);
            assert_eq!(cli.base_url, None);
        }
        let cli = Cli::parse_from(["choco", "--base-url", "http://x:1", "project", "list"]);
        assert_eq!(cli.base_url.as_deref(), Some("http://x:1"));
    }

    /// #295: `pause` is graceful unless `--now`; `resume` takes only an id.
    #[test]
    fn pause_takes_now_and_resume_takes_an_id() {
        let graceful = Cli::parse_from(["choco", "task", "pause", "t1"]);
        assert!(matches!(
            graceful.command,
            Command::Task(TaskCmd::Pause { ref id, now: false }) if id == "t1"
        ));
        let now = Cli::parse_from(["choco", "task", "pause", "t1", "--now"]);
        assert!(matches!(
            now.command,
            Command::Task(TaskCmd::Pause { now: true, .. })
        ));
        let resume = Cli::parse_from(["choco", "task", "resume", "t1"]);
        assert!(matches!(
            resume.command,
            Command::Task(TaskCmd::Resume { ref id }) if id == "t1"
        ));
        assert!(Cli::try_parse_from(["choco", "task", "resume", "t1", "--now"]).is_err());
    }

    /// #92: `--resume` and `--fresh` are opposites, so asking for both is
    /// a parse error rather than one of them silently winning.
    #[test]
    fn retry_rejects_asking_to_resume_and_start_fresh_at_once() {
        let both = Cli::try_parse_from(["choco", "task", "retry", "t1", "--resume", "--fresh"]);
        assert!(both.is_err(), "both flags at once must not parse");

        let neither = Cli::parse_from(["choco", "task", "retry", "t1"]);
        let Command::Task(TaskCmd::Retry { resume, fresh, .. }) = neither.command else {
            panic!("expected a retry command");
        };
        assert!(!resume && !fresh, "neither flag means the daemon decides");

        let resumed = Cli::parse_from(["choco", "task", "retry", "t1", "--resume"]);
        let Command::Task(TaskCmd::Retry { resume, fresh, .. }) = resumed.command else {
            panic!("expected a retry command");
        };
        assert!(resume && !fresh);

        let forced_fresh = Cli::parse_from(["choco", "task", "retry", "t1", "--fresh"]);
        let Command::Task(TaskCmd::Retry { resume, fresh, .. }) = forced_fresh.command else {
            panic!("expected a retry command");
        };
        assert!(!resume && fresh);
    }

    /// `--outcome` is repeatable, not a single comma-joined flag (review,
    /// #75) — this is what `ClaudeAdapter::spawn` (issue #73) actually emits
    /// into `--mcp-config`'s `args`, so a mismatch here would silently make
    /// every routing stage's tool free-form. Repeatable also means an `on:`
    /// edge name containing a comma round-trips intact.
    #[test]
    fn mcp_serve_collects_repeated_outcome_flags() {
        let cli = Cli::parse_from([
            "choco",
            "mcp-serve",
            "--outcome",
            "approved",
            "--outcome",
            "changes_requested",
        ]);
        let Command::McpServe(args) = cli.command else {
            panic!("expected McpServe");
        };
        assert_eq!(args.outcomes, vec!["approved", "changes_requested"]);
    }

    /// A comma inside an outcome name is just a character — the whole reason
    /// this is a repeatable flag rather than one comma-joined value.
    #[test]
    fn mcp_serve_outcome_with_an_embedded_comma_round_trips_intact() {
        let cli = Cli::parse_from(["choco", "mcp-serve", "--outcome", "needs, more, work"]);
        let Command::McpServe(args) = cli.command else {
            panic!("expected McpServe");
        };
        assert_eq!(args.outcomes, vec!["needs, more, work"]);
    }

    /// Review, #75 round 2: without `allow_hyphen_values`, clap treats a
    /// leading `-` as the start of a new (unrecognised) flag rather than
    /// this one's value, and `try_parse_from` — the shape `main()` actually
    /// calls — fails the whole subcommand rather than panicking, which
    /// would silently degrade every turn on a stage with an edge like this
    /// to the text-fallback path.
    #[test]
    fn mcp_serve_outcome_starting_with_a_hyphen_parses() {
        let cli = Cli::try_parse_from(["choco", "mcp-serve", "--outcome", "-needs-work"])
            .expect("a leading hyphen in an outcome name must still parse");
        let Command::McpServe(args) = cli.command else {
            panic!("expected McpServe");
        };
        assert_eq!(args.outcomes, vec!["-needs-work"]);
    }

    #[test]
    fn mcp_serve_with_no_outcomes_flag_is_empty() {
        let cli = Cli::parse_from(["choco", "mcp-serve"]);
        let Command::McpServe(args) = cli.command else {
            panic!("expected McpServe");
        };
        assert!(args.outcomes.is_empty());
        assert!(args.required_sections.is_empty());
    }

    /// #95: repeatable and order-preserving, and a section name is prose —
    /// spaces, an arrow and a comma all have to survive the round trip,
    /// because whatever arrives here is matched against the report's own
    /// headings.
    #[test]
    fn mcp_serve_collects_repeated_require_section_flags() {
        let cli = Cli::parse_from([
            "choco",
            "mcp-serve",
            "--outcome",
            "approved",
            "--require-section",
            "Branches → tests",
            "--require-section",
            "Findings, blocking and minor",
        ]);
        let Command::McpServe(args) = cli.command else {
            panic!("expected McpServe");
        };
        assert_eq!(args.outcomes, vec!["approved"]);
        assert_eq!(
            args.required_sections,
            vec!["Branches → tests", "Findings, blocking and minor"]
        );
    }

    #[test]
    fn mcp_serve_parses_the_settings_sentinel() {
        let cli = Cli::parse_from([
            "choco",
            "mcp-serve",
            "--claude-settings-sentinel",
            "CHOCOFACTORY_SETTINGS_ab=cd",
        ]);
        let Command::McpServe(args) = cli.command else {
            panic!("expected McpServe");
        };
        assert_eq!(
            args.claude_settings_sentinel.as_deref(),
            Some("CHOCOFACTORY_SETTINGS_ab=cd")
        );
        let cli = Cli::parse_from(["choco", "mcp-serve"]);
        let Command::McpServe(args) = cli.command else {
            panic!("expected McpServe");
        };
        assert_eq!(args.claude_settings_sentinel, None);
    }

    /// `#[command(hide = true)]` hides it from `--help` text; it must not
    /// also make the subcommand itself unparseable.
    #[test]
    fn mcp_serve_parses_a_complete_context_binding_either_way() {
        let parse = |tail: &[&str]| {
            let mut argv = vec!["choco", "mcp-serve"];
            argv.extend_from_slice(tail);
            let Command::McpServe(args) = Cli::try_parse_from(argv).unwrap().command else {
                panic!("expected McpServe");
            };
            args
        };
        let anchored = parse(&[
            "--context-task-id",
            "t-1",
            "--context-session-id",
            "s-1",
            "--context-base-url",
            "http://127.0.0.1:5000",
            "--context-anchor-id",
            "r-1",
        ]);
        assert_eq!(anchored.context_task_id.as_deref(), Some("t-1"));
        assert_eq!(anchored.context_anchor_id.as_deref(), Some("r-1"));
        assert!(!anchored.context_no_anchor);
        let empty = parse(&["--context-no-anchor"]);
        assert!(empty.context_no_anchor && empty.context_anchor_id.is_none());
        let none = parse(&[]);
        assert!(none.context_task_id.is_none() && !none.context_no_anchor);
        assert!(
            Cli::try_parse_from([
                "choco",
                "mcp-serve",
                "--context-anchor-id",
                "r",
                "--context-no-anchor"
            ])
            .is_err()
        );
    }

    #[test]
    fn mcp_serve_is_hidden_but_still_parses() {
        assert!(Cli::try_parse_from(["choco", "mcp-serve"]).is_ok());
    }
}
